//! Interactive terminal sessions over MeshCentral's relay tunnel
//! (wss://host/meshrelay.ashx), the same route as the web UI's terminal.
//!
//! Unlike `runcommands`, this is a real shell: input goes in as keystrokes. The
//! agent sends the console's raw drawing instructions (cursor moves, overwrites,
//! colours); like the web UI's xterm.js, a terminal emulator here turns them into
//! a screen, and reads return the plain text of what was shown. It does not use
//! the agent's single `runcommands` slot, so a stuck job there can't block it,
//! and a runaway process can be stopped with Ctrl-C.

use anyhow::{Context, Result, bail};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use vt100::capture::{BasicFormattedCaptureState, RowContents, basic_formatted_to_plain};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Lines of scrolled-off output kept per session (older lines are dropped).
const MAX_HISTORY: usize = 20_000;

/// Collects each row as it scrolls off the top of the screen, exactly once.
#[derive(Default)]
struct History {
    lines: VecDeque<String>,
    /// Lines dropped from the front, so absolute line numbers stay stable.
    dropped: usize,
}

impl vt100::Callbacks for History {
    fn on_scroll(&mut self, row: RowContents<'_>, alternate_screen: bool) {
        if alternate_screen {
            return; // full-screen programs are read from the screen, not the history
        }
        let mut formatted = String::new();
        let _ =
            row.write_formatted_basic(&mut formatted, &mut BasicFormattedCaptureState::default());
        let plain: String = basic_formatted_to_plain(&formatted).collect();
        self.lines.push_back(plain.trim_end().to_string());
        if self.lines.len() > MAX_HISTORY {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }
}

struct Emu {
    parser: vt100::Parser<History>,
    /// Output has arrived since the last read.
    dirty: bool,
    last_data: Option<Instant>,
    /// What the last read left off at: absolute index of the first screen line
    /// then, and that screen's lines.
    prev_abs: usize,
    prev_screen: Vec<String>,
}

impl Emu {
    /// Text that is new since the last read: lines that scrolled off, plus the
    /// screen from its first changed line (a prompt being typed on is "changed").
    fn take_new(&mut self) -> String {
        self.dirty = false;
        let cols = self.parser.screen().size().1.get();
        let mut screen: Vec<String> = self
            .parser
            .screen()
            .rows(0, cols)
            .map(|r| r.trim_end().to_string())
            .collect();
        while screen.last().is_some_and(|l| l.is_empty()) {
            screen.pop();
        }

        let hist = self.parser.callbacks();
        let scrolled_total = hist.dropped + hist.lines.len();
        let (start_abs, prev): (usize, &[String]) = if self.prev_abs >= hist.dropped {
            (self.prev_abs, &self.prev_screen)
        } else {
            (hist.dropped, &[])
        };
        let mut now: Vec<&str> = hist
            .lines
            .iter()
            .skip(start_abs - hist.dropped)
            .map(String::as_str)
            .collect();
        now.extend(screen.iter().map(String::as_str));

        let mut same = prev
            .iter()
            .zip(&now)
            .take_while(|(a, b)| a.as_str() == **b)
            .count();
        // Some consoles repaint the whole screen shifted up instead of scrolling it, so
        // the old screen reappears moved up. If its lines (bar the last, the prompt,
        // which changes as it's typed on) now start the screen, they've been seen.
        if same + 1 < prev.len() {
            for k in 1..prev.len().saturating_sub(1) {
                let n = prev.len() - 1 - k;
                let overlap = &prev[k..k + n];
                if now.len() >= n
                    && overlap.iter().zip(&now).all(|(a, b)| a.as_str() == *b)
                    && overlap.iter().any(|l| !l.is_empty())
                {
                    same = n;
                    break;
                }
            }
        }
        let out = now[same..].join("\n");

        self.prev_abs = scrolled_total;
        self.prev_screen = screen;
        out
    }
}

struct Inner {
    emu: StdMutex<Emu>,
    notify: Notify,
    ready: AtomicBool,
    dead: AtomicBool,
}

pub struct Terminal {
    sink: Arc<Mutex<SplitSink<Ws, Message>>>,
    inner: Arc<Inner>,
    reader: JoinHandle<()>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// What a read returned.
pub struct Chunk {
    pub text: String,
    /// The terminal has closed.
    pub closed: bool,
}

impl Terminal {
    /// Connect to the relay and wait for the agent to join and start the shell.
    pub async fn connect(url: &str, protocol: u8, cols: u32, rows: u32) -> Result<Self> {
        let (cols, rows) = (cols.clamp(20, 500) as u16, rows.clamp(5, 500) as u16);
        let (ws, _) = timeout(Duration::from_secs(15), connect_async(url))
            .await
            .context("terminal connect timed out")?
            .context("terminal websocket handshake failed")?;
        let (sink, mut stream) = ws.split();
        let sink = Arc::new(Mutex::new(sink));
        let inner = Arc::new(Inner {
            emu: StdMutex::new(Emu {
                // Scrollback capacity 0: rows are handed to `History` as they leave the screen.
                parser: vt100::Parser::new_with_callbacks(
                    NonZeroU16::new(rows).unwrap(),
                    NonZeroU16::new(cols).unwrap(),
                    0,
                    History::default(),
                ),
                dirty: false,
                last_data: None,
                prev_abs: 0,
                prev_screen: Vec::new(),
            }),
            notify: Notify::new(),
            ready: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        });

        let (sk, inn) = (sink.clone(), inner.clone());
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let bytes: Vec<u8> = match msg {
                    Message::Text(t) => {
                        if !inn.ready.load(Ordering::SeqCst) {
                            // "c" (or "cr", recorded) means the agent has joined the tunnel.
                            if t.as_str() == "c" || t.as_str() == "cr" {
                                let opts = format!(
                                    r#"{{"ctrlChannel":"102938","type":"options","cols":{cols},"rows":{rows}}}"#
                                );
                                let mut s = sk.lock().await;
                                if s.send(Message::Text(opts.into())).await.is_err()
                                    || s.send(Message::Text(protocol.to_string().into()))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                                drop(s);
                                inn.ready.store(true, Ordering::SeqCst);
                                inn.notify.notify_waiters();
                            }
                            continue;
                        }
                        // Ping/pong and other control messages aren't terminal output.
                        if t.starts_with(r#"{"ctrlChannel":"102938","type":""#) {
                            continue;
                        }
                        t.as_bytes().to_vec()
                    }
                    Message::Binary(b) => b.to_vec(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                {
                    let mut emu = inn.emu.lock().unwrap();
                    emu.parser.process(&bytes);
                    emu.dirty = true;
                    emu.last_data = Some(Instant::now());
                }
                inn.notify.notify_waiters();
            }
            inn.dead.store(true, Ordering::SeqCst);
            inn.notify.notify_waiters();
        });

