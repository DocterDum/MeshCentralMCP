//! MeshCentral control-channel client (wss://host/control.ashx).
//!
//! Protocol facts come from MeshCentral's own `meshctrl.js` and were checked
//! against a live server: auth is the `x-meshauth` header
//! (base64(user),base64(pass)); `runcommands` replies arrive as
//! `{action:"msg", type:"runcommands", responseid, result}`.
//!
//! One websocket is shared by all callers. A background task reads it and files
//! replies by id, so waiting for a command never holds a lock and a slow
//! command can't block other requests.

use crate::ws::Ws;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::terminal::Terminal;

#[derive(Clone)]
pub struct Credentials {
    pub user: String,
    pub pass: String,
}

#[derive(Clone, Debug)]
pub struct Group {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub group_id: String,
    pub online: bool,
    pub os: String,
}

#[derive(Clone, Copy, Debug)]
#[allow(clippy::enum_variant_names)] // "PowerShell" is the product's name
pub enum Shell {
    Auto = 0,
    Cmd = 1,
    PowerShell = 2,
    Sh = 3,
}

impl Shell {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" | "" => Shell::Auto,
            "cmd" => Shell::Cmd,
            "powershell" | "ps" => Shell::PowerShell,
            "sh" | "bash" | "linux" => Shell::Sh,
            other => bail!("unknown shell '{other}' (use auto, cmd, powershell or sh)"),
        })
    }
}

/// Turn `https://host[/prefix]` into `wss://host[/prefix]/control.ashx`.
pub fn control_url(server: &str) -> Result<String> {
    let s = server.trim().trim_end_matches('/');
    let base = if let Some(r) = s.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = s.strip_prefix("http://") {
        format!("ws://{r}")
    } else if s.starts_with("wss://") || s.starts_with("ws://") {
        s.to_string()
    } else {
        bail!("MESH_SERVER_URL must start with https:// or wss://");
    };
    Ok(format!("{base}/control.ashx"))
}

/// Result of waiting for a command: its output, or the id to check later.
pub enum Outcome {
    Done(String),
    Pending(String),
}

/// State shared between the reader task and the callers.
struct Shared {
    /// Command id -> output; `None` while the command is still running.
    results: StdMutex<HashMap<String, Option<String>>>,
    /// Woken whenever a result arrives or the connection dies.
    notify: Notify,
    dead: AtomicBool,
}

