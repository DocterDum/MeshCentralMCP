//! Remote desktop (KVM) over MeshCentral's relay tunnel: screenshot, mouse, keyboard.
//!
//! The protocol is the one the web UI's Desktop tab speaks (agent-desktop /
//! agent-redir-ws in the MeshCentral source). Binary commands are
//! `[cmd u16][size u16][payload]` (big-endian, `size` includes the 4 header
//! bytes); the agent pads packets to 8 bytes and wraps very large commands in a
//! jumbo header (cmd 27). Screen content arrives as JPEG tiles (cmd 3, each with
//! an x,y position); cmd 7 gives the screen size.
//!
//! Each call opens its own tunnel and closes it afterwards.

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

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

pub struct Desktop {
    ws: Ws,
    partial: Option<Partial>,
    pub width: u16,
    pub height: u16,
}

pub struct Shot {
    pub jpeg: Vec<u8>,
    pub width: u16,
    pub height: u16,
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
    let n = name.to_ascii_lowercase();
    Some(match n.as_str() {
        "enter" | "return" => (13, false),
        "tab" => (9, false),
        "escape" | "esc" => (27, false),
        "backspace" => (8, false),
        "space" => (32, false),
        "capslock" => (20, false),
        "delete" | "del" => (46, true),
        "insert" => (45, true),
        "home" => (36, true),
        "end" => (35, true),
        "pageup" => (33, true),
        "pagedown" => (34, true),
        "up" => (38, true),
        "down" => (40, true),
        "left" => (37, true),
        "right" => (39, true),
        "ctrl" | "control" => (17, false),
        "alt" => (18, false),
        "shift" => (16, false),
        "win" | "windows" | "super" | "meta" => (0x5B, true),
        _ => {
            let b = n.as_bytes();
            if b.len() == 1 && b[0].is_ascii_lowercase() {
                (b[0].to_ascii_uppercase(), false)
            } else if b.len() == 1 && b[0].is_ascii_digit() {
                (b[0], false)
            } else if let Some(f) = n.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()).filter(|d| (1..=12).contains(d)) {
                (111 + f, false)
            } else {
                return None;
            }
        }
    })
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
    vec![0, 85, 0, 7, if down { 0 } else { 1 }, (unit >> 8) as u8, unit as u8]
}

fn mouse_msg(flags: u8, x: u16, y: u16) -> Vec<u8> {
    vec![0, 2, 0, 10, 0, flags, (x >> 8) as u8, x as u8, (y >> 8) as u8, y as u8]
}

