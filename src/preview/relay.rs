//! Graphics relay for Neovim's `:terminal`.
//!
//! Neovim's terminal (libvterm) drops kitty graphics data, so the image frames
//! cannot go through the pty. When the plugin starts nnnyaz with
//! `NNNYAZ_GRAPHICS_PORT` and `NNNYAZ_GRAPHICS_TOKEN`, kitty APC frames are
//! written to a loopback TCP socket instead. The plugin forwards them to the
//! outer terminal and acknowledges each transmit, so placeholders are only
//! drawn after the image data has arrived.

use std::{
    io::{ErrorKind, Read, Write},
    net::TcpStream,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

struct Relay {
    write: Mutex<TcpStream>,
    /// A cloned handle for reading acks, so waiting for an ack never blocks a
    /// frame (or a delete) that the UI thread wants to send.
    read: Mutex<TcpStream>,
}

static RELAY: OnceLock<Option<Relay>> = OnceLock::new();

/// True when the plugin asked for the relay (the env vars are set).
pub fn requested() -> bool {
    std::env::var_os("NNNYAZ_GRAPHICS_PORT").is_some()
        && std::env::var_os("NNNYAZ_GRAPHICS_TOKEN").is_some()
}

/// Connect to the plugin's relay and authenticate with the token. Returns false
/// when not requested or when the connection fails.
pub fn init() -> bool {
    let state = RELAY.get_or_init(|| {
        let port: u16 = std::env::var("NNNYAZ_GRAPHICS_PORT").ok()?.parse().ok()?;
        let token = std::env::var("NNNYAZ_GRAPHICS_TOKEN").ok()?;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        stream.write_all(format!("{token}\n").as_bytes()).ok()?;
        stream.flush().ok()?;
        let read = stream.try_clone().ok()?;
        Some(Relay {
            write: Mutex::new(stream),
            read: Mutex::new(read),
        })
    });
    state.is_some()
}

pub fn is_active() -> bool {
    RELAY.get().is_some_and(|r| r.is_some())
}

/// Send one frame to the relay. Returns false when no relay is active, so the
/// caller can fall back to stdout.
pub fn write(seq: &str) -> bool {
    write_bytes(seq.as_bytes())
}

/// Send raw frame bytes (kitty APC or sixel sequences) to the relay.
pub fn write_bytes(data: &[u8]) -> bool {
    let Some(relay) = RELAY.get().and_then(|r| r.as_ref()) else {
        return false;
    };
    let mut stream = relay.write.lock().unwrap_or_else(|e| e.into_inner());
    let _ = stream.write_all(data);
    let _ = stream.flush();
    true
}

/// Send all chunks of one image while holding the write lock, so chunks of
/// two images never interleave. Stops when `cancel` is set. Returns false when
/// no relay is active so the caller can fall back to stdout.
pub fn write_chunks_cancellable(chunks: &[String], cancel: &AtomicBool) -> bool {
    let Some(relay) = RELAY.get().and_then(|r| r.as_ref()) else {
        return false;
    };
    let mut stream = relay.write.lock().unwrap_or_else(|e| e.into_inner());
    for c in chunks {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if stream.write_all(c.as_bytes()).is_err() {
            break;
        }
    }
    let _ = stream.flush();
    true
}

/// Wait briefly for the plugin's `A<id>\n` acknowledgement after a transmit.
/// The plugin sends it once the image data has reached the outer terminal.
/// Stops early when the transmit is cancelled.
pub fn wait_ack(id: u32, cancel: &AtomicBool) {
    let Some(relay) = RELAY.get().and_then(|r| r.as_ref()) else {
        return;
    };
    let mut stream = relay.read.lock().unwrap_or_else(|e| e.into_inner());
    let want = format!("A{id}\n");
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 128];
    while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(want.len()).any(|w| w == want.as_bytes()) {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
}

/// Parse `NNNYAZ_CELL_SIZE` (`WxH`).
pub fn cell_size() -> Option<(u16, u16)> {
    let raw = std::env::var("NNNYAZ_CELL_SIZE").ok()?;
    let raw = raw.trim();
    let (w, h) = raw.split_once('x').or_else(|| raw.split_once('X'))?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}
