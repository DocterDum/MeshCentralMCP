//! MCP tool surface. Transport-agnostic: main.rs serves this over stdio or HTTP.

use crate::audit;
use crate::desktop::{Button, Desktop};
use crate::files::Files;
use crate::mesh::{Mesh, Outcome, Shell};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use crate::terminal::{Chunk, Terminal};
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{schemars, tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Config {
    pub audit_path: String,
    /// Open terminal sessions allowed at once; 0 = unlimited.
    pub max_terminals: usize,
    /// Terminal sessions are server-wide, not per MCP session: some clients open
    /// a fresh MCP session for every tool call, which would otherwise kill them.
    pub sessions: Arc<Sessions>,
}

/// An open terminal, until it is closed, its shell exits, or the device drops.
struct Session {
    term: Arc<Terminal>,
    device: String,
    opened: Instant,
    last_used: Instant,
}

#[derive(Default)]
pub struct Sessions {
    map: Mutex<HashMap<String, Session>>,
    counter: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
pub struct MeshServer {
    mesh: Arc<Mesh>,
    cfg: Arc<Config>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListDevicesArgs {
    /// Only devices in this device group (exact name, case-insensitive).
    group: Option<String>,
    /// Only devices whose name contains this text (case-insensitive).
    name_contains: Option<String>,
    /// Only devices whose agent is currently connected.
    online_only: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct RunCommandArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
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

#[derive(Deserialize, schemars::JsonSchema)]
struct TerminalOpenArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// "powershell", "cmd", "sh" or "auto" (default: PowerShell on Windows, the login shell elsewhere).
    shell: Option<String>,
    /// Terminal width in columns (default 200).
    cols: Option<u32>,
    /// Terminal height in rows (default 50).
    rows: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TerminalSendArgs {
    /// The session_id returned by mesh_terminal_open.
    session_id: String,
    /// Text to type. Control characters work, e.g. "\u0003" is Ctrl-C.
    input: String,
    /// Press Enter after the input (default true). Set false for raw keystrokes such as Ctrl-C.
    enter: Option<bool>,
    /// Longest to wait for output, in seconds (default 30).
    wait_secs: Option<u64>,
    /// Return once output has stopped for this many milliseconds (default 1500).
    idle_ms: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TerminalReadArgs {
    /// The session_id returned by mesh_terminal_open.
    session_id: String,
    /// Longest to wait for output, in seconds (default 10).
    wait_secs: Option<u64>,
    /// Return once output has stopped for this many milliseconds (default 1500).
    idle_ms: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TerminalCloseArgs {
    /// The session_id returned by mesh_terminal_open.
    session_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ScreenshotArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Longest to wait for the device to join the remote-desktop session, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ClickArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Horizontal position in screen pixels, as in mesh_screenshot.
    x: u16,
    /// Vertical position in screen pixels, as in mesh_screenshot.
    y: u16,
    /// "left" (default), "right" or "middle".
    button: Option<String>,
    /// Double-click (default false).
    double: Option<bool>,
    /// Longest to wait for the device to join the remote-desktop session, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct TypeArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Text to type. A newline presses Enter and a tab presses Tab.
    text: String,
    /// Pause after each character, in milliseconds (default none).
    delay_ms: Option<u64>,
    /// Longest to wait for the device to join the remote-desktop session, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KeyArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Key to press: a letter or digit, f1-f12, enter, tab, escape, backspace, space, delete, insert, home, end, pageup, pagedown, up, down, left, right.
    key: String,
    /// Modifiers to hold while pressing it: ctrl, alt, shift, win.
    modifiers: Option<Vec<String>>,
    /// Longest to wait for the device to join the remote-desktop session, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FileDownloadArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Full path of the file on the device.
    path: String,
    /// Save the file here, on the machine running this MCP server, instead of returning its contents.
    save_to: Option<String>,
    /// Longest to wait for the device to join the transfer, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FileUploadArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
    /// Full destination file path on the device, including the file name.
    path: String,
    /// A file on the machine running this MCP server to upload.
    local_path: Option<String>,
    /// Text to upload as the file's contents, instead of local_path.
    content: Option<String>,
    /// Longest to wait for the device to join the transfer, in seconds (default 30).
    wait_secs: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DeviceDetailsArgs {
    /// Full node id from mesh_list_devices (e.g. "node//...").
    device: String,
}

fn err(msg: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(msg.into(), None)
}

fn internal(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

#[tool_router]
impl MeshServer {
    pub fn new(mesh: Arc<Mesh>, cfg: Arc<Config>) -> Self {
        Self { mesh, cfg, tool_router: Self::tool_router() }
    }

    #[tool(description = "List MeshCentral device groups.", annotations(read_only_hint = true))]
    async fn mesh_list_groups(&self) -> Result<CallToolResult, ErrorData> {
        let (groups, nodes) = self.mesh.inventory().await.map_err(internal)?;
        let mut out = String::new();
        for g in &groups {
            let n = nodes.iter().filter(|n| n.group_id == g.id).count();
            out.push_str(&format!("{}  ({} devices)\n", g.name, n));
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }

    #[tool(
        description = "List managed devices with group, online status and OS. Device names are not unique across groups.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_list_devices(
        &self,
        Parameters(a): Parameters<ListDevicesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (groups, nodes) = self.mesh.inventory().await.map_err(internal)?;
        let gname = |id: &str| groups.iter().find(|g| g.id == id).map(|g| g.name.as_str()).unwrap_or("?");
        let mut rows: Vec<String> = nodes
            .iter()
            .filter(|n| a.group.as_deref().is_none_or(|g| gname(&n.group_id).eq_ignore_ascii_case(g)))
            .filter(|n| {
                a.name_contains
                    .as_deref()
                    .is_none_or(|s| n.name.to_lowercase().contains(&s.to_lowercase()))
            })
            .filter(|n| !a.online_only.unwrap_or(false) || n.online)
            .map(|n| {
                format!(
                    "{} | id: {} | group: {} | {} | {}",
                    n.name,
                    n.id,
                    gname(&n.group_id),
                    if n.online { "online" } else { "offline" },
                    n.os
                )
            })
            .collect();
        rows.sort();
        let text = if rows.is_empty() { "no matching devices".to_string() } else { rows.join("\n") };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    #[tool(
        description = "Run a command on a managed device and return its output. Every call is written to an audit log. Keep timeout_secs below your client's own request timeout; if the wait ends first the command keeps running on the device (it cannot be cancelled from here) and its output is collected with mesh_get_result. Prefer several short commands over one long one.",
        annotations(read_only_hint = false, destructive_hint = true, open_world_hint = true)
    )]
    async fn mesh_run_command(
        &self,
        Parameters(a): Parameters<RunCommandArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let shell = Shell::parse(a.shell.as_deref().unwrap_or("auto")).map_err(|e| err(e.to_string()))?;
        let wait = Duration::from_secs(a.timeout_secs.unwrap_or(60).max(1));

        let started = std::time::Instant::now();
        let result = self.mesh.run(a.device.clone(), shell, a.command.clone(), wait).await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_run_command", "node_id": a.device,
                "shell": format!("{shell:?}"), "command": a.command,
                "ok": result.is_ok(), "ms": started.elapsed().as_millis() as u64,
                "output_bytes": match &result { Ok(Outcome::Done(s)) => s.len(), _ => 0 },
                "pending": matches!(result, Ok(Outcome::Pending(_))),
            }),
        );
        outcome_text(result.map_err(internal)?)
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
        outcome_text(self.mesh.result(a.command_id, wait).await.map_err(internal)?)
    }

    #[tool(
        description = "Open an interactive terminal on a device and return a session_id plus whatever the shell printed on start. It is a real terminal session: state (cd, variables) persists and output comes back raw, prompt included. Unlike mesh_run_command it is not blocked by, and cannot be wedged by, long-running jobs.",
        annotations(read_only_hint = false, destructive_hint = true, open_world_hint = true)
    )]
    async fn mesh_terminal_open(
        &self,
        Parameters(a): Parameters<TerminalOpenArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.check_terminal_cap()?;
        let want = a.shell.as_deref().unwrap_or("auto").to_ascii_lowercase();
        let protocol: u8 = match want.as_str() {
            "powershell" | "ps" => 6,
            "cmd" | "sh" | "bash" | "linux" => 1,
            "auto" | "" => {
                let (_, nodes) = self.mesh.inventory().await.map_err(internal)?;
                let windows = nodes
                    .iter()
                    .find(|n| n.id == a.device)
                    .is_some_and(|n| n.os.to_lowercase().contains("windows"));
                if windows { 6 } else { 1 }
            }
            other => return Err(err(format!("unknown shell '{other}' (use auto, powershell, cmd or sh)"))),
        };
        let term = self
            .mesh
            .open_terminal(&a.device, protocol, a.cols.unwrap_or(200), a.rows.unwrap_or(50))
            .await
            .map_err(internal)?;
        let term = Arc::new(term);
        let id = {
            let mut map = self.cfg.sessions.map.lock().unwrap();
            self.check_cap_locked(&mut map)?; // another open may have finished while we connected
            let n = self.cfg.sessions.counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let id = format!("term{n}");
            let now = Instant::now();
            map.insert(id.clone(), Session { term: term.clone(), device: a.device.clone(), opened: now, last_used: now });
            id
        };
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_terminal_open", "node_id": a.device, "session": id, "protocol": protocol }),
        );
        let chunk = term.read(Duration::from_millis(1500), Duration::from_secs(10)).await;
        self.finish_read(&id, chunk, format!("session_id: {id}\n"))
    }

    #[tool(
        description = "Type into an open terminal session and return the output that follows (raw, prompt included). Returns once output has arrived and then stopped for idle_ms, or after wait_secs. If a command is still running, call mesh_terminal_read for more. Ctrl-C: input \"\\u0003\" with enter=false.",
        annotations(read_only_hint = false, destructive_hint = true, open_world_hint = true)
    )]
    async fn mesh_terminal_send(
        &self,
        Parameters(a): Parameters<TerminalSendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (term, device) = self.session(&a.session_id)?;
        let mut text = a.input.clone();
        if a.enter.unwrap_or(true) {
            text.push('\r');
        }
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_terminal_send", "node_id": device, "session": a.session_id, "input": a.input, "enter": a.enter.unwrap_or(true) }),
        );
        term.send(&text).await.map_err(internal)?;
        let chunk = term
            .read(Duration::from_millis(a.idle_ms.unwrap_or(1500)), Duration::from_secs(a.wait_secs.unwrap_or(30).max(1)))
            .await;
        self.finish_read(&a.session_id, chunk, String::new())
    }

    #[tool(description = "Read more output from an open terminal session without typing anything (for a command still running).")]
    async fn mesh_terminal_read(
        &self,
        Parameters(a): Parameters<TerminalReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (term, _) = self.session(&a.session_id)?;
        let chunk = term
            .read(Duration::from_millis(a.idle_ms.unwrap_or(1500)), Duration::from_secs(a.wait_secs.unwrap_or(10)))
            .await;
        self.finish_read(&a.session_id, chunk, String::new())
    }

    #[tool(description = "Close a terminal session, ending its shell on the device.")]
    async fn mesh_terminal_close(
        &self,
        Parameters(a): Parameters<TerminalCloseArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let removed = self.cfg.sessions.map.lock().unwrap().remove(&a.session_id);
        let Some(s) = removed else {
            return Err(err(format!("no open terminal session '{}'", a.session_id)));
        };
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_terminal_close", "node_id": s.device, "session": a.session_id }),
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(format!("closed {}", a.session_id))]))
    }

    #[tool(
        description = "Show a device's system and hardware details, as on MeshCentral's Details tab: OS, agent, network adapters, BIOS, motherboard, CPU, GPU, RAM, storage and volumes. This is the server's stored copy, not a live read, so it can lag the device; the network section says when it was last updated.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_device_details(
        &self,
        Parameters(a): Parameters<DeviceDetailsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (sys, net) = self.mesh.device_details(&a.device).await.map_err(internal)?;
        let fallback = if sys.is_none() {
            let (_, nodes) = self.mesh.inventory().await.map_err(internal)?;
            nodes.into_iter().find(|n| n.id == a.device)
        } else {
            None
        };
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_device_details", "node_id": a.device, "found": sys.is_some() || net.is_some() }),
        );
        if sys.is_none() && net.is_none() && fallback.is_none() {
            return Err(err("no details for that device (unknown id, or this account lacks the device-details right)"));
        }
        let mut text = crate::details::render(sys.as_ref(), net.as_ref(), fallback.as_ref());
        if sys.is_none() {
            text.push_str("\n\n(The server has no stored hardware inventory for this device yet.)");
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    #[tool(
        description = "Download a file from a device. With save_to, the file is written to that path on the machine running this MCP server and only the size is returned. Without it, the file's contents are returned as text (binary files need save_to). path is the full path on the device, e.g. C:\\Windows\\Temp\\app.log."
    )]
    async fn mesh_file_download(
        &self,
        Parameters(a): Parameters<FileDownloadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = Instant::now();
        let result: Result<(String, u64), ErrorData> = async {
            let mut f = self.open_files(&a.device, a.wait_secs).await?;
            let r = match &a.save_to {
                Some(dest) => {
                    let mut file = std::fs::File::create(dest).map_err(|e| err(format!("cannot create '{dest}': {e}")))?;
                    let r = f.download(&a.path, &mut file).await;
                    drop(file);
                    if r.is_err() {
                        let _ = std::fs::remove_file(dest); // don't leave a partial file
                    }
                    r.map(|n| (format!("saved {n} bytes to {dest}"), n)).map_err(internal)
                }
                None => {
                    let mut buf = Vec::new();
                    match f.download(&a.path, &mut buf).await {
                        Ok(n) => String::from_utf8(buf)
                            .map(|t| (t, n))
                            .map_err(|_| err(format!("'{}' is a binary file ({n} bytes); use save_to to save it on the machine running this MCP server", a.path))),
                        Err(e) => Err(internal(e)),
                    }
                }
            };
            f.finish().await;
            r
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_file_download", "node_id": a.device, "path": a.path, "save_to": a.save_to,
                "ok": result.is_ok(), "bytes": result.as_ref().map(|r| r.1).unwrap_or(0), "ms": started.elapsed().as_millis() as u64,
            }),
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(result?.0)]))
    }

    #[tool(
        description = "Upload a file to a device, replacing any file already at that path. Give either local_path (a file on the machine running this MCP server) or content (text). path is the full destination file path on the device, including the file name, e.g. C:\\Windows\\Temp\\fix.ps1."
    )]
    async fn mesh_file_upload(
        &self,
        Parameters(a): Parameters<FileUploadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = Instant::now();
        let source: Result<(Box<dyn std::io::Read + Send>, u64), ErrorData> = match (&a.local_path, &a.content) {
            (Some(p), None) => std::fs::File::open(p)
                .and_then(|f| f.metadata().map(|m| (f, m.len())))
                .map(|(f, n)| (Box::new(f) as Box<dyn std::io::Read + Send>, n))
                .map_err(|e| err(format!("cannot read '{p}': {e}"))),
            (None, Some(c)) => Ok((Box::new(std::io::Cursor::new(c.clone().into_bytes())), c.len() as u64)),
            _ => Err(err("give exactly one of local_path or content")),
        };
        let result: Result<u64, ErrorData> = async {
            let (mut src, size) = source?;
            let mut f = self.open_files(&a.device, a.wait_secs).await?;
            let r = f.upload(&a.path, &mut *src, size).await.map_err(internal);
            f.finish().await;
            r
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({
                "tool": "mesh_file_upload", "node_id": a.device, "path": a.path, "local_path": a.local_path,
                "content_bytes": a.content.as_ref().map(|c| c.len()),
                "ok": result.is_ok(), "bytes": result.as_ref().copied().unwrap_or(0), "ms": started.elapsed().as_millis() as u64,
            }),
        );
        let n = result?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!("uploaded {n} bytes to {}", a.path))]))
    }

    #[tool(
        description = "Take a screenshot of a device's screen (its logged-in desktop) over MeshCentral's remote-desktop channel. Coordinates for mesh_click are in this image's pixels, which are the device's real screen pixels, though a client may display a scaled copy."
    )]
    async fn mesh_screenshot(
        &self,
        Parameters(a): Parameters<ScreenshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = Instant::now();
        let result = async {
            let mut d = self.open_desktop(&a.device, a.wait_secs).await?;
            let shot = d.screenshot(Duration::from_secs(25)).await.map_err(internal);
            d.finish().await;
            shot
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_screenshot", "node_id": a.device, "ok": result.is_ok(), "ms": started.elapsed().as_millis() as u64 }),
        );
        let shot = result?;
        let text = format!("Screen is {}x{} pixels.", shot.width, shot.height);
        Ok(CallToolResult::success(vec![
            ContentBlock::text(text),
            ContentBlock::image(B64.encode(&shot.jpeg), "image/jpeg"),
        ]))
    }

    #[tool(description = "Click (or double-click) a position on a device's screen. x and y are screen pixels, as in mesh_screenshot.")]
    async fn mesh_click(&self, Parameters(a): Parameters<ClickArgs>) -> Result<CallToolResult, ErrorData> {
        let button = Button::parse(a.button.as_deref().unwrap_or("left")).map_err(|e| err(e.to_string()))?;
        let result = async {
            let mut d = self.open_desktop(&a.device, a.wait_secs).await?;
            let r = d.click(a.x, a.y, button, a.double.unwrap_or(false)).await.map_err(|e| err(e.to_string()));
            d.finish().await;
            r
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_click", "node_id": a.device, "x": a.x, "y": a.y, "button": a.button, "double": a.double.unwrap_or(false), "ok": result.is_ok() }),
        );
        result?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!("clicked ({}, {})", a.x, a.y))]))
    }

    #[tool(description = "Type text into a device's screen, one character at a time, with an optional delay after each. Goes to whatever has keyboard focus. A newline presses Enter, a tab presses Tab.")]
    async fn mesh_type(&self, Parameters(a): Parameters<TypeArgs>) -> Result<CallToolResult, ErrorData> {
        let delay = a.delay_ms.map(Duration::from_millis);
        let result = async {
            let mut d = self.open_desktop(&a.device, a.wait_secs).await?;
            let r = d.type_text(&a.text, delay).await.map_err(internal);
            d.finish().await;
            r
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_type", "node_id": a.device, "text": a.text, "delay_ms": a.delay_ms, "ok": result.is_ok() }),
        );
        result?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!("typed {} characters", a.text.chars().count()))]))
    }

    #[tool(description = "Press a key on a device's screen, optionally holding modifiers, e.g. key \"c\" with modifiers [\"ctrl\"], or key \"enter\".")]
    async fn mesh_key(&self, Parameters(a): Parameters<KeyArgs>) -> Result<CallToolResult, ErrorData> {
        let mods = a.modifiers.clone().unwrap_or_default();
        let result = async {
            let mut d = self.open_desktop(&a.device, a.wait_secs).await?;
            let r = d.key(&a.key, &mods).await.map_err(|e| err(e.to_string()));
            d.finish().await;
            r
        }
        .await;
        audit::log(
            &self.cfg.audit_path,
            serde_json::json!({ "tool": "mesh_key", "node_id": a.device, "key": a.key, "modifiers": mods, "ok": result.is_ok() }),
        );
        result?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!("pressed {}", a.key))]))
    }

    #[tool(description = "List open terminal sessions with their device, age and idle time.", annotations(read_only_hint = true))]
    async fn mesh_terminal_list(&self) -> Result<CallToolResult, ErrorData> {
        let mut map = self.cfg.sessions.map.lock().unwrap();
        map.retain(|_, s| !s.term.is_closed());
        let mut rows: Vec<String> = map
            .iter()
            .map(|(id, s)| {
                format!("{id} | device: {} | open {}s | idle {}s", s.device, s.opened.elapsed().as_secs(), s.last_used.elapsed().as_secs())
            })
            .collect();
        rows.sort();
        let text = if rows.is_empty() { "no open terminal sessions".to_string() } else { rows.join("\n") };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

impl MeshServer {
    /// Open a remote-desktop tunnel to a device and wait for its screen.
    async fn open_desktop(&self, device: &str, wait_secs: Option<u64>) -> Result<Desktop, ErrorData> {
        let wait = Duration::from_secs(wait_secs.unwrap_or(30).max(1));
        // A tunnel opened right after another can be dropped while the agent is still
        // closing the last one; try once more in that case.
        let mut last = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let url = self.mesh.desktop_url(device).await.map_err(internal)?;
            match Desktop::connect(&url, wait).await {
                Ok(d) => return Ok(d),
                Err(e) if e.to_string().contains("closed") => last = Some(e),
                Err(e) => return Err(internal(e)),
            }
        }
        Err(internal(last.unwrap()))
    }

    /// Open a file-transfer tunnel to a device.
    async fn open_files(&self, device: &str, wait_secs: Option<u64>) -> Result<Files, ErrorData> {
        let wait = Duration::from_secs(wait_secs.unwrap_or(30).max(1));
        // As with the desktop: a tunnel opened right after another can be dropped; retry once.
        let mut last = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let url = self.mesh.files_url(device).await.map_err(internal)?;
            match Files::connect(&url, wait).await {
                Ok(f) => return Ok(f),
                Err(e) if e.to_string().contains("closed") => last = Some(e),
                Err(e) => return Err(internal(e)),
            }
        }
        Err(internal(last.unwrap()))
    }

    fn session(&self, id: &str) -> Result<(Arc<Terminal>, String), ErrorData> {
        let mut map = self.cfg.sessions.map.lock().unwrap();
        let s = map
            .get_mut(id)
            .ok_or_else(|| err(format!("no open terminal session '{id}' (closed, or never opened); see mesh_terminal_list")))?;
        s.last_used = Instant::now();
        Ok((s.term.clone(), s.device.clone()))
    }

    fn check_terminal_cap(&self) -> Result<(), ErrorData> {
        self.check_cap_locked(&mut self.cfg.sessions.map.lock().unwrap())
    }

    /// Enforce MESH_MAX_TERMINALS (0 = unlimited), forgetting sessions that have closed.
    fn check_cap_locked(&self, map: &mut HashMap<String, Session>) -> Result<(), ErrorData> {
        map.retain(|_, s| !s.term.is_closed());
        let max = self.cfg.max_terminals;
        if max > 0 && map.len() >= max {
            return Err(err(format!(
                "{} terminal sessions are already open (limit {max}, set MESH_MAX_TERMINALS; 0 = unlimited). Close one with mesh_terminal_close; mesh_terminal_list shows them.",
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
        let mut text = prefix;
        if c.text.is_empty() {
            text.push_str("[no output]");
        } else {
            text.push_str(&c.text);
        }
        if c.closed {
            text.push_str("\n[terminal session closed]");
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

fn outcome_text(o: Outcome) -> Result<CallToolResult, ErrorData> {
    let text = match o {
        Outcome::Done(out) => out,
        Outcome::Pending(id) => format!(
            "No output yet. The command may still be running. Call mesh_get_result with command_id \"{id}\" to collect it."
        ),
    };
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[tool_handler(
    router = self.tool_router,
    instructions = "Troubleshoot devices managed by MeshCentral."
)]
impl ServerHandler for MeshServer {}
