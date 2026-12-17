//! File transfer over MeshCentral's relay tunnel (protocol 5, the web UI's Files
//! tab and `meshctrl upload` / `download`).
//!
//! After the agent joins ("c") the client sends "5". Download: JSON `start` /
//! `startack` / `ack`; the agent sends binary blocks `[4-byte header][data]`
//! where bit 0 of header byte 3 marks the last block. Upload: JSON `upload`,
//! answered by `uploadstart`; binary blocks (a 0 byte is put in front of any block
//! that starts with 0 or `{`, so it can't be mistaken for JSON), each answered by
//! `uploadack`; then `uploaddone`. Each call opens its own tunnel.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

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
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => {
                    bail!("connection closed before the device joined")
                }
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
            if bytes.first() == Some(&b'{')
                && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            {
                if v["ctrlChannel"] == "102938" {
                    if v["type"] == "ping" {
                        let _ = self
                            .send_json(&json!({ "ctrlChannel": "102938", "type": "pong" }))
                            .await;
                    }
                    continue;
                }
                return Ok(Incoming::Json(v));
            }
            return Ok(Incoming::Data(bytes));
        }
    }

    /// Download `path` from the device into `out`. Returns the bytes written.
    pub async fn download(&mut self, path: &str, out: &mut (dyn Write + Send)) -> Result<u64> {
        self.send_json(&json!({ "action": "download", "sub": "start", "id": path, "path": path }))
            .await?;
        let (mut total, mut started) = (0u64, false);
        loop {
            match self.next(STALL).await? {
                Incoming::Json(v) if v["action"] == "download" && v["id"] == path => {
                    match v["sub"].as_str() {
                        Some("start") => {
                            started = true;
                            self.send_json(
                                &json!({ "action": "download", "sub": "startack", "id": path }),
                            )
                            .await?;
                        }
                        Some("cancel") => bail!(
                            "the device could not open '{path}' (not found, a folder, or no permission)"
                        ),
                        _ => {}
                    }
                }
                Incoming::Data(b) if started && b.len() >= 4 => {
                    out.write_all(&b[4..])
                        .context("writing the downloaded data")?;
                    total += (b.len() - 4) as u64;
                    if b[3] & 1 != 0 {
                        return Ok(total);
                    }
                    self.send_json(&json!({ "action": "download", "sub": "ack", "id": path }))
                        .await?;
                }
                _ => {}
            }
        }
    }

    /// Upload `src` (`size` bytes) to the full file path `dest` on the device,
    /// replacing any file already there. Returns the bytes sent.
    pub async fn upload(
        &mut self,
        dest: &str,
        src: &mut (dyn Read + Send),
        size: u64,
    ) -> Result<u64> {
        self.send_json(&json!({ "action": "upload", "reqid": "up", "path": dest, "size": size }))
            .await?;
        loop {
            match self.next(STALL).await? {
                Incoming::Json(v) if v["reqid"] == "up" => match v["action"].as_str() {
                    Some("uploadstart") => break,
                    Some("uploaderror") => {
                        bail!("the device could not create '{dest}' (bad path, or no permission)")
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        let (mut sent, mut in_flight, mut eof) = (0u64, 0usize, false);
        loop {
            while !eof && in_flight < IN_FLIGHT {
                let mut buf = vec![0u8; BLOCK + 1];
                let n = src
                    .read(&mut buf[1..])
                    .context("reading the file to upload")?;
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
                self.ws
                    .send(Message::Binary(buf[start..=n].to_vec().into()))
                    .await?;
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

        self.send_json(&json!({ "action": "uploaddone", "reqid": "up" }))
            .await?;
        loop {
            match self.next(Duration::from_secs(15)).await {
                Ok(Incoming::Json(v)) if v["reqid"] == "up" => match v["action"].as_str() {
                    Some("uploaddone") => return Ok(sent),
                    Some("uploaderror") => bail!("the device failed to finish writing '{dest}'"),
                    _ => {}
                },
                Ok(_) => {}
                Err(_) => {
                    bail!("all data was sent but the device did not confirm the file was saved")
                }
            }
        }
    }

    /// List a folder. `None` if it doesn't exist or can't be read. On Windows an
    /// empty path lists the drives.
    pub async fn list(&mut self, path: &str) -> Result<Option<Vec<Entry>>> {
        self.send_json(&json!({ "action": "ls", "reqid": 1, "path": path }))
            .await?;
        loop {
            // The reply has no "action": it is the folder's path and contents.
            if let Incoming::Json(v) = self.next(STALL).await?
                && v.get("dir").is_some()
                && v["path"] == path
            {
                let Some(items) = v["dir"].as_array() else {
                    return Ok(None);
                };
                let mut entries: Vec<Entry> = items
                    .iter()
                    .filter_map(|e| {
                        Some(Entry {
                            name: e["n"].as_str()?.to_string(),
                            kind: match e["t"].as_u64() {
                                Some(1) => Kind::Drive,
                                Some(2) => Kind::Folder,
                                _ => Kind::File,
                            },
                            size: e["s"].as_u64(),
                            free: e["f"].as_u64(),
                            modified: match &e["d"] {
                                Value::String(s) => Some(s.clone()),
                                Value::Null => None,
                                other => Some(other.to_string()),
                            },
                        })
                    })
                    .collect();
                entries.sort_by(|a, b| {
                    (a.kind as u8, a.name.to_lowercase())
                        .cmp(&(b.kind as u8, b.name.to_lowercase()))
                });
                return Ok(Some(entries));
            }
        }
    }

    /// Whether `name` is in folder `parent`, by listing it.
    async fn exists(&mut self, parent: &str, name: &str) -> Result<bool> {
        Ok(self
            .list(parent)
            .await?
            .is_some_and(|l| l.iter().any(|e| e.name.eq_ignore_ascii_case(name))))
    }

    /// Delete a file or folder (`recursive` for a folder that isn't empty). The
    /// agent sends no reply, so the folder is listed afterwards to confirm.
    pub async fn delete(&mut self, path: &str, recursive: bool) -> Result<()> {
        let (parent, name) = split_path(path)?;
        self.send_json(&json!({ "action": "rm", "reqid": 1, "path": parent, "delfiles": [name], "rec": recursive }))
            .await?;
        if self.exists(&parent, &name).await? {
            bail!(
                "'{path}' is still there (in use, no permission{})",
                if recursive {
                    ""
                } else {
                    ", or a folder that isn't empty: set recursive"
                }
            );
        }
        Ok(())
    }

    /// Rename (within its folder) a file or folder; `new_name` is just the name.
    pub async fn rename(&mut self, path: &str, new_name: &str) -> Result<()> {
        let (parent, name) = split_path(path)?;
        self.send_json(&json!({ "action": "rename", "reqid": 1, "path": parent, "oldname": name, "newname": new_name }))
            .await?;
        if !self.exists(&parent, new_name).await? {
            bail!("'{path}' was not renamed (not found, name taken, or no permission)");
        }
        Ok(())
    }

    /// Create a folder (and any missing parents, as the agent does).
    pub async fn mkdir(&mut self, path: &str) -> Result<()> {
        let (parent, name) = split_path(path)?;
        self.send_json(&json!({ "action": "mkdir", "reqid": 1, "path": path }))
            .await?;
        if !self.exists(&parent, &name).await? {
            bail!("'{path}' was not created (bad path, or no permission)");
        }
        Ok(())
    }

    pub async fn finish(mut self) {
        let _ = self.ws.close(None).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Drive = 0,
    Folder = 1,
    File = 2,
}

pub struct Entry {
    pub name: String,
    pub kind: Kind,
    /// Bytes (file size, or a drive's total size).
    pub size: Option<u64>,
    /// A drive's free bytes.
    pub free: Option<u64>,
    /// As the agent reports it.
    pub modified: Option<String>,
}

/// Split a full path into its parent folder and final name. A drive root's
/// parent keeps its separator ("C:\" rather than "C:").
fn split_path(path: &str) -> Result<(String, String)> {
    let p = path.trim_end_matches(['/', '\\']);
    let i = p
        .rfind(['/', '\\'])
        .ok_or_else(|| anyhow!("'{path}' needs a folder, e.g. C:\\Temp\\name or /tmp/name"))?;
    let (parent, name) = (&p[..i], &p[i + 1..]);
    if name.is_empty() {
        bail!("'{path}' has no file or folder name");
    }
    let parent = if parent.is_empty() || parent.ends_with(':') {
        &p[..=i]
    } else {
        parent
    };
    Ok((parent.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(p: &str) -> (String, String) {
        split_path(p).unwrap()
    }

    #[test]
    fn paths_split_into_folder_and_name() {
        assert_eq!(split(r"C:\Temp\a.txt"), (r"C:\Temp".into(), "a.txt".into()));
        assert_eq!(split(r"C:\a.txt"), (r"C:\".into(), "a.txt".into()));
        assert_eq!(split(r"C:\Temp\dir\"), (r"C:\Temp".into(), "dir".into()));
        assert_eq!(split("C:/Temp/a.txt"), ("C:/Temp".into(), "a.txt".into()));
        assert_eq!(split("/tmp/x"), ("/tmp".into(), "x".into()));
        assert_eq!(split("/x"), ("/".into(), "x".into()));
        assert!(split_path("noslash").is_err());
    }
}
