//! Background Twitch IRC (chat) worker over a WebSocket.
//!
//! The blocking socket lives on a dedicated `std::thread`; it parses lines with
//! the pure [`galahub_core::irc`] layer and forwards [`ChatEvent`]s to the shell
//! over an `mpsc` channel. The shell drains them on the UI thread with a GPUI
//! timer (see `shell::ensure_twitch_chat_timer`). Nothing here touches GPUI.
//!
//! ## Anonymous, read-only
//!
//! No OAuth: the worker logs in as a random `justinfanNNNNN` viewer, asks for
//! the `twitch.tv/tags` + `twitch.tv/commands` capabilities, and JOINs the
//! channel. It only ever reads.
//!
//! ## Stop + reconnect
//!
//! Each worker owns an [`AtomicBool`] stop flag the shell flips when the channel
//! changes, the tab is left, or the player stops. A short socket read timeout
//! (500 ms) is set so the blocking read loop notices the flag promptly even on a
//! quiet channel. Any connect/read failure is surfaced honestly and retried with
//! exponential backoff (1→30 s).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use galahub_core::irc::{self, IrcEvent};

use tungstenite::stream::MaybeTlsStream;
use tungstenite::Message;

/// The socket read timeout — the loop wakes at least this often to check the
/// stop flag even when the channel is silent.
const READ_TIMEOUT_MS: u64 = 500;
/// Backoff bounds (seconds).
const BACKOFF_MIN: u64 = 1;
const BACKOFF_MAX: u64 = 30;

/// Honest connection state for the CHAT panel. No fabricated "online" — a
/// failure shows the real reason from the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatStatus {
    /// Dialling the IRC gateway (fresh worker, not yet joined).
    Connecting,
    /// Joined the channel and receiving its chat.
    Connected { channel: String },
    /// Dropped; retrying after `secs`, for the real `reason`.
    Retrying { reason: String, secs: u64 },
    /// Stopped with an honest reason (no channel set, or the socket gave up).
    Disconnected { reason: String },
}

impl ChatStatus {
    /// A short status-chip label.
    pub fn label(&self) -> String {
        match self {
            ChatStatus::Connecting => "connecting…".to_string(),
            ChatStatus::Connected { .. } => "connected".to_string(),
            ChatStatus::Retrying { secs, .. } => format!("reconnecting in {secs}s…"),
            ChatStatus::Disconnected { .. } => "disconnected".to_string(),
        }
    }

    /// The full honest line shown under the chip (names the channel / the real
    /// error).
    pub fn detail(&self) -> String {
        match self {
            ChatStatus::Connecting => "Dialling wss://irc-ws.chat.twitch.tv — anonymous, read-only.".to_string(),
            ChatStatus::Connected { channel } => format!("Reading #{} (anonymous justinfan viewer).", channel),
            ChatStatus::Retrying { reason, secs } => {
                format!("{reason} — retrying in {secs}s.")
            }
            ChatStatus::Disconnected { reason } => reason.clone(),
        }
    }

    /// True while a worker is live (connecting, connected or retrying).
    pub fn is_active(&self) -> bool {
        !matches!(self, ChatStatus::Disconnected { .. })
    }
}

/// One event from the chat worker, drained on the main thread.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatEvent {
    /// The worker is dialling (fresh attempt).
    Connecting,
    /// The channel JOIN was confirmed — the connection is up.
    Connected { channel: String },
    /// A failure; the worker will retry after `secs`.
    Retry { reason: String, secs: u64 },
    /// A real chat message.
    Message(irc::ChatMessage),
    /// A server NOTICE (errors, rate limits) — honest text.
    Notice(String),
    /// The channel currently has this many chatters (from NAMES/JOIN/PART).
    Chatters(usize),
}

/// The backoff delay (seconds) for the `attempt`-th retry (0-based), doubling
/// from [`BACKOFF_MIN`] and capped at [`BACKOFF_MAX`]. Pure (unit-tested).
pub fn backoff_secs(attempt: u32) -> u64 {
    let mut s = BACKOFF_MIN;
    for _ in 0..attempt {
        s = s.saturating_mul(2);
        if s >= BACKOFF_MAX {
            return BACKOFF_MAX;
        }
    }
    s.min(BACKOFF_MAX)
}

/// Whether a tungstenite error is just a read timeout (not a real failure).
pub fn is_read_timeout(e: &tungstenite::Error) -> bool {
    matches!(
        e,
        tungstenite::Error::Io(io)
            if matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    )
}

/// Spawn a chat worker for `channel` (a login or `#login`). The returned
/// [`AtomicBool`] is the stop flag — set it to `true` to ask the worker to
/// finish. Events arrive on `tx`.
pub fn spawn(channel: String, tx: Sender<ChatEvent>) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let name = format!("twitch-chat-{}", irc::channel_login(&channel));
    let spawned = std::thread::Builder::new().name(name).spawn(move || {
        run(channel, tx, stop_thread);
    });
    if let Err(e) = spawned {
        // The worker could not start — nothing else to do here; the shell's
        // channel will simply see no events and can report the timeout.
        eprintln!("[twitch-chat] failed to spawn worker: {e}");
    }
    stop
}

