//! Remote desktop (KVM) over MeshCentral's relay tunnel: screenshot, mouse, keyboard.
//!
//! The protocol is the one the web UI's Desktop tab speaks (agent-desktop /
//! agent-redir-ws in the MeshCentral source, and the agent's native KVM code).
//! Binary commands are `[cmd u16][size u16][payload]` (big-endian, `size`
//! includes the 4 header bytes); the agent pads packets to 8 bytes and wraps very
//! large commands in a jumbo header (cmd 27). Screen content arrives as JPEG tiles
//! (cmd 3, each with an x,y position); cmd 7 gives the screen size.
//!
//! Multiple monitors: cmd 82 lists each monitor's id, position and size, cmd 11
//! says which is selected (65535 = all, captured as one combined image), and
//! cmd 12 selects one. Mouse coordinates are relative to the selected monitor; the
//! agent adds its offset within the virtual desktop. The selection lives in the
//! agent's KVM process, not the connection, so it is always set explicitly.
//!
//! IP-KVM devices (MeshCentral with IP-KVM support: Comet, PiKVM, BliKVM,
//! JetKVM) have no agent: the server is the desktop peer and relays the KVM's
//! H.264 stream as cmd 91 (`[u8 codec, 1 = H.264 Annex-B][u8 flags, 1 = key,
//! 2 = reset][u16 0][u32 timestamp ms][access unit]`), keyframes carrying their
//! SPS/PPS. It streams only to viewers that offered H.264 in an options message
//! before "2", and says "requires H.264" (cmd 17) otherwise. Unpausing (cmd 8)
//! replays the server's cached group of pictures (keyframe and the deltas since);
//! that and cmd 6 resync a viewer at most once per 5 seconds. Monitor and
//! compression commands are ignored; input is the same as for agents. Video is
//! decoded with OpenH264, compiled from source.
//!
//! A `Desktop` is kept open between tool calls (see server.rs). Its screen
//! stream runs only while a screenshot is being taken: while it runs, the agent
//! applies input only between frames (measured at about 3 characters a second).

use crate::ws::Ws;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

struct Frame {
    cmd: u16,
    data: Vec<u8>,
}

/// A command whose bytes continue in the next websocket messages.
struct Partial {
    cmd: u16,
    size: usize,
    buf: Vec<u8>,
}

/// Reassembles commands from websocket messages.
#[derive(Default)]
struct Reader {
    partial: Option<Partial>,
}

impl Reader {
    fn feed(&mut self, b: &[u8]) -> Option<Frame> {
        if let Some(p) = self.partial.as_mut() {
            p.buf.extend_from_slice(b);
            if p.buf.len() >= p.size {
                let mut p = self.partial.take().unwrap();
                p.buf.truncate(p.size);
                return Some(Frame {
                    cmd: p.cmd,
                    data: p.buf,
                });
            }
            return None;
        }
        if b.len() < 4 {
            return None;
        }
        let (mut cmd, mut size, mut view) = (
            u16::from_be_bytes([b[0], b[1]]),
            u16::from_be_bytes([b[2], b[3]]) as usize,
            b,
        );
        if cmd == 27 && size == 8 && b.len() >= 10 {
            // Jumbo wrapper: the real command follows, with a 24-bit size.
            cmd = u16::from_be_bytes([b[8], b[9]]);
            size = ((b[5] as usize) << 16) | ((b[6] as usize) << 8) | b[7] as usize;
            view = &b[8..];
        }
        if size > view.len() {
            self.partial = Some(Partial {
                cmd,
                size,
                buf: view.to_vec(),
            });
            return None;
        }
        Some(Frame {
            cmd,
            data: view[..size].to_vec(),
        })
    }
}

/// H.264 video (IP-KVM devices).
const VIDEO: u16 = 91;
const VIDEO_KEY: u8 = 1;
const VIDEO_RESET: u8 = 2;

/// Sent before "2": IP-KVM devices stream only to viewers that can decode H.264.
/// Agents store connection options and use none of these, so it is always sent.
const VIDEO_OPTIONS: &str = r#"{"type":"options","vcodecs":["h264"]}"#;

/// Text the device shows instead of the screen: cmd 17 (MNG_KVM_MESSAGE, for
/// example the IP-KVM "requires H.264") or a cmd 65 alert (alerts starting with
/// '.' are debug output).
fn refusal(f: &Frame) -> Option<String> {
    if !matches!(f.cmd, 17 | 65) || f.data.len() <= 4 {
        return None;
    }
    let text = String::from_utf8_lossy(&f.data[4..]);
    let text = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if text.is_empty() || (f.cmd == 65 && text.starts_with('.')) {
        return None;
    }
    Some(text.to_string())
}

/// A console message (`{"type":"console","msg":...}`), such as a consent prompt
/// or an IP-KVM waiting for its device. `Some(None)` clears the last one.
fn console_text(t: &str) -> Option<Option<String>> {
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    if v.get("type")?.as_str()? != "console" {
        return None;
    }
    Some(
        v.get("msg")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(String::from),
    )
}

/// For an IP-KVM device the server can't reach: whether a console message says
/// the server is waiting for it because connecting failed (`msgid` 18 with a
/// status code other than "connecting"). `None` for other messages, including
/// the empty one that clears the last before a new reason.
fn ipkvm_failing(t: &str) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    if v.get("type")?.as_str()? != "console" || !v.get("msg")?.is_string() {
        return None;
    }
    let code = v.get("code").and_then(|c| c.as_str());
    Some(
        v.get("msgid").and_then(|m| m.as_u64()) == Some(18)
            && code.is_some_and(|c| c != "connecting"),
    )
}

/// How long an IP-KVM device may stay in a failed state before connecting gives
/// up: the server retries every few seconds, so a passing failure can recover.
const IPKVM_FAIL_GRACE: Duration = Duration::from_secs(6);