impl Desktop {
    /// Connect to the relay, wait for the agent to join (up to `wait`, which
    /// includes any consent prompt on the device) and for the screen size.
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
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => bail!("connection closed before the device joined"),
                Ok(Some(Err(e))) => return Err(anyhow!(e)),
                // "c" (or "cr", recorded) means the agent has joined the tunnel.
                Ok(Some(Ok(Message::Text(t)))) if t.as_str() == "c" || t.as_str() == "cr" => break,
                Ok(Some(Ok(_))) => {}
            }
        }
        ws.send(Message::Text("2".into())).await?; // 2 = remote desktop

        let mut d = Desktop { ws, partial: None, width: 0, height: 0 };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match d.next_frame(left).await? {
                None => bail!("the device sent no screen size (desktop unavailable, or nobody is logged in)"),
                Some(f) if f.cmd == 7 && f.data.len() >= 8 => {
                    d.width = u16::from_be_bytes([f.data[4], f.data[5]]);
                    d.height = u16::from_be_bytes([f.data[6], f.data[7]]);
                    break;
                }
                Some(_) => {}
            }
        }
        d.send(vec![0, 5, 0, 10, 1, 70, 0x04, 0x00, 0, 100]).await?; // JPEG, quality 70, full size, 100ms frame timer
        d.send(vec![0, 8, 0, 5, 0]).await?; // unpause
        Ok(d)
    }

    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.ws.send(Message::Binary(msg.into())).await?;
        Ok(())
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
                    let _ = self.ws.send(Message::Text(r#"{"ctrlChannel":"102938","type":"pong"}"#.into())).await;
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
                return Some(Frame { cmd: p.cmd, data: p.buf });
            }
            return None;
        }
        if b.len() < 4 {
            return None;
        }
        let (mut cmd, mut size, mut view) = (u16::from_be_bytes([b[0], b[1]]), u16::from_be_bytes([b[2], b[3]]) as usize, b);
        if cmd == 27 && size == 8 && b.len() >= 10 {
            // Jumbo wrapper: the real command follows, with a 24-bit size.
            cmd = u16::from_be_bytes([b[8], b[9]]);
            size = ((b[5] as usize) << 16) | ((b[6] as usize) << 8) | b[7] as usize;
            view = &b[8..];
        }
        if size > view.len() {
            self.partial = Some(Partial { cmd, size, buf: view.to_vec() });
            return None;
        }
        Some(Frame { cmd, data: view[..size].to_vec() })
    }

    /// Ask for the whole screen and assemble it from the tiles that arrive.
    pub async fn screenshot(&mut self, overall: Duration) -> Result<Shot> {
        self.send(vec![0, 6, 0, 4]).await?; // refresh: resend the full screen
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
                        let (x, y) = (u16::from_be_bytes([f.data[4], f.data[5]]) as u32, u16::from_be_bytes([f.data[6], f.data[7]]) as u32);
                        let Ok(tile) = image::load_from_memory_with_format(&f.data[8..], image::ImageFormat::Jpeg) else {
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
                    7 if f.data.len() >= 8 => {
                        // The agent repeats the screen size now and then; only a real change restarts the capture.
                        let (w, h) = (u16::from_be_bytes([f.data[4], f.data[5]]), u16::from_be_bytes([f.data[6], f.data[7]]));
                        if (w, h) != (self.width, self.height) {
                            self.width = w;
                            self.height = h;
                            canvas = image::RgbImage::new(w as u32, h as u32);
                            seen = vec![false; w as usize * h as usize];
                            covered = 0;
                            self.send(vec![0, 6, 0, 4]).await?;
                        }
                    }
                    _ => {}
                }
            }
            if covered * 1000 < seen.len() * 995 && last_nudge.elapsed() > Duration::from_secs(3) {
                // Re-sending the compression settings restarts the capture, which sends the full screen.
                flip = !flip;
                self.send(vec![0, 5, 0, 10, 1, if flip { 75 } else { 70 }, 0x04, 0x00, 0, 100]).await?;
                self.send(vec![0, 8, 0, 5, 0]).await?;
                self.send(vec![0, 6, 0, 4]).await?;
                last_nudge = Instant::now();
            }
        }
        if covered * 10 < seen.len() * 9 {
            bail!(
                "only {}% of the screen arrived (the screen may be asleep, locked or unavailable)",
                covered * 100 / seen.len().max(1)
            );
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode(canvas.as_raw(), canvas.width(), canvas.height(), image::ExtendedColorType::Rgb8)?;
        Ok(Shot { jpeg, width: self.width, height: self.height })
    }

    /// Click (or double-click) at a screen position, in the screenshot's pixels.
    pub async fn click(&mut self, x: u16, y: u16, button: Button, double: bool) -> Result<()> {
        if x >= self.width || y >= self.height {
            bail!("({x}, {y}) is outside the {}x{} screen", self.width, self.height);
        }
        let (press, release) = button.flags();
        // Move there and let the pointer settle first: some UI (the taskbar, menus) ignores a
        // press that arrives the instant the pointer does, or one released too quickly.
        self.send(mouse_msg(0, x, y)).await?;
        sleep(Duration::from_millis(200)).await;
        self.send(mouse_msg(0, x, y)).await?;
        sleep(Duration::from_millis(60)).await;
        for _ in 0..if double { 2 } else { 1 } {
            self.send(mouse_msg(press, x, y)).await?;
            sleep(Duration::from_millis(100)).await;
            self.send(mouse_msg(release, x, y)).await?;
            sleep(Duration::from_millis(120)).await;
        }
        Ok(())
    }

    /// Press a key, holding any modifiers (ctrl, alt, shift, win) around it.
    pub async fn key(&mut self, key: &str, modifiers: &[String]) -> Result<()> {
        let (vk, ext) = key_code(key).ok_or_else(|| anyhow!("unknown key '{key}'"))?;
        let mut mods = Vec::new();
        for m in modifiers {
            mods.push(key_code(m).filter(|(c, _)| [16, 17, 18, 0x5B].contains(c)).ok_or_else(|| anyhow!("unknown modifier '{m}' (use ctrl, alt, shift or win)"))?);
        }
        for (c, e) in &mods {
            self.send(key_msg(true, *c, *e)).await?;
            sleep(Duration::from_millis(20)).await;
        }
        self.send(key_msg(true, vk, ext)).await?;
        sleep(Duration::from_millis(30)).await;
        self.send(key_msg(false, vk, ext)).await?;
        for (c, e) in mods.iter().rev() {
            sleep(Duration::from_millis(20)).await;
            self.send(key_msg(false, *c, *e)).await?;
        }
        Ok(())
    }

    /// Type text one character at a time, with an optional pause after each.
    /// Newline presses Enter and tab presses Tab; everything else is sent as a
    /// Unicode character, so the keyboard layout doesn't matter.
    pub async fn type_text(&mut self, text: &str, delay: Option<Duration>) -> Result<()> {
        for ch in text.chars() {
            match ch {
                '\r' => continue,
                '\n' | '\t' => {
                    let vk = if ch == '\n' { 13 } else { 9 };
                    self.send(key_msg(true, vk, false)).await?;
                    self.send(key_msg(false, vk, false)).await?;
                }
                c => {
                    let mut units = [0u16; 2];
                    for u in c.encode_utf16(&mut units) {
                        self.send(unicode_msg(true, *u)).await?;
                        self.send(unicode_msg(false, *u)).await?;
                    }
                }
            }
            match delay {
                Some(d) if !d.is_zero() => sleep(d).await,
                _ => tokio::task::yield_now().await,
            }
        }
        Ok(())
    }

    /// Let the agent finish processing queued input, then close the tunnel.
    pub async fn finish(mut self) {
        sleep(Duration::from_millis(300)).await;
        let _ = self.ws.close(None).await;
    }
}