/// The worker loop: connect, read, and reconnect with backoff until stopped.
fn run(channel: String, tx: Sender<ChatEvent>, stop: Arc<AtomicBool>) {
    let mut attempt: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let _ = tx.send(ChatEvent::Connecting);
        match connect_and_read(&channel, &tx, &stop) {
            Ok(()) => break, // stop requested
            Err(reason) => {
                if stop.load(Ordering::Relaxed) {
                    let _ = tx.send(ChatEvent::Retry { reason, secs: 0 });
                    break;
                }
                let secs = backoff_secs(attempt);
                let _ = tx.send(ChatEvent::Retry { reason, secs });
                attempt = attempt.saturating_add(1);
                sleep_interruptible(Duration::from_secs(secs), &stop);
            }
        }
    }
}

/// Sleep in short slices so a stop request is honoured quickly.
fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Connect, send the anonymous banner, and read until stopped or an error.
fn connect_and_read(
    channel: &str,
    tx: &Sender<ChatEvent>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let nick = irc::random_anonymous_nick();
    let (mut ws, _resp) = tungstenite::connect("wss://irc-ws.chat.twitch.tv:443")
        .map_err(|e| format!("Could not reach Twitch IRC: {e}"))?;

    // A read timeout so the blocking read wakes to check the stop flag.
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)));
        }
        MaybeTlsStream::Rustls(s) => {
            let _ = s.sock.set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)));
        }
        _ => {}
    }

    for line in irc::connect_banner(&nick, channel) {
        ws.send(Message::text(irc::crlf(&line)))
            .map_err(|e| format!("IRC handshake send failed: {e}"))?;
    }

    let mut users = irc::UserList::new();
    let mut last_chatters: usize = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            let _ = ws.flush();
            return Ok(());
        }
        let frame = match ws.read() {
            Ok(f) => f,
            Err(e) if is_read_timeout(&e) => continue,
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                return Err("Twitch IRC closed the connection".to_string());
            }
            Err(e) => return Err(format!("IRC read failed: {e}")),
        };

        let text = match frame {
            Message::Text(t) => t.as_str().to_string(),
            Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
                continue;
            }
            Message::Pong(_) | Message::Close(_) | Message::Frame(_) => continue,
        };

        // One WebSocket frame can carry several CRLF-separated IRC lines.
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r');
            let Some(msg) = irc::parse_line(line) else { continue };
            if let Some(pong) = msg.pong() {
                let _ = ws.send(Message::text(irc::crlf(&pong)));
            }
            match irc::interpret(&msg, &nick) {
                IrcEvent::Message(m) => {
                    let _ = tx.send(ChatEvent::Message(m));
                }
                IrcEvent::Joined { channel } => {
                    let _ = tx.send(ChatEvent::Connected { channel });
                }
                IrcEvent::Notice(n) => {
                    let _ = tx.send(ChatEvent::Notice(n));
                }
                IrcEvent::Names(names) => users.set_names(&names),
                IrcEvent::UserJoin(n) => {
                    users.add(&n);
                }
                IrcEvent::UserPart(n) => {
                    users.remove(&n);
                }
                IrcEvent::Welcome | IrcEvent::NamesEnd | IrcEvent::Ping(_) | IrcEvent::Other => {}
            }
            if users.count() != last_chatters {
                last_chatters = users.count();
                let _ = tx.send(ChatEvent::Chatters(last_chatters));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(0), BACKOFF_MIN);
        assert_eq!(backoff_secs(1), 2);
        assert_eq!(backoff_secs(2), 4);
        assert_eq!(backoff_secs(3), 8);
        assert_eq!(backoff_secs(4), 16);
        assert_eq!(backoff_secs(5), BACKOFF_MAX);
        // Stays capped, never overflows, for a large attempt count.
        assert_eq!(backoff_secs(50), BACKOFF_MAX);
        assert_eq!(backoff_secs(u32::MAX), BACKOFF_MAX);
    }

    #[test]
    fn read_timeout_classification() {
        let t = tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "timeout",
        ));
        assert!(is_read_timeout(&t));
        let other = tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(!is_read_timeout(&other));
        assert!(!is_read_timeout(&tungstenite::Error::ConnectionClosed));
    }

    #[test]
    fn chat_status_labels_and_detail() {
        let c = ChatStatus::Connected { channel: "shroud".into() };
        assert_eq!(c.label(), "connected");
        assert!(c.detail().contains("#shroud"));
        assert!(c.is_active());

        let r = ChatStatus::Retrying { reason: "boom".into(), secs: 4 };
        assert_eq!(r.label(), "reconnecting in 4s…");
        assert!(r.detail().contains("boom"));
        assert!(r.is_active());

        let c = ChatStatus::Connecting;
        assert_eq!(c.label(), "connecting…");
        assert!(c.is_active());

        let d = ChatStatus::Disconnected { reason: "no channel".into() };
        assert_eq!(d.label(), "disconnected");
        assert!(!d.is_active());
        assert_eq!(d.detail(), "no channel");
    }
}