        let term = Self {
            sink,
            inner,
            reader,
        };
        term.wait_ready(Duration::from_secs(25)).await?;
        Ok(term)
    }

    pub fn is_closed(&self) -> bool {
        self.inner.dead.load(Ordering::SeqCst)
    }

    async fn wait_ready(&self, wait: Duration) -> Result<()> {
        let deadline = Instant::now() + wait;
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.ready.load(Ordering::SeqCst) {
                return Ok(());
            }
            if self.inner.dead.load(Ordering::SeqCst) {
                bail!("the terminal tunnel closed before the agent joined");
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if timeout(left, notified).await.is_err() {
                bail!(
                    "the agent didn't join the terminal tunnel in time (device offline, or terminal not permitted)"
                );
            }
        }
    }

    pub async fn send(&self, input: &str) -> Result<()> {
        if self.inner.dead.load(Ordering::SeqCst) {
            bail!("terminal session has closed");
        }
        self.sink
            .lock()
            .await
            .send(Message::Binary(input.as_bytes().to_vec().into()))
            .await
            .context("sending to terminal")
    }

    /// Return what's new once output has arrived and then been quiet for `idle`,
    /// or when `max` has passed (possibly with nothing), or when the session closes.
    pub async fn read(&self, idle: Duration, max: Duration) -> Chunk {
        let start = Instant::now();
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let closed = self.inner.dead.load(Ordering::SeqCst);
            let (has, quiet_for) = {
                let e = self.inner.emu.lock().unwrap();
                (e.dirty, e.last_data.map(|t| t.elapsed()))
            };
            let timed_out = start.elapsed() >= max;
            let settled = has && quiet_for.is_some_and(|q| q >= idle);
            if settled || timed_out || closed {
                let text = self.inner.emu.lock().unwrap().take_new();
                return Chunk { text, closed };
            }
            let to_deadline = max.saturating_sub(start.elapsed());
            let wake = match quiet_for {
                Some(q) if has => idle.saturating_sub(q).min(to_deadline),
                _ => to_deadline,
            };
            let _ = timeout(wake.max(Duration::from_millis(5)), notified).await;
        }
    }
}
