//! Compositor channel — a Unix-socket side-channel between a portal (or any
//! external client) and mywima. Used for Phase 2/3 of the xdg-desktop-portal
//! plan: ask_user / screenshot / inject_input.
//!
//! Protocol: each message is a 4-byte little-endian length prefix followed by
//! that many bytes of payload. The socket lives at /tmp/mywima-channel.sock
//! and is created at compositor startup alongside the Wayland listening socket.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

pub const CHANNEL_PATH: &str = "/tmp/mywima-channel.sock";

fn handle_request(payload: &[u8]) -> Vec<u8> {
    let text = std::str::from_utf8(payload).unwrap_or("{}");
    let cmd = if text.contains("\"ask_user\"") { "ask_user" }
              else if text.contains("\"screenshot\"") { "screenshot" }
              else if text.contains("\"inject_input\"") { "inject_input" }
              else { "ping" };
    let resp = match cmd {
        "ping" => r#"{"ok":true}"#,
        "ask_user" => r#"{"answer":0,"status":"not_implemented"}"#,
        "screenshot" => r#"{"status":"not_implemented","path":""}"#,
        "inject_input" => r#"{"status":"not_implemented"}"#,
        _ => r#"{"error":"unknown_command"}"#,
    };
    resp.as_bytes().to_vec()
}

fn handle_stream(mut stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    loop {
        let mut len_buf = [0u8; 4];
        if stream.read_exact(&mut len_buf).is_err() { break; }
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut payload = vec![0u8; len];
        if stream.read_exact(&mut payload).is_err() { break; }
        let resp = handle_request(&payload);
        let _ = stream.write_all(&(resp.len() as u32).to_le_bytes());
        let _ = stream.write_all(&resp);
        let _ = stream.flush();
    }
}

pub fn start_channel() {
    let _ = std::fs::remove_file(CHANNEL_PATH);
    match UnixListener::bind(CHANNEL_PATH) {
        Ok(listener) => {
            eprintln!("[channel] listening on {}", CHANNEL_PATH);
            // handle client connections in a background thread
            thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => { handle_stream(stream); }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("[channel] bind failed: {e}");
        }
    }
}