/// " (the device said: ...)" for error messages, if it said anything.
fn said(console: &Option<String>) -> String {
    console
        .as_ref()
        .map(|m| format!(" (the device said: {m})"))
        .unwrap_or_default()
}

/// Decodes cmd 91 commands, keeping the newest picture.
#[derive(Default)]
struct Video {
    decoder: Option<openh264::decoder::Decoder>,
    picture: Option<image::RgbImage>,
    /// Arrival time and timestamp of the previous command.
    last: Option<(Instant, u32)>,
    /// Commands in a row that arrived at the pace they were captured: the replayed
    /// group of pictures is done and this is live video.
    live: u32,
    error: Option<String>,
}

impl Video {
    /// Feed one cmd 91 command (header included), received at `now`. Delta
    /// frames before the first keyframe are skipped. Returns whether a picture
    /// was decoded.
    fn feed(&mut self, data: &[u8], now: Instant) -> bool {
        if data.len() < 12 || data[4] != 1 {
            return false; // Not H.264
        }
        let flags = data[5];
        let ts = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
        if flags & VIDEO_RESET != 0 {
            // Stream restart, or the start of a replayed group of pictures.
            self.decoder = None;
            self.last = None;
            self.live = 0;
        }
        if flags & VIDEO_KEY != 0 && self.decoder.is_none() {
            // No flushing after each access unit (the crate's default): with
            // non-reference frames, as the GL.iNet Comet sends, flushing runs the
            // decoder out of picture buffers and every later frame fails.
            let config = openh264::decoder::DecoderConfig::new()
                .flush_after_decode(openh264::decoder::Flush::NoFlush);
            match openh264::decoder::Decoder::with_api_config(
                openh264::OpenH264API::from_source(),
                config,
            ) {
                Ok(d) => self.decoder = Some(d),
                Err(e) => {
                    self.error = Some(e.to_string());
                    return false;
                }
            }
        }
        let Some(decoder) = self.decoder.as_mut() else {
            return false;
        };
        if let Some((at, prev)) = self.last {
            let arrived = now.saturating_duration_since(at).as_millis() as u64;
            let span = ts.wrapping_sub(prev) as u64;
            if span > 0 && span < 10_000 {
                self.live = if arrived * 2 >= span {
                    self.live + 1
                } else {
                    0
                };
            }
        }
        self.last = Some((now, ts));
        match decoder.decode(&data[12..]) {
            Ok(Some(yuv)) => {
                use openh264::formats::YUVSource;
                let (w, h) = yuv.dimensions();
                let mut rgb = vec![0; w * h * 3];
                yuv.write_rgb8(&mut rgb);
                self.picture = image::RgbImage::from_raw(w as u32, h as u32, rgb);
                true
            }
            Ok(None) => false,
            Err(e) => {
                // Wait for the next keyframe.
                self.error = Some(e.to_string());
                self.decoder = None;
                self.last = None;
                self.live = 0;
                false
            }
        }
    }

    /// The picture is current: live video follows it.
    fn caught_up(&self) -> bool {
        self.picture.is_some() && self.live >= 2
    }
}

/// One monitor, as the agent reports it.
#[derive(Clone, Copy)]
pub struct Display {
    pub id: u16,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

pub struct Desktop {
    ws: Ws,
    reader: Reader,
    /// The screen arrives as H.264 video (an IP-KVM device), not JPEG tiles.
    h264: bool,
    /// Picture decoded while connecting, used by a screenshot right after.
    fresh: Option<(image::RgbImage, Instant)>,
    /// Last console message, explains a failure to connect.
    console: Option<String>,
    /// Size of what is captured: the selected monitor, or all of them.
    pub width: u16,
    pub height: u16,
    /// The device has more than one monitor.
    pub multi: bool,
    /// The device's monitors (from cmd 82).
    pub displays: Vec<Display>,
    /// Selected monitor; 0 = all of them (or the only one).
    pub selected: u16,
}

pub struct Shot {
    pub jpeg: Vec<u8>,
    /// Part of the screen in the image, in screen pixels: x, y, width, height.
    pub region: (u32, u32, u32, u32),
    /// Image size.
    pub image_width: u32,
    pub image_height: u32,
}

#[derive(Clone, Copy)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "left" | "" => Button::Left,
            "right" => Button::Right,
            "middle" => Button::Middle,
            other => bail!("unknown button '{other}' (use left, right or middle)"),
        })
    }

    /// (press, release) flags of a mouse message.
    fn flags(self) -> (u8, u8) {
        match self {
            Button::Left => (0x02, 0x04),
            Button::Right => (0x08, 0x10),
            Button::Middle => (0x20, 0x40),
        }
    }
}

