//! File transfer over MeshCentral's relay tunnel (protocol 5, the web UI's Files
//! tab and `meshctrl upload` / `download`).
//!
//! After the agent joins ("c") the client sends "5". Download: JSON `start` /
//! `startack` / `ack`; the agent sends binary blocks `[4-byte header][data]`
//! where bit 0 of header byte 3 marks the last block. Upload: JSON `upload`,
//! answered by `uploadstart`; binary blocks (a 0 byte is put in front of any block
//! that starts with 0 or `{`, so it can't be mistaken for JSON), each answered by
//! `uploadack`; then `uploaddone`. Each call opens its own tunnel.

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Longest the device may stay silent mid-transfer.
const STALL: Duration = Duration::from_secs(60);
/// Bytes of file data per upload block.
const BLOCK: usize = 65_564;
/// Upload blocks sent before waiting for acknowledgements.
const IN_FLIGHT: usize = 16;

enum Incoming {
    Json(Value),
    Data(Vec<u8>),
}

pub struct Files {
    ws: Ws,
}

impl Files {
    /// Connect to the relay and wait for the agent to join (up to `wait`, which
    /// includes any consent prompt on the device).
    pub async fn connect(url: &str, wait: Duration) -> Result<Self> {
        let (mut ws, _) = timeout(Duration::from_secs(15), connect_async(url))
            .await
            .context("file transfer connect timed out")?
            .context("file transfer websocket handshake failed")?;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, ws.next()).await {
                Err(_) => bail!(
                    "the device did not join within {}s (offline, no file rights, or its consent prompt was not accepted)",
                    wait.as_secs()
                ),
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => bail!("connection closed before the device joined"),
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                // "c" (or "cr", recorded) means the agent has joined the tunnel.
                Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "c" || t.as_str() == "cr" => break,
                Ok(Some(Ok(_))) => {}
            }
        }
        ws.send(Message::Text("5".into())).await?; // 5 = files
        Ok(Files { ws })
    }

    async fn send_json(&mut self, v: &Value) -> Result<()> {
        self.ws.send(Message::Text(v.to_string().into())).await?;
        Ok(())
    }

    /// The next message from the device, answering its keep-alive pings. Agent
    /// replies to uploads arrive as binary frames holding JSON, so JSON is told
    /// from file data by its first byte, as the web UI does.
    async fn next(&mut self, wait: Duration) -> Result<Incoming> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = match timeout(left, self.ws.next()).await {
                Err(_) => bail!("the device stopped responding"),
                Ok(None) => bail!("connection closed"),
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                Ok(Some(Ok(m))) => m,
            };
            let bytes: Vec<u8> = match msg {
                Message::Text(t) => t.as_bytes().to_vec(),
                Message::Binary(b) => b.to_vec(),
                Message::Close(_) => bail!("connection closed"),
                _ => continue,
            };
            if bytes.first() == Some(&b'{') {
                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                    if v["ctrlChannel"] == "102938" {
                        if v["type"] == "ping" {
                            let _ = self.send_json(&json!({ "ctrlChannel": "102938", "type": "pong" })).await;
                        }
                        continue;
                    }
                    return Ok(Incoming::Json(v));
                }
            }
            return Ok(Incoming::Data(bytes));
        }
    }

    /// Download `path` from the device into `out`. Returns the bytes written.
    pub async fn download(&mut self, path: &str, out: &mut (dyn Write + Send)) -> Result<u64> {
        self.send_json(&json!({ "action": "download", "sub": "start", "id": path, "path": path })).await?;
        let (mut total, mut started) = (0u64, false);
        loop {
            match self.next(STALL).await? {
                Incoming::Json(v) if v["action"] == "download" && v["id"] == path => match v["sub"].as_str() {
                    Some("start") => {
                        started = true;
                        self.send_json(&json!({ "action": "download", "sub": "startack", "id": path })).await?;
                    }
                    Some("cancel") => bail!("the device could not open '{path}' (not found, a folder, or no permission)"),
                    _ => {}
                },
                Incoming::Data(b) if started && b.len() >= 4 => {
                    out.write_all(&b[4..]).context("writing the downloaded data")?;
                    total += (b.len() - 4) as u64;
                    if b[3] & 1 != 0 {
                        return Ok(total);
                    }
                    self.send_json(&json!({ "action": "download", "sub": "ack", "id": path })).await?;
                }
                _ => {}
            }
        }
    }

    /// Upload `src` (`size` bytes) to the full file path `dest` on the device,
    /// replacing any file already there. Returns the bytes sent.
    pub async fn upload(&mut self, dest: &str, src: &mut (dyn Read + Send), size: u64) -> Result<u64> {
        self.send_json(&json!({ "action": "upload", "reqid": "up", "path": dest, "size": size })).await?;
        loop {
            match self.next(STALL).await? {
                Incoming::Json(v) if v["reqid"] == "up" => match v["action"].as_str() {
                    Some("uploadstart") => break,
                    Some("uploaderror") => bail!("the device could not create '{dest}' (bad path, or no permission)"),
                    _ => {}
                },
                _ => {}
            }
        }

        let (mut sent, mut in_flight, mut eof) = (0u64, 0usize, false);
        loop {
            while !eof && in_flight < IN_FLIGHT {
                let mut buf = vec![0u8; BLOCK + 1];
                let n = src.read(&mut buf[1..]).context("reading the file to upload")?;
                if n == 0 {
                    eof = true;
                    break;
                }
                let start = if buf[1] == 0 || buf[1] == b'{' {
                    buf[0] = 0; // escape: the agent drops a leading 0 byte
                    0
                } else {
                    1
                };
                self.ws.send(Message::Binary(buf[start..=n].to_vec().into())).await?;
                sent += n as u64;
                in_flight += 1;
            }
            if eof && in_flight == 0 {
                break;
            }
            match self.next(STALL).await? {
                Incoming::Json(v) if v["reqid"] == "up" => match v["action"].as_str() {
                    Some("uploadack") => in_flight = in_flight.saturating_sub(1),
                    Some("uploaderror") => bail!("the device failed while writing '{dest}'"),
                    _ => {}
                },
                _ => {}
            }
        }

        self.send_json(&json!({ "action": "uploaddone", "reqid": "up" })).await?;
        loop {
            match self.next(Duration::from_secs(15)).await {
                Ok(Incoming::Json(v)) if v["reqid"] == "up" => match v["action"].as_str() {
                    Some("uploaddone") => return Ok(sent),
                    Some("uploaderror") => bail!("the device failed to finish writing '{dest}'"),
                    _ => {}
                },
                Ok(_) => {}
                Err(_) => bail!("all data was sent but the device did not confirm the file was saved"),
            }
        }
    }

    pub async fn finish(mut self) {
        let _ = self.ws.close(None).await;
    }
}
