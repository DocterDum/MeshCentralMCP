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
//! A `Desktop` is kept open between tool calls (see server.rs). Its screen
//! stream runs only while a screenshot is being taken: while it runs, the agent
//! applies input only between frames (measured at about 3 characters a second).

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
    partial: Option<Partial>,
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
    pub async fn connect(url: &str, wait: Duration) -> Result<Self> {
        let (mut ws, _) = timeout(Duration::from_secs(15), connect_async(url))
            .await
            .context("remote desktop connect timed out")?
            .context("remote desktop websocket handshake failed")?;

        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match timeout(left, ws.next()).await {
                Err(_) => bail!(
                    "the device did not join within {}s (offline, no remote-control rights, or its consent prompt was not accepted)",
                    wait.as_secs()
                ),
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => {
                    bail!("connection closed before the device joined")
                }
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                // "c" (or "cr", recorded) means the agent has joined the tunnel.
                Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "c" || t.as_str() == "cr" => {
                    break;
                }
                Ok(Some(Ok(_))) => {}
            }
        }
        ws.send(Message::Text("2".into())).await?; // 2 = remote desktop

        let mut d = Desktop {
            ws,
            partial: None,
            width: 0,
            height: 0,
            multi: false,
            displays: Vec::new(),
            selected: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while d.width == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match d.next_frame(left).await? {
                None => bail!(
                    "the device sent no screen size (desktop unavailable, or nobody is logged in)"
                ),
                Some(f) => {
                    d.note(&f);
                }
            }
        }
        d.send(compression(70)).await?;
        d.send(UNPAUSE.to_vec()).await?;
        // The monitor list follows the screen size; older agents may not send it.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match d.next_frame(left).await? {
                None => break,
                Some(f) => {
                    if d.note(&f).is_some() {
                        break;
                    }
                }
            }
        }
        d.send(PAUSE.to_vec()).await?;
        Ok(d)
    }

    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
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
                    if let Some(f) = self.feed(&b) {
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
                Message::Close(_) => bail!("remote desktop connection closed"),
                _ => {}
            }
        }
    }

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

    /// Ask for the whole screen and assemble it from the tiles that arrive, then
    /// crop to `region` (x, y, width, height in screen pixels) and shrink to at
    /// most `max_width` pixels wide.
    pub async fn screenshot(
        &mut self,
        overall: Duration,
        region: Option<[u32; 4]>,
        max_width: Option<u32>,
    ) -> Result<Shot> {
        self.drain().await?;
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
