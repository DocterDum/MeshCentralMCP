//! MCP tool surface. Transport-agnostic: main.rs serves this over stdio or HTTP.
//!
//! The tool list is kept short on purpose, because every tool's description sits
//! in the agent's context for the whole session: related operations share a tool
//! with an `action` field, and the desktop tool runs a list of steps per call.

use crate::audit;
use crate::desktop::{Button, Desktop, Shot};
use crate::files::{Entry, Files, Kind};
use crate::fleet::Fleet;
use crate::mesh::{Mesh, Outcome, Shell};
use crate::terminal::{Chunk, Terminal};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Config {
    pub audit_path: String,
    /// Open terminal sessions allowed at once; 0 = unlimited.
    pub max_terminals: usize,
    /// Terminal and desktop sessions are server-wide, not per MCP session: some
    /// clients open a fresh MCP session for every tool call, which would otherwise
    /// kill them.
    pub sessions: Arc<Sessions>,
}

/// An open terminal, until it is closed, its shell exits, or the device drops.
struct Session {
    term: Arc<Terminal>,
    device: String,
    opened: Instant,
    last_used: Instant,
}

/// A device's remote-desktop connection, kept open between calls so each step
/// doesn't pay for a new tunnel (and any consent prompt shows once).
#[derive(Default)]
struct DeskState {
    desk: Option<Desktop>,
    /// Monitor last used on this device (0 = all), reused when a call names none.
    display: u16,
    last_used: Option<Instant>,
}

#[derive(Default)]
pub struct Sessions {
    map: Mutex<HashMap<String, Session>>,
    counter: AtomicU64,
    desktops: Mutex<HashMap<String, Arc<tokio::sync::Mutex<DeskState>>>>,
}

/// Close remote-desktop connections left idle for longer than `idle`.
pub fn spawn_desktop_reaper(sessions: Arc<Sessions>, idle: Duration) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let slots: Vec<_> = sessions
                .desktops
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect();
            for slot in slots {
                // A slot in use is busy, not idle.
                let Ok(mut st) = slot.try_lock() else {
                    continue;
                };
                if st.last_used.is_some_and(|t| t.elapsed() > idle)
                    && let Some(d) = st.desk.take()
                {
                    d.close().await;
                }
            }
        }
    });
}