struct Conn {
    sink: Mutex<SplitSink<Ws, Message>>,
    shared: Arc<Shared>,
    counter: AtomicU64,
    /// `meshes` / `nodes` replies, for inventory calls.
    events: broadcast::Sender<Value>,
    reader: JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Conn {
    async fn open(server: &str, creds: &Credentials, insecure: bool) -> Result<Self> {
        let url = control_url(server)?;
        let mut req = url.as_str().into_client_request()?;
        let hdr = format!("{},{}", B64.encode(&creds.user), B64.encode(&creds.pass));
        req.headers_mut()
            .insert("x-meshauth", HeaderValue::from_str(&hdr)?);
        let (ws, _) = timeout(Duration::from_secs(15), crate::ws::connect(req, insecure))
            .await
            .context("connect timed out")?
            .context("websocket handshake failed (bad URL, TLS error, or login rejected)")?;
        let (sink, mut stream) = ws.split();
        let shared = Arc::new(Shared {
            results: StdMutex::new(HashMap::new()),
            notify: Notify::new(),
            dead: AtomicBool::new(false),
        });
        let (events, _) = broadcast::channel(64);

        let (sh, ev) = (shared.clone(), events.clone());
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    Message::Text(t) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            Self::dispatch(&sh, &ev, v);
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            sh.dead.store(true, Ordering::SeqCst);
            sh.notify.notify_waiters();
        });
        Ok(Self {
            sink: Mutex::new(sink),
            shared,
            counter: AtomicU64::new(0),
            events,
            reader,
        })
    }

    fn dispatch(sh: &Shared, events: &broadcast::Sender<Value>, v: Value) {
        if v["action"] == "msg" && v["type"] == "runcommands" {
            if let Some(rid) = v["responseid"].as_str() {
                let mut results = sh.results.lock().unwrap();
                if let Some(slot) = results.get_mut(rid) {
                    *slot = Some(v["result"].as_str().unwrap_or_default().to_string());
                    drop(results);
                    sh.notify.notify_waiters();
                }
            }
        } else if matches!(
            v["action"].as_str(),
            Some("meshes" | "nodes" | "authcookie" | "getsysinfo" | "getnetworkinfo")
        ) || (v["action"] == "msg"
            && matches!(v["type"].as_str(), Some("getclip" | "setclip")))
        {
            let _ = events.send(v);
        }
    }

    /// Wait for a clipboard reply from `node`. `None` on timeout.
    async fn clip_reply(
        rx: &mut broadcast::Receiver<Value>,
        node: &str,
        kind: &str,
    ) -> Result<Option<Value>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = match timeout(left, rx.recv()).await {
                Err(_) => return Ok(None),
                Ok(Ok(v)) => v,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("connection closed"),
            };
            if v["action"] == "msg" && v["type"] == kind && v["nodeid"] == node {
                return Ok(Some(v));
            }
        }
    }

    /// Text on the clipboard of the device's logged-in user. `None` when the
    /// agent doesn't answer, which is what it does for an empty clipboard or when
    /// nobody is logged in.
    async fn clipboard_get(&self, node: &str) -> Result<Option<String>> {
        let mut rx = self.events.subscribe();
        self.send(&json!({ "action": "msg", "type": "getclip", "nodeid": node, "tag": 1 }))
            .await?;
        Ok(Self::clip_reply(&mut rx, node, "getclip")
            .await?
            .and_then(|v| v["data"].as_str().map(str::to_string)))
    }

    /// Put text on the clipboard of the device's logged-in user.
    async fn clipboard_set(&self, node: &str, text: &str) -> Result<()> {
        let mut rx = self.events.subscribe();
        self.send(&json!({ "action": "msg", "type": "setclip", "nodeid": node, "data": text }))
            .await?;
        match Self::clip_reply(&mut rx, node, "setclip").await? {
            Some(v) if v["success"] == true => Ok(()),
            Some(_) => bail!("the device refused to set its clipboard"),
            None => bail!(
                "the device did not confirm the clipboard was set (no logged-in user, or no remote-control rights)"
            ),
        }
    }

    fn is_dead(&self) -> bool {
        self.shared.dead.load(Ordering::SeqCst)
    }

    fn next_id(&self, prefix: &str) -> String {
        format!(
            "{prefix}{}",
            self.counter.fetch_add(1, Ordering::SeqCst) + 1
        )
    }

    async fn send(&self, v: &Value) -> Result<()> {
        let res = self
            .sink
            .lock()
            .await
            .send(Message::Text(v.to_string().into()))
            .await;
        if res.is_err() {
            self.shared.dead.store(true, Ordering::SeqCst);
        }
        Ok(res?)
    }

    async fn inventory(&self) -> Result<(Vec<Group>, Vec<Node>)> {
        let mut rx = self.events.subscribe();
        let rid = self.next_id("inv");
        self.send(&json!({ "action": "meshes" })).await?;
        self.send(&json!({ "action": "nodes", "responseid": rid }))
            .await?;
        let (mut groups, mut nodes) = (None, None);
        let deadline = Instant::now() + Duration::from_secs(20);
        while groups.is_none() || nodes.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = match timeout(left, rx.recv()).await {
                Err(_) => bail!("timed out waiting for the device list"),
                Ok(Ok(v)) => v,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("connection closed"),
            };
            match v["action"].as_str() {
                Some("meshes") => {
                    groups = Some(
                        v["meshes"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|m| Group {
                                id: m["_id"].as_str().unwrap_or_default().into(),
                                name: m["name"].as_str().unwrap_or_default().into(),
                            })
                            .collect::<Vec<_>>(),
                    );
                }
                Some("nodes") => {
                    let mut out = Vec::new();
                    for (gid, list) in v["nodes"].as_object().into_iter().flatten() {
                        for n in list.as_array().into_iter().flatten() {
                            out.push(Node {
                                id: n["_id"].as_str().unwrap_or_default().into(),
                                name: n["name"].as_str().unwrap_or_default().into(),
                                group_id: gid.clone(),
                                online: n["conn"].as_u64().unwrap_or(0) & 1 != 0,
                                os: n["osdesc"].as_str().unwrap_or_default().into(),
                            });
                        }
                    }
                    nodes = Some(out);
                }
                _ => {}
            }
        }
        Ok((groups.unwrap(), nodes.unwrap()))
    }

    /// The server's stored system and network details for a device. Either is
    /// `None` if the server holds nothing for it (or the account lacks the
    /// "device details" right). The `meshctrl` response id is left out on purpose:
    /// it makes the server add BitLocker recovery keys for admin accounts.
    async fn device_details(&self, node: &str) -> Result<(Option<Value>, Option<Value>)> {
        let mut rx = self.events.subscribe();
        self.send(&json!({ "action": "getsysinfo", "nodeid": node, "nodeinfo": true }))
            .await?;
        self.send(&json!({ "action": "getnetworkinfo", "nodeid": node }))
            .await?;
        let (mut sys, mut net) = (None, None);
        let (mut got_sys, mut got_net) = (false, false);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !(got_sys && got_net) {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = match timeout(left, rx.recv()).await {
                Err(_) => bail!("timed out waiting for the device details"),
                Ok(Ok(v)) => v,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("connection closed"),
            };
            if v["nodeid"] != node {
                continue;
            }
            let usable = v["noinfo"] != true;
            match v["action"].as_str() {
                Some("getsysinfo") => {
                    got_sys = true;
                    sys = usable.then_some(v);
                }
                Some("getnetworkinfo") => {
                    got_net = true;
                    net = usable.then_some(v);
                }
                _ => {}
            }
        }
        Ok((sys, net))
    }

    /// Ask the server for tunnel cookies, tell the agent to join, and return
    /// the relay URL the client connects to. `protocol`: 1 = shell, 2 = remote desktop, 6 = PowerShell.
    async fn tunnel_url(&self, server: &str, node: &str, protocol: u8) -> Result<String> {
        let mut rx = self.events.subscribe();
        self.send(&json!({ "action": "authcookie" })).await?;
        let reply = loop {
            match timeout(Duration::from_secs(15), rx.recv()).await {
                Err(_) => bail!("timed out waiting for a terminal cookie"),
                Ok(Ok(v)) if v["action"] == "authcookie" => break v,
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("connection closed"),
            }
        };
        let (Some(cookie), Some(rcookie)) = (reply["cookie"].as_str(), reply["rcookie"].as_str())
        else {
            bail!("MeshCentral did not issue a terminal cookie for this login");
        };
        let mut idb = [0u8; 6];
        getrandom::fill(&mut idb).map_err(|e| anyhow::anyhow!("no secure random source: {e}"))?;
        let id: String = idb.iter().map(|b| format!("{b:02x}")).collect();
        self.send(&json!({
            "action": "msg", "nodeid": node, "type": "tunnel", "usage": match protocol { 2 | 5 => protocol, _ => 1 },
            "value": format!("*/meshrelay.ashx?p={protocol}&nodeid={node}&id={id}&rauth={rcookie}"),
            "responseid": "terminal"
        }))
        .await?;
        let enc: String = node
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let relay = control_url(server)?.replacen("/control.ashx", "/meshrelay.ashx", 1);
        Ok(format!(
            "{relay}?browser=1&p={protocol}&nodeid={enc}&id={id}&auth={cookie}"
        ))
    }

    async fn run(&self, node: &str, shell: Shell, cmd: &str, wait: Duration) -> Result<Outcome> {
        let rid = self.next_id("run");
        self.shared
            .results
            .lock()
            .unwrap()
            .insert(rid.clone(), None);
        let sent = self
            .send(&json!({
                "action": "runcommands", "nodeids": [node], "type": shell as u32,
                "cmds": cmd, "runAsUser": 0, "reply": true, "responseid": rid
            }))
            .await;
        if let Err(e) = sent {
            self.shared.results.lock().unwrap().remove(&rid);
            return Err(e);
        }
        self.wait_for(rid, wait).await
    }

    /// Wait up to `wait` for a command's output. Holds no lock while waiting.
    async fn wait_for(&self, rid: String, wait: Duration) -> Result<Outcome> {
        let deadline = Instant::now() + wait;
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // register before checking, so no wake-up is missed
            {
                let mut results = self.shared.results.lock().unwrap();
                match results.get(&rid) {
                    None => bail!(
                        "unknown command id '{rid}' (already collected, or the connection was reset since)"
                    ),
                    Some(Some(_)) => {
                        let out = results.remove(&rid).flatten().unwrap_or_default();
                        return Ok(Outcome::Done(out));
                    }
                    Some(None) => {}
                }
            }
            if self.is_dead() {
                bail!(
                    "connection to MeshCentral lost; the command's output can no longer be collected"
                );
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if timeout(left, notified).await.is_err() {
                return Ok(Outcome::Pending(rid));
            }
        }
    }
}

