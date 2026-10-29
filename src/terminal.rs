//! Interactive terminal sessions over MeshCentral's relay tunnel
//! (wss://host/meshrelay.ashx), the same route as the web UI's terminal.
//!
//! Unlike `runcommands`, this is a real shell: input goes in as keystrokes and
//! whatever the terminal prints comes back unmodified, prompt included. It does
//! not use the agent's single `runcommands` slot, so a stuck job there can't
//! block it, and a runaway process can be stopped with Ctrl-C.

use anyhow::{bail, Context, Result};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Default)]
struct Buf {
    data: Vec<u8>,
    last_data: Option<Instant>,
}

struct Inner {
    buf: StdMutex<Buf>,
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
        let (ws, _) = timeout(Duration::from_secs(15), connect_async(url))
            .await
            .context("terminal connect timed out")?
            .context("terminal websocket handshake failed")?;
        let (sink, mut stream) = ws.split();
        let sink = Arc::new(Mutex::new(sink));
        let inner = Arc::new(Inner {
            buf: StdMutex::new(Buf::default()),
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
                                    || s.send(Message::Text(protocol.to_string().into())).await.is_err()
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
                let mut buf = inn.buf.lock().unwrap();
                buf.data.extend_from_slice(&bytes);
                buf.last_data = Some(Instant::now());
                drop(buf);
                inn.notify.notify_waiters();
            }
            inn.dead.store(true, Ordering::SeqCst);
            inn.notify.notify_waiters();
        });

        let term = Self { sink, inner, reader };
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
                bail!("the agent didn't join the terminal tunnel in time (device offline, or terminal not permitted)");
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

    /// Return output once some has arrived and then been quiet for `idle`, or
    /// when `max` has passed (possibly with nothing), or when the session closes.
    pub async fn read(&self, idle: Duration, max: Duration) -> Chunk {
        let start = Instant::now();
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let closed = self.inner.dead.load(Ordering::SeqCst);
            let (has, quiet_for) = {
                let b = self.inner.buf.lock().unwrap();
                (!b.data.is_empty(), b.last_data.map(|t| t.elapsed()))
            };
            let timed_out = start.elapsed() >= max;
            let settled = has && quiet_for.is_some_and(|q| q >= idle);
            if settled || timed_out || closed {
                return self.drain(closed);
            }
            let to_deadline = max.saturating_sub(start.elapsed());
            let wake = match quiet_for {
                Some(q) if has => idle.saturating_sub(q).min(to_deadline),
                _ => to_deadline,
            };
            let _ = timeout(wake.max(Duration::from_millis(5)), notified).await;
        }
    }

    fn drain(&self, closed: bool) -> Chunk {
        let mut b = self.inner.buf.lock().unwrap();
        let bytes: Vec<u8> = std::mem::take(&mut b.data);
        Chunk { text: String::from_utf8_lossy(&bytes).into_owned(), closed }
    }
}