#[derive(Clone)]
pub struct MeshServer {
    fleet: Arc<Fleet>,
    cfg: Arc<Config>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListGroupsArgs {
    /// Only this MeshCentral server (when several are configured).
    instance: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListDevicesArgs {
    /// Only devices in this device group (exact name, case-insensitive).
    group: Option<String>,
    /// Only devices whose name contains this text (case-insensitive).
    name_contains: Option<String>,
    /// Only devices whose agent is currently connected.
    online_only: Option<bool>,
    /// Only this MeshCentral server (when several are configured).
    instance: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DeviceArgs {
    /// Device id from mesh_list_devices (e.g. "node//...").
    device: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct RunCommandArgs {
    /// Device id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// The command to run.
    command: String,
    /// "auto" (default), "cmd", "powershell" or "sh".
    shell: Option<String>,
    /// Seconds to wait for output (default 60).
    timeout_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct GetResultArgs {
    /// The command_id returned by mesh_run_command.
    command_id: String,
    /// Seconds to wait for it if it hasn't finished (default 0: just check).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum TermAction {
    Open,
    Send,
    Read,
    Close,
    List,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TerminalArgs {
    /// open: start a shell; send: type and return the output that follows; read: more output without typing; close; list: open sessions.
    action: TermAction,
    /// open: device id from mesh_list_devices.
    device: Option<String>,
    /// send / read / close: the session_id from open.
    session_id: Option<String>,
    /// send: text to type. Control characters work, e.g. "\u0003" is Ctrl-C.
    input: Option<String>,
    /// send: press Enter after the input (default true). Set false for raw keystrokes such as Ctrl-C.
    enter: Option<bool>,
    /// open: "powershell", "cmd", "sh" or "auto" (default: PowerShell on Windows, the login shell elsewhere).
    shell: Option<String>,
    /// open: terminal width in columns (default 200).
    cols: Option<u32>,
    /// open: terminal height in rows (default 50).
    rows: Option<u32>,
    /// send / read: longest to wait for output, in seconds (default 30 for send, 10 for read).
    wait_secs: Option<u64>,
    /// send / read: return once output has stopped for this many milliseconds (default 1500).
    idle_ms: Option<u64>,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema, Clone, Copy, Debug)]
#[serde(rename_all = "lowercase")]
enum FileAction {
    List,
    Download,
    Upload,
    Delete,
    Rename,
    Mkdir,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FilesArgs {
    /// list a folder; download / upload a file; delete, rename or make a folder.
    action: FileAction,
    /// Device id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Full path on the device, e.g. C:\Windows\Temp\app.log. For list, the folder (empty on Windows = the drives).
    path: Option<String>,
    /// download: save the file here, on the machine running this MCP server, instead of returning it as text.
    save_to: Option<String>,
    /// upload: a file on the machine running this MCP server.
    local_path: Option<String>,
    /// upload: text to write as the file, instead of local_path.
    content: Option<String>,
    /// rename: the new name (just the name, same folder).
    new_name: Option<String>,
    /// delete: also delete a folder's contents.
    recursive: Option<bool>,
    /// Longest to wait for the device to join, in seconds (default 30).
    wait_secs: Option<u64>,
}

/// One desktop step.
#[derive(Deserialize, Serialize, schemars::JsonSchema, Clone)]
#[serde(tag = "action", rename_all = "snake_case")]
enum DeskAction {
    /// Capture the screen. region = [x, y, width, height] in screen pixels crops it at full resolution (for reading small text); max_width shrinks the image (fewer tokens).
    Screenshot {
        region: Option<[u32; 4]>,
        max_width: Option<u32>,
    },
    /// Click at screen pixel x, y. button: left (default), right or middle. hold_ms keeps the button down (click and hold).
    Click {
        x: u16,
        y: u16,
        button: Option<String>,
        double: Option<bool>,
        hold_ms: Option<u64>,
    },
    /// Move the pointer to x, y without clicking (hover).
    Move { x: u16, y: u16 },
    /// Press at from = [x, y], move to to = [x, y] over duration_ms (default 500), release.
    Drag {
        from: [u16; 2],
        to: [u16; 2],
        button: Option<String>,
        duration_ms: Option<u64>,
    },
    /// Turn the mouse wheel at x, y: positive notches scroll up, negative down.
    Scroll { x: u16, y: u16, notches: i32 },
    /// Type text into whatever has focus, one character at a time (any layout; newline = Enter, tab = Tab). delay_ms pauses after each character (default 10; 0 = as fast as possible, which some apps garble).
    Type { text: String, delay_ms: Option<u64> },
    /// Press a key or combination: "enter", "f5", "ctrl+c", "ctrl+shift+esc", "alt+f4", "win+r", "ctrl+alt+del" (the real secure sequence). hold_ms keeps it down.
    Key { key: String, hold_ms: Option<u64> },
    /// Wait before the next step.
    Wait { ms: u64 },
    /// Read the logged-in user's clipboard (text).
    ClipboardGet,
    /// Put text on the logged-in user's clipboard.
    ClipboardSet { text: String },
}

impl DeskAction {
    fn name(&self) -> &'static str {
        match self {
            DeskAction::Screenshot { .. } => "screenshot",
            DeskAction::Click { .. } => "click",
            DeskAction::Move { .. } => "move",
            DeskAction::Drag { .. } => "drag",
            DeskAction::Scroll { .. } => "scroll",
            DeskAction::Type { .. } => "type",
            DeskAction::Key { .. } => "key",
            DeskAction::Wait { .. } => "wait",
            DeskAction::ClipboardGet => "clipboard_get",
            DeskAction::ClipboardSet { .. } => "clipboard_set",
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DesktopArgs {
    /// Device id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Steps to run in order, e.g. [{"action":"click","x":100,"y":200},{"action":"type","text":"hello"},{"action":"screenshot"}]. Omit for a single screenshot.
    actions: Option<Vec<DeskAction>>,
    /// Multi-monitor devices: 0 = all monitors as one image, 1-N = one monitor. Remembered per device; mouse coordinates are relative to the monitor shown.
    display: Option<u16>,
    /// Longest to wait for the device to join, in seconds (default 30).
    wait_secs: Option<u64>,
}

fn err(msg: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(msg.to_string(), None)
}

fn internal(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

fn text(s: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(s)]))
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (n as f64, 0);
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn render_listing(path: &str, entries: &[Entry]) -> String {
    let title = if path.is_empty() {
        "Drives".to_string()
    } else {
        path.to_string()
    };
    let noun = if entries.len() == 1 { "item" } else { "items" };
    let mut out = format!("{title} ({} {noun})\n", entries.len());
    for e in entries {
        let line = match e.kind {
            Kind::Drive => format!(
                "{}  [drive]{}{}",
                e.name,
                e.size
                    .map(|s| format!("  {}", human_bytes(s)))
                    .unwrap_or_default(),
                e.free
                    .map(|f| format!(", {} free", human_bytes(f)))
                    .unwrap_or_default()
            ),
            Kind::Folder => format!(
                "{}\\  [folder]{}",
                e.name,
                e.modified
                    .as_ref()
                    .map(|m| format!("  {m}"))
                    .unwrap_or_default()
            ),
            Kind::File => format!(
                "{}  {}{}",
                e.name,
                e.size.map(human_bytes).unwrap_or_default(),
                e.modified
                    .as_ref()
                    .map(|m| format!("  {m}"))
                    .unwrap_or_default()
            ),
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// What a screenshot shows and how its pixels map to click coordinates.
fn describe_shot(d: &Desktop, shot: &Shot) -> String {
    let mut s = if d.multi {
        let which = if d.selected == 0 {
            "all monitors combined".to_string()
        } else {
            format!("monitor {}", d.selected)
        };
        let list: Vec<String> = d
            .displays
            .iter()
            .map(|m| format!("{} = {}x{} at ({}, {})", m.id, m.width, m.height, m.x, m.y))
            .collect();
        format!(
            "Showing {which}, {}x{}. Monitors: {}; 0 = all. Mouse coordinates are relative to what is shown.",
            d.width,
            d.height,
            list.join("; ")
        )
    } else {
        format!("Screen is {}x{} pixels.", d.width, d.height)
    };
    let (x, y, w, h) = shot.region;
    let full = (x, y, w, h) == (0, 0, d.width as u32, d.height as u32);
    if !full || shot.image_width != w {
        let scale = w as f64 / shot.image_width as f64;
        s.push_str(&format!(
            " This {}x{} image shows x {x}-{}, y {y}-{}: screen x = {x} + image x * {scale:.3}, screen y = {y} + image y * {scale:.3}.",
            shot.image_width,
            shot.image_height,
            x + w,
            y + h
        ));
    }
    s
}

#[tool_router]
impl MeshServer {
    pub fn new(fleet: Arc<Fleet>, cfg: Arc<Config>) -> Self {
        Self {
            fleet,
            cfg,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "List MeshCentral device groups.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_list_groups(
        &self,
        Parameters(a): Parameters<ListGroupsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let listings = self
            .fleet
            .inventory(a.instance.as_deref())
            .await
            .map_err(err)?;
        let mut out = String::new();
        for (i, r) in &listings {
            let name = &self.fleet.instances[*i].name;
            match r {
                Ok((groups, nodes)) => {
                    for g in groups {
                        let n = nodes.iter().filter(|n| n.group_id == g.id).count();
                        let noun = if n == 1 { "device" } else { "devices" };
                        if self.fleet.multi() {
                            out.push_str(&format!("{}  ({n} {noun}) | instance: {name}\n", g.name));
                        } else {
                            out.push_str(&format!("{}  ({n} {noun})\n", g.name));
                        }
                    }
                }
                Err(e) => out.push_str(&format!("[instance {name} unavailable: {e}]\n")),
            }
        }
        text(out)
    }

    #[tool(
        description = "List managed devices with their id, group, online status and OS. Device names are not unique; use the id with the other tools.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_list_devices(
        &self,
        Parameters(a): Parameters<ListDevicesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let listings = self
            .fleet
            .inventory(a.instance.as_deref())
            .await
            .map_err(err)?;
        let mut rows = Vec::new();
        let mut problems = Vec::new();
        for (i, r) in &listings {
            let inst = &self.fleet.instances[*i].name;
            let (groups, nodes) = match r {
                Ok(v) => v,
                Err(e) => {
                    problems.push(format!("[instance {inst} unavailable: {e}]"));
                    continue;
                }
            };
            let gname = |id: &str| {
                groups
                    .iter()
                    .find(|g| g.id == id)
                    .map(|g| g.name.as_str())
                    .unwrap_or("?")
            };
            for n in nodes {
                if !a
                    .group
                    .as_deref()
                    .is_none_or(|g| gname(&n.group_id).eq_ignore_ascii_case(g))
                    || !a
                        .name_contains
                        .as_deref()
                        .is_none_or(|s| n.name.to_lowercase().contains(&s.to_lowercase()))
                    || (a.online_only.unwrap_or(false) && !n.online)
                {
                    continue;
                }
                let mut row = format!(
                    "{} | id: {} | group: {} | {} | {}",
                    n.name,
                    n.id,
                    gname(&n.group_id),
                    if n.online { "online" } else { "offline" },
                    n.os
                );
                if self.fleet.multi() {
                    row.push_str(&format!(" | instance: {inst}"));
                }
                rows.push(row);
            }
        }
        rows.sort();
        let mut out = if rows.is_empty() {
            "no matching devices".to_string()
        } else {
            rows.join("\n")
        };
        for p in problems {
            out.push('\n');
            out.push_str(&p);
        }
        text(out)
    }

    #[tool(
        description = "Show a device's system and hardware details, as on MeshCentral's Details tab: OS, agent, network adapters, BIOS, motherboard, CPU, GPU, RAM, storage and volumes. This is the server's stored copy, not a live read, so it can lag the device; the network section says when it was last updated.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_device_details(
        &self,
        Parameters(a): Parameters<DeviceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (inst, node) = self.fleet.resolve(&a.device).await.map_err(err)?;
        let mesh = self.fleet.mesh(inst);
        let (sys, net) = mesh.device_details(&node).await.map_err(internal)?;
        let fallback = if sys.is_none() {
            let (_, nodes) = mesh.inventory().await.map_err(internal)?;
            nodes.into_iter().find(|n| n.id == node)
        } else {
            None
        };
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_device_details", "node_id": node, "found": sys.is_some() || net.is_some() }),
        );
        if sys.is_none() && net.is_none() && fallback.is_none() {
            return Err(err(
                "no details for that device (unknown id, or this account lacks the device-details right)",
            ));
        }
        let mut out = crate::details::render(sys.as_ref(), net.as_ref(), fallback.as_ref());
        if sys.is_none() {
            out.push_str("\n\n(The server has no stored hardware inventory for this device yet.)");
        }
        text(out)
    }

    #[tool(
        description = "Run a command on a device and return its output. Keep timeout_secs below your client's own request timeout; if the wait ends first the command keeps running on the device (it cannot be cancelled from here) and its output is collected with mesh_get_result. Prefer several short commands over one long one, or mesh_terminal for interactive work.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn mesh_run_command(
        &self,
        Parameters(a): Parameters<RunCommandArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let shell =
            Shell::parse(a.shell.as_deref().unwrap_or("auto")).map_err(|e| err(e.to_string()))?;
        let wait = Duration::from_secs(a.timeout_secs.unwrap_or(60).max(1));
        let (inst, node) = self.fleet.resolve(&a.device).await.map_err(err)?;

        let started = Instant::now();
        let result = self
            .fleet
            .mesh(inst)
            .run(node.clone(), shell, a.command.clone(), wait)
            .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_run_command", "node_id": node,
                "shell": format!("{shell:?}"), "command": a.command,
                "ok": result.is_ok(), "ms": started.elapsed().as_millis() as u64,
                "output_bytes": match &result { Ok(Outcome::Done(s)) => s.len(), _ => 0 },
                "pending": matches!(result, Ok(Outcome::Pending(_))),
            }),
        );
        self.outcome_text(inst, result.map_err(internal)?)
    }

    #[tool(
        description = "Collect the output of a command that mesh_run_command reported as still pending.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_get_result(
        &self,
        Parameters(a): Parameters<GetResultArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let wait = Duration::from_secs(a.wait_secs.unwrap_or(0));
        let (inst, rid) = self.fleet.split_command_id(&a.command_id).map_err(err)?;
        let outcome = self
            .fleet
            .mesh(inst)
            .result(rid, wait)
            .await
            .map_err(internal)?;
        self.outcome_text(inst, outcome)
    }

    #[tool(
        description = "Interactive terminal on a device. open returns a session_id and the shell's first output; send types input (Enter added unless enter=false) and returns the output that follows, raw, prompt included; read gets more output from a command still running; close ends the shell; list shows open sessions. State (cd, variables) persists between sends, and long jobs here don't block mesh_run_command. Ctrl-C: send \"\\u0003\" with enter=false.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn mesh_terminal(
        &self,
        Parameters(a): Parameters<TerminalArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        match a.action {
            TermAction::Open => self.terminal_open(&a).await,
            TermAction::Send => {
                let id = a
                    .session_id
                    .as_deref()
                    .ok_or_else(|| err("send needs session_id"))?;
                let input = a.input.clone().unwrap_or_default();
                let (term, device) = self.session(id)?;
                let mut typed = input.clone();
                if a.enter.unwrap_or(true) {
                    typed.push('\r');
                }
                audit::log(
                    &self.cfg.audit_path,
                    serde_json::json!({ "tool": "mesh_terminal", "action": "send", "node_id": device, "session": id, "input": input, "enter": a.enter.unwrap_or(true) }),
                );
                term.send(&typed).await.map_err(internal)?;
                let chunk = term
                    .read(
                        Duration::from_millis(a.idle_ms.unwrap_or(1500)),
                        Duration::from_secs(a.wait_secs.unwrap_or(30).max(1)),
                    )
                    .await;
                self.finish_read(id, chunk, String::new())
            }
            TermAction::Read => {
                let id = a
                    .session_id
                    .as_deref()
                    .ok_or_else(|| err("read needs session_id"))?;
                let (term, _) = self.session(id)?;
                let chunk = term
                    .read(
                        Duration::from_millis(a.idle_ms.unwrap_or(1500)),
                        Duration::from_secs(a.wait_secs.unwrap_or(10)),
                    )
                    .await;
                self.finish_read(id, chunk, String::new())
            }
            TermAction::Close => {
                let id = a
                    .session_id
                    .as_deref()
                    .ok_or_else(|| err("close needs session_id"))?;
                let removed = self.cfg.sessions.map.lock().unwrap().remove(id);
                let Some(s) = removed else {
                    return Err(err(format!("no open terminal session '{id}'")));
                };
                audit::log(
                    &self.cfg.audit_path,
                    serde_json::json!({ "tool": "mesh_terminal", "action": "close", "node_id": s.device, "session": id }),
                );
                text(format!("closed {id}"))
            }
            TermAction::List => {
                let mut map = self.cfg.sessions.map.lock().unwrap();
                map.retain(|_, s| !s.term.is_closed());
                let mut rows: Vec<String> = map
                    .iter()
                    .map(|(id, s)| {
                        format!(
                            "{id} | device: {} | open {}s | idle {}s",
                            s.device,
                            s.opened.elapsed().as_secs(),
                            s.last_used.elapsed().as_secs()
                        )
                    })
                    .collect();
                rows.sort();
                text(if rows.is_empty() {
                    "no open terminal sessions".to_string()
                } else {
                    rows.join("\n")
                })
            }
        }
    }

    #[tool(
        description = "Files on a device. list: a folder's contents (empty path on Windows = the drives). download: with save_to, saved on the machine running this MCP server; without, returned as text (binary files need save_to). upload: from local_path (on this MCP server's machine) or text content, replacing any file at path. delete (recursive for a folder with contents), rename (new_name, same folder), mkdir. Paths are full device paths, e.g. C:\\Windows\\Temp\\app.log.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn mesh_files(
        &self,
        Parameters(a): Parameters<FilesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (inst, node) = self.fleet.resolve(&a.device).await.map_err(err)?;
        let mesh = self.fleet.mesh(inst);
        let path = a.path.clone().unwrap_or_default();
        if path.is_empty() && !matches!(a.action, FileAction::List) {
            return Err(err("path is required"));
        }
        // Check local arguments before opening a tunnel.
        let source: Option<(Box<dyn std::io::Read + Send>, u64)> = match a.action {
            FileAction::Upload => Some(match (&a.local_path, &a.content) {
                (Some(p), None) => std::fs::File::open(p)
                    .and_then(|f| f.metadata().map(|m| (f, m.len())))
                    .map(|(f, n)| (Box::new(f) as Box<dyn std::io::Read + Send>, n))
                    .map_err(|e| err(format!("cannot read '{p}': {e}")))?,
                (None, Some(c)) => (
                    Box::new(std::io::Cursor::new(c.clone().into_bytes())),
                    c.len() as u64,
                ),
                _ => return Err(err("upload needs exactly one of local_path or content")),
            }),
            _ => None,
        };
        if matches!(a.action, FileAction::Rename) && a.new_name.as_deref().is_none_or(str::is_empty)
        {
            return Err(err("rename needs new_name"));
        }

        let started = Instant::now();
        let mut f = self.open_files(&mesh, &node, a.wait_secs).await?;
        let mut bytes = 0u64;
        let result: Result<String, ErrorData> = match a.action {
            FileAction::List => match f.list(&path).await {
                Ok(Some(entries)) => Ok(render_listing(&path, &entries)),
                Ok(None) => Err(err(format!(
                    "can't list '{path}' (not found, not a folder, or no permission)"
                ))),
                Err(e) => Err(internal(e)),
            },
            FileAction::Download => match &a.save_to {
                Some(dest) => match std::fs::File::create(dest) {
                    Err(e) => Err(err(format!("cannot create '{dest}': {e}"))),
                    Ok(mut file) => {
                        let r = f.download(&path, &mut file).await;
                        drop(file);
                        if r.is_err() {
                            let _ = std::fs::remove_file(dest); // don't leave a partial file
                        }
                        r.map(|n| {
                            bytes = n;
                            format!("saved {n} bytes to {dest}")
                        })
                        .map_err(internal)
                    }
                },
                None => {
                    let mut buf = Vec::new();
                    match f.download(&path, &mut buf).await {
                        Ok(n) => {
                            bytes = n;
                            String::from_utf8(buf).map_err(|_| {
                                err(format!("'{path}' is a binary file ({n} bytes); use save_to to save it on the machine running this MCP server"))
                            })
                        }
                        Err(e) => Err(internal(e)),
                    }
                }
            },
            FileAction::Upload => {
                let (mut src, size) = source.expect("checked above");
                f.upload(&path, &mut *src, size)
                    .await
                    .map(|n| {
                        bytes = n;
                        format!("uploaded {n} bytes to {path}")
                    })
                    .map_err(internal)
            }
            FileAction::Delete => f
                .delete(&path, a.recursive.unwrap_or(false))
                .await
                .map(|_| format!("deleted {path}"))
                .map_err(internal),
            FileAction::Rename => {
                let new_name = a.new_name.clone().unwrap_or_default();
                f.rename(&path, &new_name)
                    .await
                    .map(|_| format!("renamed {path} to {new_name}"))
                    .map_err(internal)
            }
            FileAction::Mkdir => f
                .mkdir(&path)
                .await
                .map(|_| format!("created {path}"))
                .map_err(internal),
        };
        f.finish().await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_files", "action": a.action, "node_id": node, "path": path,
                "save_to": a.save_to, "local_path": a.local_path, "new_name": a.new_name,
                "content_bytes": a.content.as_ref().map(|c| c.len()),
                "ok": result.is_ok(), "bytes": bytes, "ms": started.elapsed().as_millis() as u64,
            }),
        );
        text(result?)
    }

    #[tool(
        description = "See and control a device's screen. Runs a list of steps in one call over a connection kept open between calls: screenshot (optionally a cropped region or shrunk), click (button, double, hold), move (hover), drag, scroll, type, key (combinations like ctrl+c, alt+f4, ctrl+alt+del), wait, clipboard_get / clipboard_set. Coordinates are screen pixels of the monitor shown (display: 0 = all monitors, 1-N = one; remembered per device). Typing and keys go to whatever has focus, so look first (or click the target) before typing. End a list with a screenshot to see the result. With no steps it takes a screenshot.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn mesh_desktop(
        &self,
        Parameters(a): Parameters<DesktopArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (inst, node) = self.fleet.resolve(&a.device).await.map_err(err)?;
        let mesh = self.fleet.mesh(inst);
        let actions = a
            .actions
            .clone()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                vec![DeskAction::Screenshot {
                    region: None,
                    max_width: None,
                }]
            });
        let slot = self
            .cfg
            .sessions
            .desktops
            .lock()
            .unwrap()
            .entry(node.clone())
            .or_default()
            .clone();
        let mut guard = slot.lock().await;
        let st = &mut *guard;
        let started = Instant::now();

        // Reuse the open connection if it is still alive, else open one.
        let stale = match st.desk.as_mut() {
            Some(d) => d.drain().await.is_err(),
            None => false,
        };
        if stale && let Some(d) = st.desk.take() {
            d.close().await;
        }
        if st.desk.is_none() {
            st.desk = Some(self.open_desktop(&mesh, &node, a.wait_secs).await?);
        }
        let want = a.display.unwrap_or(st.display);
        let d = st.desk.as_mut().expect("opened above");
        if let Err(e) = d.select_display(want).await {
            return Err(err(e.to_string()));
        }
        st.display = want;

        let mut log = Vec::new();
        let mut shots = Vec::new();
        let mut failed = None;
        for (i, act) in actions.iter().enumerate() {
            let step = i + 1;
            let r: anyhow::Result<String> = match act {
                DeskAction::Screenshot { region, max_width } => {
                    match d
                        .screenshot(Duration::from_secs(25), *region, *max_width)
                        .await
                    {
                        Ok(shot) => {
                            shots.push(ContentBlock::text(format!(
                                "[step {step}] {}",
                                describe_shot(d, &shot)
                            )));
                            shots.push(ContentBlock::image(B64.encode(&shot.jpeg), "image/jpeg"));
                            Ok(format!(
                                "screenshot ({}x{})",
                                shot.image_width, shot.image_height
                            ))
                        }
                        Err(e) => Err(e),
                    }
                }
                DeskAction::Click {
                    x,
                    y,
                    button,
                    double,
                    hold_ms,
                } => match Button::parse(button.as_deref().unwrap_or("left")) {
                    Ok(b) => d
                        .click(
                            *x,
                            *y,
                            b,
                            double.unwrap_or(false),
                            Duration::from_millis(hold_ms.unwrap_or(0)),
                        )
                        .await
                        .map(|_| format!("clicked ({x}, {y})")),
                    Err(e) => Err(e),
                },
                DeskAction::Move { x, y } => d
                    .move_to(*x, *y)
                    .await
                    .map(|_| format!("moved to ({x}, {y})")),
                DeskAction::Drag {
                    from,
                    to,
                    button,
                    duration_ms,
                } => match Button::parse(button.as_deref().unwrap_or("left")) {
                    Ok(b) => d
                        .drag(
                            (from[0], from[1]),
                            (to[0], to[1]),
                            b,
                            Duration::from_millis(duration_ms.unwrap_or(500)),
                        )
                        .await
                        .map(|_| {
                            format!(
                                "dragged ({}, {}) to ({}, {})",
                                from[0], from[1], to[0], to[1]
                            )
                        }),
                    Err(e) => Err(e),
                },
                DeskAction::Scroll { x, y, notches } => d
                    .scroll(*x, *y, *notches)
                    .await
                    .map(|_| format!("scrolled {notches} at ({x}, {y})")),
                DeskAction::Type { text, delay_ms } => d
                    .type_text(text, delay_ms.map(Duration::from_millis))
                    .await
                    .map(|_| format!("typed {} characters", text.chars().count())),
                DeskAction::Key { key, hold_ms } => d
                    .key(key, Duration::from_millis(hold_ms.unwrap_or(0)))
                    .await
                    .map(|_| format!("pressed {key}")),
                DeskAction::Wait { ms } => {
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                    Ok(format!("waited {ms}ms"))
                }
                DeskAction::ClipboardGet => mesh.clipboard_get(&node).await.map(|t| match t {
                    Some(t) => format!("clipboard:\n{t}"),
                    None => "clipboard is empty (or nobody is logged in)".into(),
                }),
                DeskAction::ClipboardSet { text } => mesh
                    .clipboard_set(&node, text)
                    .await
                    .map(|_| format!("clipboard set ({} characters)", text.chars().count())),
            };
            match r {
                Ok(s) => log.push(format!("{step}. {s}")),
                Err(e) => {
                    failed = Some(format!("{step}. {} failed: {e}", act.name()));
                    break;
                }
            }
        }

        // Pause the screen stream until the next call; drop the connection if it died.
        if d.pause().await.is_err()
            && let Some(d) = st.desk.take()
        {
            d.close().await;
        }
        st.last_used = Some(Instant::now());

        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_desktop", "node_id": node, "display": want,
                "actions": actions, "ok": failed.is_none(), "error": failed,
                "ms": started.elapsed().as_millis() as u64,
            }),
        );
        let mut summary = log.join("\n");
        if let Some(f) = &failed {
            if !summary.is_empty() {
                summary.push('\n');
            }
            summary.push_str(f);
            summary.push_str("\n(later steps were not run)");
        }
        let mut content = vec![ContentBlock::text(summary)];
        content.extend(shots);
        Ok(if failed.is_some() {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        })
    }
}