/// Shared handle: one websocket, concurrent requests, lazy reconnect.
pub struct Mesh {
    server: String,
    creds: Credentials,
    /// Skip TLS certificate verification for this server (`MESH_TLS_INSECURE`).
    insecure: bool,
    conn: Mutex<Option<Arc<Conn>>>,
}

impl Mesh {
    pub fn new(server: String, creds: Credentials, insecure: bool) -> Self {
        Self {
            server,
            creds,
            insecure,
            conn: Mutex::new(None),
        }
    }

    /// Whether connections to this server skip certificate verification; relay
    /// tunnels opened from its URLs must pass this to their `connect`.
    pub fn insecure(&self) -> bool {
        self.insecure
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// The live connection, reconnecting if the last one died. The lock is held
    /// only for this, never while waiting on a command.
    async fn conn(&self) -> Result<Arc<Conn>> {
        let mut guard = self.conn.lock().await;
        if let Some(c) = guard.as_ref().filter(|c| !c.is_dead()) {
            return Ok(c.clone());
        }
        let c = Arc::new(Conn::open(&self.server, &self.creds, self.insecure).await?);
        *guard = Some(c.clone());
        Ok(c)
    }

    pub async fn inventory(&self) -> Result<(Vec<Group>, Vec<Node>)> {
        self.conn().await?.inventory().await
    }

    /// Open an interactive terminal on a device. `protocol`: 1 = shell, 6 = PowerShell.
    pub async fn open_terminal(
        &self,
        node: &str,
        protocol: u8,
        cols: u32,
        rows: u32,
    ) -> Result<Terminal> {
        let url = self
            .conn()
            .await?
            .tunnel_url(&self.server, node, protocol)
            .await?;
        Terminal::connect(&url, self.insecure, protocol, cols, rows).await
    }

    pub async fn run(
        &self,
        node: String,
        shell: Shell,
        cmd: String,
        wait: Duration,
    ) -> Result<Outcome> {
        self.conn().await?.run(&node, shell, &cmd, wait).await
    }

    pub async fn device_details(&self, node: &str) -> Result<(Option<Value>, Option<Value>)> {
        self.conn().await?.device_details(node).await
    }

    pub async fn clipboard_get(&self, node: &str) -> Result<Option<String>> {
        self.conn().await?.clipboard_get(node).await
    }

    pub async fn clipboard_set(&self, node: &str, text: &str) -> Result<()> {
        self.conn().await?.clipboard_set(node, text).await
    }

    /// Relay URL for a file-transfer (protocol 5) tunnel to a device; the agent is told to join it.
    pub async fn files_url(&self, node: &str) -> Result<String> {
        self.conn().await?.tunnel_url(&self.server, node, 5).await
    }

    /// Relay URL for a remote-desktop (KVM, protocol 2) tunnel to a device; the agent is told to join it.
    pub async fn desktop_url(&self, node: &str) -> Result<String> {
        self.conn().await?.tunnel_url(&self.server, node, 2).await
    }

    pub async fn result(&self, id: String, wait: Duration) -> Result<Outcome> {
        self.conn().await?.wait_for(id, wait).await
    }
}