/// Windows virtual-key code and whether it is an "extended" key.
fn key_code(name: &str) -> Option<(u8, bool)> {
    let n = name.to_ascii_lowercase().replace(['_', ' '], "");
    Some(match n.as_str() {
        "enter" | "return" => (13, false),
        "tab" => (9, false),
        "escape" | "esc" => (27, false),
        "backspace" => (8, false),
        "space" => (32, false),
        "capslock" => (20, false),
        "delete" | "del" => (46, true),
        "insert" | "ins" => (45, true),
        "home" => (36, true),
        "end" => (35, true),
        "pageup" | "pgup" => (33, true),
        "pagedown" | "pgdn" => (34, true),
        "up" => (38, true),
        "down" => (40, true),
        "left" => (37, true),
        "right" => (39, true),
        "ctrl" | "control" => (17, false),
        "alt" => (18, false),
        "shift" => (16, false),
        "win" | "windows" | "super" | "meta" | "cmd" => (0x5B, true),
        "menu" | "apps" | "contextmenu" => (0x5D, true),
        "printscreen" | "prtsc" => (0x2C, true),
        "pause" | "break" => (0x13, false),
        "numlock" => (0x90, true),
        "scrolllock" => (0x91, false),
        "multiply" => (0x6A, false),
        "add" => (0x6B, false),
        "subtract" => (0x6D, false),
        "decimal" => (0x6E, false),
        "divide" => (0x6F, true),
        ";" => (0xBA, false),
        "=" => (0xBB, false),
        "," => (0xBC, false),
        "-" => (0xBD, false),
        "." => (0xBE, false),
        "/" => (0xBF, false),
        "`" => (0xC0, false),
        "[" => (0xDB, false),
        "\\" => (0xDC, false),
        "]" => (0xDD, false),
        "'" => (0xDE, false),
        "volumemute" | "mute" => (0xAD, true),
        "volumedown" => (0xAE, true),
        "volumeup" => (0xAF, true),
        "medianext" => (0xB0, true),
        "mediaprev" | "mediaprevious" => (0xB1, true),
        "mediastop" => (0xB2, true),
        "mediaplaypause" | "playpause" => (0xB3, true),
        _ => return single_key(&n),
    })
}

/// Letters, digits, numpad digits and F1-F24.
fn single_key(n: &str) -> Option<(u8, bool)> {
    let b = n.as_bytes();
    if b.len() == 1 && b[0].is_ascii_lowercase() {
        return Some((b[0].to_ascii_uppercase(), false));
    }
    if b.len() == 1 && b[0].is_ascii_digit() {
        return Some((b[0], false));
    }
    if let Some(d) = n
        .strip_prefix("numpad")
        .or_else(|| n.strip_prefix("num"))
        .and_then(|d| d.parse::<u8>().ok())
        .filter(|d| *d <= 9)
    {
        return Some((0x60 + d, false));
    }
    let f = n
        .strip_prefix('f')?
        .parse::<u8>()
        .ok()
        .filter(|d| (1..=24).contains(d))?;
    Some((111 + f, false))
}

/// Split "ctrl+shift+esc" into its modifiers and final key. A lone "+" is a key.
fn split_combo(key: &str) -> (Vec<String>, String) {
    if key.len() > 1 && key.contains('+') {
        let mut parts: Vec<String> = key
            .split('+')
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        let last = parts.pop().unwrap_or_default();
        (parts, last)
    } else {
        (Vec::new(), key.trim().to_ascii_lowercase())
    }
}

fn key_msg(down: bool, vk: u8, extended: bool) -> Vec<u8> {
    let state = match (extended, down) {
        (false, true) => 0,
        (false, false) => 1,
        (true, true) => 4,
        (true, false) => 3,
    };
    vec![0, 1, 0, 6, state, vk]
}

fn unicode_msg(down: bool, unit: u16) -> Vec<u8> {
    vec![
        0,
        85,
        0,
        7,
        if down { 0 } else { 1 },
        (unit >> 8) as u8,
        unit as u8,
    ]
}

fn mouse_msg(flags: u8, x: u16, y: u16) -> Vec<u8> {
    vec![
        0,
        2,
        0,
        10,
        0,
        flags,
        (x >> 8) as u8,
        x as u8,
        (y >> 8) as u8,
        y as u8,
    ]
}

const UNPAUSE: [u8; 5] = [0, 8, 0, 5, 0];
const PAUSE: [u8; 5] = [0, 8, 0, 5, 1];
const REFRESH: [u8; 4] = [0, 6, 0, 4];
const CTRL_ALT_DEL: [u8; 4] = [0, 10, 0, 4];

/// JPEG, the given quality, full size (1024 = 100%), 100ms frame timer.
fn compression(quality: u8) -> Vec<u8> {
    vec![0, 5, 0, 10, 1, quality, 0x04, 0x00, 0, 100]
}

impl Desktop {
    /// Connect to the relay, wait for the agent to join (up to `wait`, which
    /// includes any consent prompt on the device), the screen size and the
    /// monitor list.
    pub async fn connect(url: &str, insecure: bool, wait: Duration) -> Result<Self> {
        let (mut ws, _) = timeout(Duration::from_secs(15), crate::ws::connect(url, insecure))
            .await
            .context("remote desktop connect timed out")?
            .context("remote desktop websocket handshake failed")?;

        let deadline = Instant::now() + wait;
        let mut console = None;
        // When an IP-KVM device was reported unreachable (or similar), and not recovered since.
        let mut failing: Option<Instant> = None;
        loop {
            let end = failing.map_or(deadline, |at| deadline.min(at + IPKVM_FAIL_GRACE));
            let left = end.saturating_duration_since(Instant::now());
            match timeout(left, ws.next()).await {
                Err(_) if end < deadline => bail!(
                    "the server can't reach this IP-KVM device{}",
                    said(&console)
                ),
                Err(_) => bail!(
                    "the device did not join within {}s (offline, no remote-control rights, or its consent prompt was not accepted){}",
                    wait.as_secs(),
                    said(&console)
                ),
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => {
                    bail!(
                        "connection closed before the device joined{}",
                        said(&console)
                    )
                }
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                // "c" (or "cr", recorded) means the agent has joined the tunnel.
                Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "c" || t.as_str() == "cr" => {
                    break;
                }
                // An IP-KVM server says why it is waiting (device not connected).
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Some(m) = console_text(&t) {
                        console = m;
                    }
                    match ipkvm_failing(&t) {
                        Some(true) => {
                            failing.get_or_insert_with(Instant::now);
                        }
                        Some(false) => failing = None,
                        None => {}
                    }
                }
                Ok(Some(Ok(_))) => {}
            }
        }
        ws.send(Message::Text(VIDEO_OPTIONS.into())).await?;
        ws.send(Message::Text("2".into())).await?; // 2 = remote desktop