impl MeshServer {
    async fn terminal_open(&self, a: &TerminalArgs) -> Result<CallToolResult, ErrorData> {
        let device = a
            .device
            .as_deref()
            .ok_or_else(|| err("open needs device"))?;
        self.check_terminal_cap()?;
        let (inst, node) = self.fleet.resolve(device).await.map_err(err)?;
        let mesh = self.fleet.mesh(inst);
        let want = a.shell.as_deref().unwrap_or("auto").to_ascii_lowercase();
        let protocol: u8 = match want.as_str() {
            "powershell" | "ps" => 6,
            "cmd" | "sh" | "bash" | "linux" => 1,
            "auto" | "" => {
                let (_, nodes) = mesh.inventory().await.map_err(internal)?;
                let windows = nodes
                    .iter()
                    .find(|n| n.id == node)
                    .is_some_and(|n| n.os.to_lowercase().contains("windows"));
                if windows { 6 } else { 1 }
            }
            other => {
                return Err(err(format!(
                    "unknown shell '{other}' (use auto, powershell, cmd or sh)"
                )));
            }
        };
        let term = mesh
            .open_terminal(&node, protocol, a.cols.unwrap_or(200), a.rows.unwrap_or(50))
            .await
            .map_err(internal)?;
        let term = Arc::new(term);
        let id = {
            let mut map = self.cfg.sessions.map.lock().unwrap();
            self.check_cap_locked(&mut map)?; // another open may have finished while we connected
            let n = self.cfg.sessions.counter.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("term{n}");
            let now = Instant::now();
            map.insert(
                id.clone(),
                Session {
                    term: term.clone(),
                    device: node.clone(),
                    opened: now,
                    last_used: now,
                },
            );
            id
        };
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_terminal", "action": "open", "node_id": node, "session": id, "protocol": protocol }),
        );
        let chunk = term
            .read(Duration::from_millis(1500), Duration::from_secs(10))
            .await;
        self.finish_read(&id, chunk, format!("session_id: {id}\n"))
    }

    /// Open a tunnel, retrying once: a tunnel opened right after another can be
    /// dropped while the agent is still closing the last one.
    async fn open_desktop(
        &self,
        mesh: &Mesh,
        node: &str,
        wait_secs: Option<u64>,
    ) -> Result<Desktop, ErrorData> {
        let wait = Duration::from_secs(wait_secs.unwrap_or(30).max(1));
        let mut last = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let url = mesh.desktop_url(node).await.map_err(internal)?;
            match Desktop::connect(&url, mesh.insecure(), wait).await {
                Ok(d) => return Ok(d),
                Err(e) if e.to_string().contains("closed") => last = Some(e),
                Err(e) => return Err(internal(e)),
            }
        }
        Err(internal(last.expect("set by a failed attempt")))
    }

    async fn open_files(
        &self,
        mesh: &Mesh,
        node: &str,
        wait_secs: Option<u64>,
    ) -> Result<Files, ErrorData> {
        let wait = Duration::from_secs(wait_secs.unwrap_or(30).max(1));
        let mut last = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let url = mesh.files_url(node).await.map_err(internal)?;
            match Files::connect(&url, mesh.insecure(), wait).await {
                Ok(f) => return Ok(f),
                Err(e) if e.to_string().contains("closed") => last = Some(e),
                Err(e) => return Err(internal(e)),
            }
        }
        Err(internal(last.expect("set by a failed attempt")))
    }

    fn session(&self, id: &str) -> Result<(Arc<Terminal>, String), ErrorData> {
        let mut map = self.cfg.sessions.map.lock().unwrap();
        let s = map.get_mut(id).ok_or_else(|| {
            err(format!(
                "no open terminal session '{id}' (closed, or never opened); see mesh_terminal list"
            ))
        })?;
        s.last_used = Instant::now();
        Ok((s.term.clone(), s.device.clone()))
    }

    fn check_terminal_cap(&self) -> Result<(), ErrorData> {
        self.check_cap_locked(&mut self.cfg.sessions.map.lock().unwrap())
    }

    /// Enforce `[terminal] max_sessions` (0 = unlimited), forgetting sessions that have closed.
    fn check_cap_locked(&self, map: &mut HashMap<String, Session>) -> Result<(), ErrorData> {
        map.retain(|_, s| !s.term.is_closed());
        let max = self.cfg.max_terminals;
        if max > 0 && map.len() >= max {
            return Err(err(format!(
                "{} terminal sessions are already open (limit {max}, set [terminal] max_sessions in config.toml; 0 = unlimited). Close one with mesh_terminal close; mesh_terminal list shows them.",
                map.len()
            )));
        }
        Ok(())
    }

    /// Turn a read into tool output, forgetting the session if its terminal closed.
    fn finish_read(&self, id: &str, c: Chunk, prefix: String) -> Result<CallToolResult, ErrorData> {
        if c.closed {
            self.cfg.sessions.map.lock().unwrap().remove(id);
        }
        let mut out = prefix;
        if c.text.is_empty() {
            out.push_str("[no output]");
        } else {
            out.push_str(&c.text);
        }
        if c.closed {
            out.push_str("\n[terminal session closed]");
        }
        text(out)
    }

    fn outcome_text(&self, inst: usize, o: Outcome) -> Result<CallToolResult, ErrorData> {
        match o {
            Outcome::Done(out) => text(out),
            Outcome::Pending(rid) => text(format!(
                "No output yet. The command may still be running. Call mesh_get_result with command_id \"{}\" to collect it.",
                self.fleet.command_id(inst, &rid)
            )),
        }
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "meshcentral-mcp",
    instructions = "Troubleshoot devices managed by MeshCentral. Find a device with mesh_list_devices and use its id with the other tools. mesh_run_command for one-off commands, mesh_terminal for interactive shells, mesh_files for files, mesh_desktop to see and control the screen (batch steps into one call), mesh_device_details for hardware and OS details."
)]
impl ServerHandler for MeshServer {}