        let mut d = Desktop {
            ws,
            reader: Reader::default(),
            h264: false,
            fresh: None,
            console,
            width: 0,
            height: 0,
            multi: false,
            displays: Vec::new(),
            selected: 0,
        };
        // Video that arrives before the screen size is decoded below.
        let mut early = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while d.width == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match d.next_frame(left).await {
                Err(e) => return Err(d.explain(e)),
                Ok(None) => bail!(
                    "the device sent no screen size (desktop unavailable, or nobody is logged in){}",
                    said(&d.console)
                ),
                Ok(Some(f)) => {
                    if let Some(text) = refusal(&f) {
                        bail!("the device refused remote desktop: {text}");
                    }
                    d.note(&f);
                    if f.cmd == VIDEO {
                        early.push(f);
                    }
                }
            }
        }
        if !d.h264 {
            d.send(compression(70)).await?;
            d.send(UNPAUSE.to_vec()).await?;
            // The monitor list follows the screen size; older agents may not send it.
            // An IP-KVM sends video instead.
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match d.next_frame(left).await? {
                    None => break,
                    Some(f) => {
                        if f.cmd == VIDEO {
                            d.note(&f);
                            early.push(f);
                            break;
                        }
                        if d.note(&f).is_some() {
                            break;
                        }
                    }
                }
            }
        }
        if d.h264 {
            // The stream started with "2" (with the server's cached group of
            // pictures), so decode it now: unpausing later resyncs at most once per
            // 5 seconds. A failure here is reported by the next screenshot.
            d.multi = false;
            d.displays.clear();
            d.selected = 0;
            if let Ok(img) = d.video(Duration::from_secs(10), early).await {
                d.fresh = Some((img, Instant::now()));
            }
        } else {
            d.send(PAUSE.to_vec()).await?;
        }
        Ok(d)
    }

    /// An error for a connection lost before the screen arrived, with the
    /// device's console message (a consent prompt that was declined, say).
    fn explain(&self, e: anyhow::Error) -> anyhow::Error {
        match &self.console {
            Some(m) => anyhow!("remote desktop ended before the screen arrived: {m}"),
            None => e,
        }
    }

    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        // Anything sent (input, a resync) makes a picture decoded earlier stale.
        self.fresh = None;
        self.ws.send(Message::Binary(msg.into())).await?;
        Ok(())
    }

    /// Track screen size and monitor info. Returns the selection for cmd 11.
    fn note(&mut self, f: &Frame) -> Option<u16> {
        let u16_at = |i: usize| u16::from_be_bytes([f.data[i], f.data[i + 1]]);
        match f.cmd {
            7 if f.data.len() >= 8 => {
                self.width = u16_at(4);
                self.height = u16_at(6);
                None
            }
            82 if f.data.len() >= 4 => {
                self.displays = f.data[4..]
                    .as_chunks::<10>()
                    .0
                    .iter()
                    .map(|c| Display {
                        id: u16::from_be_bytes([c[0], c[1]]),
                        x: i16::from_be_bytes([c[2], c[3]]),
                        y: i16::from_be_bytes([c[4], c[5]]),
                        width: u16::from_be_bytes([c[6], c[7]]),
                        height: u16::from_be_bytes([c[8], c[9]]),
                    })
                    .collect();
                None
            }
            11 if f.data.len() >= 6 => {
                let count = u16_at(4) as usize;
                self.multi = count > 0;
                let i = 6 + 2 * count;
                let sel = if count > 0 && f.data.len() >= i + 2 {
                    u16_at(i)
                } else {
                    0
                };
                self.selected = if sel == 0xFFFF { 0 } else { sel };
                Some(self.selected)
            }
            VIDEO => {
                self.h264 = true;
                None
            }
            _ => None,
        }
    }

    /// The next complete command, or `None` if nothing arrives within `wait`.
    async fn next_frame(&mut self, wait: Duration) -> Result<Option<Frame>> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = match timeout(left, self.ws.next()).await {
                Err(_) => return Ok(None),
                Ok(None) => bail!("remote desktop connection closed"),
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                Ok(Some(Ok(m))) => m,
            };
            match msg {
                Message::Binary(b) => {
                    if let Some(f) = self.reader.feed(&b) {
                        return Ok(Some(f));
                    }
                }
                Message::Text(t) if t.contains(r#""type":"ping""#) => {
                    let _ = self
                        .ws
                        .send(Message::Text(
                            r#"{"ctrlChannel":"102938","type":"pong"}"#.into(),
                        ))
                        .await;
                }
                Message::Text(t) => {
                    if let Some(m) = console_text(&t) {
                        self.console = m;
                    }
                }
                Message::Close(_) => bail!("remote desktop connection closed"),
                _ => {}
            }
        }
    }

    /// Read whatever has queued up without waiting, noting size and monitor
    /// changes. Fails if the connection has died, so it doubles as a liveness check.
    pub async fn drain(&mut self) -> Result<()> {
        while let Some(f) = self.next_frame(Duration::ZERO).await? {
            self.note(&f);
        }
        Ok(())
    }

    /// Stop the screen stream while idle; screenshots restart it.
    pub async fn pause(&mut self) -> Result<()> {
        self.send(PAUSE.to_vec()).await
    }

    /// Select a monitor (0 = all) and wait for the agent to confirm.
    pub async fn select_display(&mut self, want: u16) -> Result<()> {
        if !self.multi {
            if want > 1 {
                bail!("this device has a single display (use display 0 or 1)");
            }
            return Ok(());
        }
        if want != 0 && !self.displays.is_empty() && !self.displays.iter().any(|d| d.id == want) {
            bail!(
                "display {want} doesn't exist; this device has displays 1-{} (0 = all)",
                self.displays.len()
            );
        }
        if self.selected == want {
            return Ok(());
        }
        // The agent applies a selection from its capture loop, so the stream must be running.
        self.send(UNPAUSE.to_vec()).await?;
        let id = if want == 0 { 0xFFFF } else { want };
        self.send(vec![0, 12, 0, 6, (id >> 8) as u8, id as u8])
            .await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next_frame(left).await? {
                None => bail!("the device did not switch to display {want}"),
                Some(f) => {
                    if self.note(&f) == Some(want) {
                        return self.send(PAUSE.to_vec()).await;
                    }
                }
            }
        }
    }

    /// Capture the whole screen (JPEG tiles, or H.264 video from an IP-KVM),
    /// then crop to `region` (x, y, width, height in screen pixels) and shrink to
    /// at most `max_width` pixels wide.
    pub async fn screenshot(
        &mut self,
        overall: Duration,
        region: Option<[u32; 4]>,
        max_width: Option<u32>,
    ) -> Result<Shot> {
        self.drain().await?;
        let fresh = self
            .fresh
            .take()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(2));
        let canvas = match fresh {
            Some((img, _)) => img,
            None => {
                let mut early = Vec::new();
                let tiles = if self.h264 {
                    None
                } else {
                    self.tiles(overall, &mut early).await?
                };
                match tiles {
                    Some(canvas) => canvas,
                    None => self.video(overall, early).await?,
                }
            }
        };

        let (cw, ch) = (canvas.width(), canvas.height());
        let region = match region {
            Some([x, y, w, h]) => {
                if w == 0 || h == 0 || x >= cw || y >= ch {
                    bail!("region {x},{y} {w}x{h} is outside the {cw}x{ch} screen");
                }
                (x, y, w.min(cw - x), h.min(ch - y))
            }
            None => (0, 0, cw, ch),
        };
        let mut img = if region == (0, 0, cw, ch) {
            canvas
        } else {
            image::imageops::crop_imm(&canvas, region.0, region.1, region.2, region.3).to_image()
        };
        if let Some(mw) = max_width.filter(|mw| *mw >= 16 && *mw < img.width()) {
            let nh = ((img.height() as u64 * mw as u64) / img.width() as u64).max(1) as u32;
            img = image::imageops::resize(&img, mw, nh, image::imageops::FilterType::Triangle);
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )?;
        Ok(Shot {
            jpeg,
            region,
            image_width: img.width(),
            image_height: img.height(),
        })
    }

    /// Ask for the whole screen and assemble it from the JPEG tiles that arrive.
    /// `None` if H.264 video arrives instead (its first command is put in `early`).
    async fn tiles(
        &mut self,
        overall: Duration,
        early: &mut Vec<Frame>,
    ) -> Result<Option<image::RgbImage>> {
        self.send(UNPAUSE.to_vec()).await?;
        self.send(REFRESH.to_vec()).await?; // resend the full screen
        let mut canvas = image::RgbImage::new(self.width as u32, self.height as u32);
        let mut seen = vec![false; canvas.width() as usize * canvas.height() as usize];
        let mut covered = 0usize;
        let deadline = Instant::now() + overall;
        let (mut last_nudge, mut flip) = (Instant::now(), false);
        // The agent only reliably sends the whole screen when capture (re)starts, so
        // collect tiles until the screen is covered, nudging it to resend if it stalls.
        while covered * 1000 < seen.len() * 995 && Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Some(f) = self.next_frame(left.min(Duration::from_secs(1))).await? {
                match f.cmd {
                    3 if f.data.len() > 8 => {
                        let (x, y) = (
                            u16::from_be_bytes([f.data[4], f.data[5]]) as u32,
                            u16::from_be_bytes([f.data[6], f.data[7]]) as u32,
                        );
                        let Ok(tile) = image::load_from_memory_with_format(
                            &f.data[8..],
                            image::ImageFormat::Jpeg,
                        ) else {
                            continue;
                        };
                        for (tx, ty, px) in tile.to_rgb8().enumerate_pixels() {
                            let (px_x, px_y) = (x + tx, y + ty);
                            if px_x < canvas.width() && px_y < canvas.height() {
                                canvas.put_pixel(px_x, px_y, *px);
                                let i = px_y as usize * canvas.width() as usize + px_x as usize;
                                if !seen[i] {
                                    seen[i] = true;
                                    covered += 1;
                                }
                            }
                        }
                    }
                    VIDEO => {
                        self.note(&f);
                        early.push(f);
                        return Ok(None);
                    }
                    _ => {
                        // A size change (resolution, or another monitor selected) restarts the capture.
                        let before = (self.width, self.height);
                        self.note(&f);
                        if (self.width, self.height) != before {
                            canvas = image::RgbImage::new(self.width as u32, self.height as u32);
                            seen = vec![false; canvas.width() as usize * canvas.height() as usize];
                            covered = 0;
                            self.send(REFRESH.to_vec()).await?;
                        }
                    }
                }
            }
            if covered * 1000 < seen.len() * 995 && last_nudge.elapsed() > Duration::from_secs(3) {
                // Re-sending the compression settings restarts the capture, which sends the full screen.
                flip = !flip;
                self.send(compression(if flip { 75 } else { 70 })).await?;
                self.send(UNPAUSE.to_vec()).await?;
                self.send(REFRESH.to_vec()).await?;
                last_nudge = Instant::now();
            }
        }
        if covered * 10 < seen.len() * 9 {
            bail!(
                "only {}% of the screen arrived (the screen may be asleep, locked or unavailable)",
                covered * 100 / seen.len().max(1)
            );
        }

        // Stop the stream as soon as the picture is complete: while it runs, the agent
        // applies input only between frames, so typed text falls seconds behind.
        self.send(PAUSE.to_vec()).await?;
        Ok(Some(canvas))
    }

    /// Decode the H.264 stream from its next keyframe until the picture is
    /// current, then pause it. `early` holds commands that already arrived.
    async fn video(&mut self, overall: Duration, early: Vec<Frame>) -> Result<image::RgbImage> {
        let r = self.video_until_current(overall, early).await;
        self.send(PAUSE.to_vec()).await?;
        let mut img = r?;
        let (w, h) = (self.width as u32, self.height as u32);
        if w == 0 || h == 0 {
            (self.width, self.height) = (img.width() as u16, img.height() as u16);
        } else if (img.width(), img.height()) != (w, h) {
            // Coordinates are in screen pixels (cmd 7); the viewer scales video to them too.
            img = image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle);
        }
        Ok(img)
    }

    async fn video_until_current(
        &mut self,
        overall: Duration,
        early: Vec<Frame>,
    ) -> Result<image::RgbImage> {
        // Unpausing makes the server replay its cached group of pictures (keyframe
        // and deltas since); it is a no-op if the stream is already running.
        self.send(UNPAUSE.to_vec()).await?;
        let start = Instant::now();
        let deadline = start + overall;
        let mut v = Video::default();
        for f in &early {
            v.feed(&f.data, start);
        }
        // Stop at live video, or once the stream goes quiet (an unchanging screen
        // may send nothing).
        let idle = Duration::from_millis(400);
        let (mut last, mut key_wait, mut resynced) = (start, start, false);
        while !v.caught_up() && !(v.picture.is_some() && last.elapsed() >= idle) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let wait = match v.picture {
                Some(_) => idle.saturating_sub(last.elapsed()),
                None => Duration::from_secs(1),
            };
            match self.next_frame(wait.min(left)).await? {
                Some(f) if f.cmd == VIDEO => {
                    last = Instant::now();
                    v.feed(&f.data, last);
                }
                Some(f) => {
                    let before = (self.width, self.height);
                    self.note(&f);
                    if (self.width, self.height) != before {
                        // New resolution: the stream restarts with a keyframe.
                        v = Video::default();
                        key_wait = Instant::now();
                    }
                }
                None => {}
            }
            if v.picture.is_none() && !resynced && key_wait.elapsed() >= Duration::from_secs(6) {
                // No keyframe: ask again (cmd 6). The server resyncs a viewer at most
                // once per 5 seconds, so this is after the one unpausing asked for.
                self.send(REFRESH.to_vec()).await?;
                resynced = true;
            }
        }
        v.picture.ok_or_else(|| {
            anyhow!(
                "no H.264 picture arrived within {}s (the device may have no video signal){}{}",
                overall.as_secs(),
                v.error
                    .map(|e| format!("; decoder error: {e}"))
                    .unwrap_or_default(),
                said(&self.console)
            )
        })
    }

    fn check(&self, x: u16, y: u16) -> Result<()> {
        if x >= self.width || y >= self.height {
            bail!(
                "({x}, {y}) is outside the {}x{} screen",
                self.width,
                self.height
            );
        }
        Ok(())
    }

    /// Move the pointer there and let it settle: some UI (the taskbar, menus)
    /// ignores a press that arrives the instant the pointer does.
    async fn settle_at(&mut self, x: u16, y: u16) -> Result<()> {
        self.send(mouse_msg(0, x, y)).await?;
        sleep(Duration::from_millis(200)).await;
        self.send(mouse_msg(0, x, y)).await?;
        sleep(Duration::from_millis(60)).await;
        Ok(())
    }

    /// Move the pointer without clicking (hover).
    pub async fn move_to(&mut self, x: u16, y: u16) -> Result<()> {
        self.check(x, y)?;
        self.settle_at(x, y).await
    }

    /// Click (or double-click), holding the button down for `hold` (at least 100ms).
    pub async fn click(
        &mut self,
        x: u16,
        y: u16,
        button: Button,
        double: bool,
        hold: Duration,
    ) -> Result<()> {
        self.check(x, y)?;
        let (press, release) = button.flags();
        self.settle_at(x, y).await?;
        for _ in 0..if double { 2 } else { 1 } {
            self.send(mouse_msg(press, x, y)).await?;
            sleep(hold.max(Duration::from_millis(100))).await;
            self.send(mouse_msg(release, x, y)).await?;
            sleep(Duration::from_millis(120)).await;
        }
        Ok(())
    }

    /// Press at `from`, move to `to` over `duration`, release.
    pub async fn drag(
        &mut self,
        from: (u16, u16),
        to: (u16, u16),
        button: Button,
        duration: Duration,
    ) -> Result<()> {
        self.check(from.0, from.1)?;
        self.check(to.0, to.1)?;
        let (press, release) = button.flags();
        self.settle_at(from.0, from.1).await?;
        self.send(mouse_msg(press, from.0, from.1)).await?;
        sleep(Duration::from_millis(150)).await;
        let steps = (duration.as_millis() / 20).clamp(5, 200) as u32;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let x = (from.0 as f64 + (to.0 as f64 - from.0 as f64) * t).round() as u16;
            let y = (from.1 as f64 + (to.1 as f64 - from.1 as f64) * t).round() as u16;
            self.send(mouse_msg(0, x, y)).await?;
            sleep(duration / steps).await;
        }
        sleep(Duration::from_millis(150)).await;
        self.send(mouse_msg(release, to.0, to.1)).await?;
        sleep(Duration::from_millis(120)).await;
        Ok(())
    }

    /// Turn the mouse wheel at a position: positive `notches` scroll up (away
    /// from the user), negative down.
    pub async fn scroll(&mut self, x: u16, y: u16, notches: i32) -> Result<()> {
        self.check(x, y)?;
        self.settle_at(x, y).await?;
        let mut left = notches;
        // One wheel message per notch keeps each delta well inside an i16.
        while left != 0 {
            let step: i16 = if left > 0 { 120 } else { -120 };
            let [dh, dl] = step.to_be_bytes();
            self.send(vec![
                0,
                2,
                0,
                12,
                0,
                0,
                (x >> 8) as u8,
                x as u8,
                (y >> 8) as u8,
                y as u8,
                dh,
                dl,
            ])
            .await?;
            sleep(Duration::from_millis(40)).await;
            left -= left.signum();
        }
        Ok(())
    }

    /// Press a key or combination such as "enter", "ctrl+c" or "ctrl+shift+esc",
    /// holding it for `hold` (at least 30ms). "ctrl+alt+del" sends the real
    /// secure attention sequence, which ordinary key presses cannot.
    pub async fn key(&mut self, combo: &str, hold: Duration) -> Result<()> {
        let (mods, key) = split_combo(combo);
        let is_ctrl_alt =
            mods.iter().any(|m| m == "ctrl" || m == "control") && mods.iter().any(|m| m == "alt");
        if matches!(key.as_str(), "ctrlaltdel" | "ctrl_alt_del" | "cad")
            || (is_ctrl_alt && matches!(key.as_str(), "del" | "delete"))
        {
            return self.send(CTRL_ALT_DEL.to_vec()).await;
        }
        let (vk, ext) = key_code(&key).ok_or_else(|| anyhow!("unknown key '{key}'"))?;
        let mut held = Vec::new();
        for m in &mods {
            held.push(
                key_code(m)
                    .filter(|(c, _)| [16, 17, 18, 0x5B].contains(c))
                    .ok_or_else(|| {
                        anyhow!("unknown modifier '{m}' (use ctrl, alt, shift or win)")
                    })?,
            );
        }
        for (c, e) in &held {
            self.send(key_msg(true, *c, *e)).await?;
            sleep(Duration::from_millis(20)).await;
        }
        self.send(key_msg(true, vk, ext)).await?;
        sleep(hold.max(Duration::from_millis(30))).await;
        self.send(key_msg(false, vk, ext)).await?;
        for (c, e) in held.iter().rev() {
            sleep(Duration::from_millis(20)).await;
            self.send(key_msg(false, *c, *e)).await?;
        }
        Ok(())
    }

    /// Type text one character at a time, pausing `delay` after each (default
    /// 10ms). Newline presses Enter and tab presses Tab; everything else is sent as
    /// a Unicode character, so the keyboard layout doesn't matter.
    ///
    /// The pacing matters. Sent flat out, one websocket message per key event
    /// falls seconds behind on the device, and apps that work between keystrokes
    /// (Windows 11 Notepad's spellcheck, at every space and new line) mangle what
    /// arrives meanwhile. 10ms per character was the fastest that came through
    /// intact in testing. A zero delay sends characters several to a message, as
    /// fast as possible, for apps that keep up.
    pub async fn type_text(&mut self, text: &str, delay: Option<Duration>) -> Result<()> {
        let delay = delay.unwrap_or(Duration::from_millis(10));
        let mut batch = Vec::new();
        let mut in_batch = 0;
        for ch in text.chars() {
            let mut msg = Vec::new();
            match ch {
                '\r' => continue,
                '\n' | '\t' => {
                    // Enter and Tab are real key presses, delivered by a different path
                    // from typed characters, so send whatever is queued first.
                    if !batch.is_empty() {
                        self.send(std::mem::take(&mut batch)).await?;
                        in_batch = 0;
                    }
                    let vk = if ch == '\n' { 13 } else { 9 };
                    let mut key = key_msg(true, vk, false);
                    key.extend(key_msg(false, vk, false));
                    self.send(key).await?;
                    sleep(delay.max(Duration::from_millis(100))).await;
                    continue;
                }
                c => {
                    let mut units = [0u16; 2];
                    for u in c.encode_utf16(&mut units) {
                        msg.extend(unicode_msg(true, *u));
                        msg.extend(unicode_msg(false, *u));
                    }
                }
            }
            if !delay.is_zero() {
                self.send(msg).await?;
                sleep(delay).await;
                continue;
            }
            batch.extend(msg);
            in_batch += 1;
            if in_batch == 32 {
                self.send(std::mem::take(&mut batch)).await?;
                in_batch = 0;
                sleep(Duration::from_millis(15)).await;
            }
        }
        if !batch.is_empty() {
            self.send(batch).await?;
        }
        Ok(())
    }

    /// Close the tunnel.
    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_split_into_modifiers_and_key() {
        assert_eq!(
            split_combo("Ctrl+Shift+Esc"),
            (
                vec!["ctrl".to_string(), "shift".to_string()],
                "esc".to_string()
            )
        );
        assert_eq!(split_combo("+"), (vec![], "+".to_string()));
        assert_eq!(split_combo("Enter"), (vec![], "enter".to_string()));
    }

    #[test]
    fn key_codes() {
        assert_eq!(key_code("a"), Some((b'A', false)));
        assert_eq!(key_code("7"), Some((b'7', false)));
        assert_eq!(key_code("F24"), Some((135, false)));
        assert_eq!(key_code("f25"), None);
        assert_eq!(key_code("numpad7"), Some((0x67, false)));
        assert_eq!(key_code("page_down"), Some((34, true)));
        assert_eq!(key_code(";"), Some((0xBA, false)));
        assert_eq!(key_code("bogus"), None);
    }

    /// A command as the server sends it: `[cmd][size][payload]`, jumbo-wrapped if asked.
    fn command(cmd: u16, payload: &[u8], jumbo: bool) -> Vec<u8> {
        let size = 4 + payload.len();
        let mut b = Vec::new();
        if jumbo {
            b.extend([0, 27, 0, 8]);
            b.extend((size as u32).to_be_bytes());
        }
        b.extend(cmd.to_be_bytes());
        b.extend(if jumbo { 0 } else { size as u16 }.to_be_bytes());
        b.extend(payload);
        b
    }

    fn video_command(au: &[u8], flags: u8, ts: u32, jumbo: bool) -> Vec<u8> {
        let mut p = vec![1, flags, 0, 0];
        p.extend(ts.to_be_bytes());
        p.extend(au);
        command(VIDEO, &p, jumbo)
    }

    #[test]
    fn device_messages_are_refusals() {
        let mut r = Reader::default();
        let f = r
            .feed(&command(
                17,
                b"This device requires a browser with H.264",
                false,
            ))
            .unwrap();
        assert_eq!(
            refusal(&f).as_deref(),
            Some("This device requires a browser with H.264")
        );
        let f = r
            .feed(&command(65, b"Unable to capture\0\0", false))
            .unwrap();
        assert_eq!(refusal(&f).as_deref(), Some("Unable to capture"));
        let f = r.feed(&command(65, b".debug output", false)).unwrap();
        assert_eq!(refusal(&f), None);
        let f = r.feed(&command(7, &[0, 0, 4, 0, 3, 0], false)).unwrap();
        assert_eq!(refusal(&f), None);

        assert_eq!(
            console_text(r#"{"ctrlChannel":"102938","type":"console","msg":"Denied","msgid":2}"#),
            Some(Some("Denied".to_string()))
        );
        assert_eq!(
            console_text(r#"{"ctrlChannel":"102938","type":"console","msg":null}"#),
            Some(None)
        );
        assert_eq!(console_text(r#"{"type":"metadata"}"#), None);
        assert_eq!(console_text("c"), None);
    }

    #[test]
    fn h264_video_decodes() {
        use openh264::encoder::{Encoder, FrameType};
        use openh264::formats::{RgbSliceU8, YUVBuffer};

        // Left half red, right half blue.
        let (w, h) = (128usize, 96usize);
        let mut rgb = vec![0u8; w * h * 3];
        for (i, px) in rgb.chunks_mut(3).enumerate() {
            px.copy_from_slice(if i % w < w / 2 {
                &[220, 20, 20]
            } else {
                &[20, 20, 220]
            });
        }
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (w, h)));
        let mut enc = Encoder::new().unwrap();
        let mut units = Vec::new();
        for _ in 0..6 {
            let bs = enc.encode(&yuv).unwrap();
            let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
            units.push((bs.to_vec(), key));
        }
        assert!(units[0].1, "the first frame is a keyframe");

        // A delta before the keyframe is skipped; the keyframe goes in a jumbo
        // wrapper split over two websocket messages, as large ones are.
        let mut r = Reader::default();
        let mut v = Video::default();
        let t0 = Instant::now();
        let f = r.feed(&video_command(&units[1].0, 0, 0, false)).unwrap();
        assert!(!v.feed(&f.data, t0));
        let key = video_command(&units[0].0, VIDEO_KEY | VIDEO_RESET, 0, true);
        let (a, b) = key.split_at(key.len() / 2);
        assert!(r.feed(a).is_none());
        let f = r.feed(b).unwrap();
        assert_eq!(f.cmd, VIDEO);
        assert!(v.feed(&f.data, t0));
        for (i, (au, key)) in units.iter().enumerate().skip(1) {
            let flags = if *key { VIDEO_KEY } else { 0 };
            let f = r
                .feed(&video_command(au, flags, i as u32 * 40, false))
                .unwrap();
            // Frames 1-3 arrive at once (a replayed group of pictures), 4 and 5 at
            // the pace they were captured (live video).
            let at = if i <= 3 { 0 } else { (i as u64 - 3) * 40 };
            v.feed(&f.data, t0 + Duration::from_millis(at));
            assert_eq!(v.caught_up(), i == 5, "frame {i}");
        }

        let img = v.picture.unwrap();
        assert_eq!((img.width(), img.height()), (w as u32, h as u32));
        let near = |p: &image::Rgb<u8>, want: [u8; 3]| {
            p.0.iter()
                .zip(want)
                .all(|(a, b)| (*a as i32 - b as i32).abs() < 40)
        };
        assert!(near(img.get_pixel(10, 48), [220, 20, 20]));
        assert!(near(img.get_pixel(118, 48), [20, 20, 220]));
    }

    #[test]
    fn unreachable_ipkvm_is_noticed() {
        let wait = |code: &str| {
            format!(
                r#"{{"ctrlChannel":"102938","type":"console","msg":"Waiting for the IP-KVM device: x","msgid":18,"msgargs":["x"],"code":"{code}"}}"#
            )
        };
        assert_eq!(ipkvm_failing(&wait("unreachable")), Some(true));
        assert_eq!(ipkvm_failing(&wait("loginfailed")), Some(true));
        assert_eq!(ipkvm_failing(&wait("connecting")), Some(false));
        assert_eq!(
            ipkvm_failing(r#"{"ctrlChannel":"102938","type":"console","msg":"Denied","msgid":2}"#),
            Some(false)
        );
        // Clearing the last message before the next one changes nothing.
        assert_eq!(
            ipkvm_failing(r#"{"ctrlChannel":"102938","type":"console","msg":null}"#),
            None
        );
        assert_eq!(ipkvm_failing("c"), None);
    }

    #[test]
    fn key_messages_mark_extended_keys() {
        assert_eq!(key_msg(true, 13, false), vec![0, 1, 0, 6, 0, 13]);
        assert_eq!(key_msg(false, 46, true), vec![0, 1, 0, 6, 3, 46]);
        assert_eq!(
            mouse_msg(0x02, 300, 2),
            vec![0, 2, 0, 10, 0, 2, 1, 44, 0, 2]
        );
    }
}
