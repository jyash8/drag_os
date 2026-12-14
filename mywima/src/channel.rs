//! Newline-delimited JSON-RPC 2.0 Unix socket IPC for `mywima`.
//!
//! Binds `$XDG_RUNTIME_DIR/mywima-$WAYLAND_DISPLAY.sock` (fallback
//! `/tmp/mywima-$WAYLAND_DISPLAY.sock`) with mode `0600` inside `calloop`,
//! giving handlers direct `&mut State` access without extra locks or threads.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use serde_json::{json, Value};
use smithay::reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction};

use crate::config::LayoutMode;
use crate::data::Data;
use crate::input::{parse_action, Direction, SnapTarget};
use crate::state::State;
use crate::workspace::usable_output_bounds;

pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;

pub struct IpcSubscriber {
    pub stream: UnixStream,
    pub topics: HashSet<String>,
}

impl IpcSubscriber {
    pub fn matches(&self, topic: &str) -> bool {
        self.topics.is_empty() || self.topics.contains(topic) || self.topics.contains("*")
    }
}

pub fn ipc_socket_path(wayland_display: &OsStr) -> PathBuf {
    let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base_dir.join(format!("mywima-{}.sock", wayland_display.to_string_lossy()))
}

pub fn emit_event(subscribers: &mut Vec<IpcSubscriber>, topic: &str, method: &str, params: Value) {
    if subscribers.is_empty() {
        return;
    }
    let payload = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        })
    );
    let bytes = payload.as_bytes();
    subscribers.retain_mut(|sub| {
        if !sub.matches(topic) {
            return true;
        }
        match sub.stream.write_all(bytes) {
            Ok(()) => {
                let _ = sub.stream.flush();
                true
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(_) => false,
        }
    });
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn parse_direction(v: &str) -> Option<Direction> {
    match v.trim().to_lowercase().as_str() {
        "left" => Some(Direction::Left),
        "right" => Some(Direction::Right),
        "up" => Some(Direction::Up),
        "down" => Some(Direction::Down),
        _ => None,
    }
}

fn parse_snap_zone(v: &str) -> Option<SnapTarget> {
    match v.trim().to_lowercase().as_str() {
        "left" => Some(SnapTarget::Left),
        "right" => Some(SnapTarget::Right),
        "up" | "top" => Some(SnapTarget::Top),
        "down" | "bottom" => Some(SnapTarget::Bottom),
        "top_left" | "top-left" => Some(SnapTarget::TopLeft),
        "top_right" | "top-right" => Some(SnapTarget::TopRight),
        "bottom_left" | "bottom-left" => Some(SnapTarget::BottomLeft),
        "bottom_right" | "bottom-right" => Some(SnapTarget::BottomRight),
        "maximize" | "max" => Some(SnapTarget::Maximize),
        _ => None,
    }
}

fn target_window_for_id(state: &State, id_opt: Option<u64>) -> Option<smithay::desktop::Window> {
    match id_opt {
        Some(id) => state.workspaces.find_window_by_id(id),
        None => state.workspaces.get_active_window(),
    }
}

pub fn handle_rpc_request(line: &str, state: &mut State, client_stream: Option<&UnixStream>) -> Value {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return rpc_err(Value::Null, -32700, format!("parse error: {e}")),
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = req.get("method").and_then(|m| m.as_str()) else {
        return rpc_err(id, -32600, "invalid request: missing method");
    };
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "system.ping" => rpc_ok(
            id,
            json!({
                "pong": true,
                "pid": std::process::id(),
                "socket": state.ipc_socket_path,
                "x11_display": state.x11_display,
            }),
        ),
        "system.screenshot" => {
            let path = params
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    format!("/tmp/mywima-screenshot-{ts}.png")
                });
            state.pending_screenshot = Some(path.clone());
            state.render_requested = true;
            rpc_ok(id, json!({ "queued": true, "path": path }))
        }
        "workspace.list" => rpc_ok(id, json!(state.workspaces.workspace_snapshots())),
        "workspace.active" => {
            let active = state.workspaces.active();
            let mode = state.workspaces.active_layout_mode();
            let active_win_id = state
                .workspaces
                .get_active_window()
                .and_then(|w| crate::workspace::window_id(&w));
            rpc_ok(
                id,
                json!({
                    "index": active,
                    "number": active + 1,
                    "mode": mode,
                    "active_window_id": active_win_id,
                }),
            )
        }
        "window.list" => rpc_ok(id, json!(state.workspaces.window_snapshots(&state.space))),
        "window.active" => {
            let active_id = state
                .workspaces
                .get_active_window()
                .and_then(|w| crate::workspace::window_id(&w));
            let snap = state
                .workspaces
                .window_snapshots(&state.space)
                .into_iter()
                .find(|w| Some(w.id) == active_id);
            rpc_ok(id, json!(snap))
        }
        "output.list" => {
            let usable = usable_output_bounds(&state.space, &state.config);
            let outputs: Vec<Value> = state
                .space
                .outputs()
                .filter_map(|o| {
                    let geo = state.space.output_geometry(o)?;
                    let u = usable.unwrap_or(geo);
                    let scale = o.current_scale().fractional_scale();
                    Some(json!({
                        "name": o.name(),
                        "x": geo.loc.x,
                        "y": geo.loc.y,
                        "width": geo.size.w,
                        "height": geo.size.h,
                        "usable_x": u.loc.x,
                        "usable_y": u.loc.y,
                        "usable_w": u.size.w,
                        "usable_h": u.size.h,
                        "scale": scale,
                    }))
                })
                .collect();
            rpc_ok(id, Value::Array(outputs))
        }
        "config.get" => rpc_ok(
            id,
            json!({
                "builtin_bar": state.config.builtin_bar,
                "border_thickness": state.config.border_thickness,
                "border_radius": state.config.border_radius,
                "border_gap": state.config.border_gap,
                "default_layout_mode": state.config.default_layout_mode,
                "animation_duration_ms": state.config.animation_duration_ms,
                "terminal": state.config.terminal,
                "theme": state.config.theme,
            }),
        ),
        "action.dispatch" => {
            let Some(action_str) = params.get("action").and_then(|v| v.as_str()) else {
                return rpc_err(id, -32602, "missing string param 'action'");
            };
            let action = parse_action(action_str);
            state.dispatch_action(action);
            state.render_requested = true;
            rpc_ok(id, json!({ "ok": true }))
        }
        "workspace.switch" => {
            let Some(ws) = params.get("workspace").and_then(|v| v.as_u64()) else {
                return rpc_err(id, -32602, "missing numeric param 'workspace'");
            };
            let ws_idx = (ws as usize).min(8);
            state.switch_workspace(ws_idx);
            state.render_requested = true;
            rpc_ok(
                id,
                json!({
                    "workspace": state.workspaces.active(),
                    "mode": state.workspaces.active_layout_mode(),
                }),
            )
        }
        "workspace.set_mode" => {
            let ws_idx = params
                .get("workspace")
                .and_then(|v| v.as_u64())
                .map(|w| (w as usize).min(8))
                .unwrap_or_else(|| state.workspaces.active());
            let Some(mode_str) = params.get("mode").and_then(|v| v.as_str()) else {
                return rpc_err(id, -32602, "missing param 'mode'");
            };
            let mode = match mode_str.to_lowercase().as_str() {
                "tiling" => LayoutMode::Tiling,
                "floating" => LayoutMode::Floating,
                _ => return rpc_err(id, -32602, "mode must be 'tiling' or 'floating'"),
            };
            state.set_workspace_mode(ws_idx, mode);
            state.render_requested = true;
            rpc_ok(id, json!({ "workspace": ws_idx, "mode": mode }))
        }
        "workspace.toggle_mode" => {
            let ws_idx = params
                .get("workspace")
                .and_then(|v| v.as_u64())
                .map(|w| (w as usize).min(8))
                .unwrap_or_else(|| state.workspaces.active());
            let next = match state.workspaces.layout_mode(ws_idx) {
                LayoutMode::Tiling => LayoutMode::Floating,
                LayoutMode::Floating => LayoutMode::Tiling,
            };
            state.set_workspace_mode(ws_idx, next);
            state.render_requested = true;
            rpc_ok(id, json!({ "workspace": ws_idx, "mode": next }))
        }
        "window.focus" => {
            let Some(win_id) = params.get("id").and_then(|v| v.as_u64()) else {
                return rpc_err(id, -32602, "missing numeric param 'id'");
            };
            let Some(win) = state.workspaces.find_window_by_id(win_id) else {
                return rpc_err(id, -32004, "window not found");
            };
            let prev_ws = state.workspaces.active();
            if state.workspaces.focus_window(&win, &mut state.space) {
                state.activate_window(&win);
                if state.workspaces.active() != prev_ws {
                    let cur = state.workspaces.active();
                    let mode = state.workspaces.active_layout_mode();
                    state.emit_ipc_event(
                        "workspace",
                        "workspace.changed",
                        json!({ "workspace": cur, "mode": mode }),
                    );
                }
                state.render_requested = true;
                rpc_ok(id, json!({ "ok": true, "id": win_id }))
            } else {
                rpc_err(id, -32004, "could not focus window")
            }
        }
        "window.close" => {
            let win_id = params.get("id").and_then(|v| v.as_u64());
            let Some(win) = target_window_for_id(state, win_id) else {
                return rpc_err(id, -32004, "window not found");
            };
            crate::workspace::close_window(&win);
            rpc_ok(id, json!({ "ok": true }))
        }
        "window.toggle_float" => {
            let win_id = params.get("id").and_then(|v| v.as_u64());
            let Some(win) = target_window_for_id(state, win_id) else {
                return rpc_err(id, -32004, "window not found");
            };
            let ws = state
                .workspaces
                .workspace_of_window(&win)
                .unwrap_or_else(|| state.workspaces.active());
            state.workspaces.toggle_float(ws, &win, &mut state.space);
            state.render_requested = true;
            rpc_ok(id, json!({ "ok": true, "tiled": state.workspaces.is_window_tiled(&win) }))
        }
        "window.minimize" => {
            let win_id = params.get("id").and_then(|v| v.as_u64());
            let Some(win) = target_window_for_id(state, win_id) else {
                return rpc_err(id, -32004, "window not found");
            };
            state.minimize_target_window(&win);
            state.render_requested = true;
            rpc_ok(id, json!({ "ok": true }))
        }
        "window.unminimize" => {
            let win_id = params.get("id").and_then(|v| v.as_u64());
            let restored = match win_id {
                Some(wid) => state.workspaces.unminimize_window_by_id(wid, &mut state.space),
                None => state.workspaces.restore_last_minimized(&mut state.space),
            };
            if let Some(w) = restored {
                let wid = crate::workspace::window_id(&w);
                state.activate_window(&w);
                state.emit_ipc_event(
                    "window",
                    "window.minimized",
                    json!({ "id": wid, "minimized": false }),
                );
                state.render_requested = true;
                rpc_ok(id, json!({ "ok": true, "id": wid }))
            } else {
                rpc_err(id, -32004, "no minimized window found")
            }
        }
        "window.snap" => {
            let win_id = params.get("id").and_then(|v| v.as_u64());
            let Some(win) = target_window_for_id(state, win_id) else {
                return rpc_err(id, -32004, "window not found");
            };
            let Some(zone_str) = params.get("zone").and_then(|v| v.as_str()) else {
                return rpc_err(id, -32602, "missing param 'zone'");
            };
            let ok = if zone_str.eq_ignore_ascii_case("unsnap") {
                state.workspaces.unsnap_window(&win, &mut state.space)
            } else if let Some(zone) = parse_snap_zone(zone_str) {
                state.workspaces.snap_window(&win, zone, &mut state.space)
            } else {
                return rpc_err(id, -32602, "invalid snap zone");
            };
            state.render_requested = true;
            rpc_ok(id, json!({ "ok": ok }))
        }
        "split.resize" => {
            let Some(dir_str) = params.get("direction").and_then(|v| v.as_str()) else {
                return rpc_err(id, -32602, "missing param 'direction'");
            };
            let Some(dir) = parse_direction(dir_str) else {
                return rpc_err(id, -32602, "direction must be left/right/up/down");
            };
            state.workspaces.resize_active_split(dir, &mut state.space);
            state.render_requested = true;
            rpc_ok(id, json!({ "ok": true }))
        }
        "config.reload" => {
            state.reload_config();
            rpc_ok(id, json!({ "ok": true }))
        }
        "subscribe" => {
            let Some(stream) = client_stream else {
                return rpc_err(id, -32000, "subscription requires socket stream");
            };
            let mut topics = HashSet::new();
            if let Some(arr) = params.get("events").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        topics.insert(s.to_string());
                    }
                }
            }
            if topics.is_empty() {
                for default_topic in ["workspace", "window", "mode", "config"] {
                    topics.insert(default_topic.to_string());
                }
            }
            match stream.try_clone() {
                Ok(cloned) => {
                    state.ipc_subscribers.push(IpcSubscriber {
                        stream: cloned,
                        topics: topics.clone(),
                    });
                    rpc_ok(id, json!({ "subscribed": true, "events": topics.into_iter().collect::<Vec<_>>() }))
                }
                Err(e) => rpc_err(id, -32000, format!("failed to register subscriber: {e}")),
            }
        }
        _ => rpc_err(id, -32601, format!("method not found: {method}")),
    }
}

pub fn start_ipc_server(
    loop_handle: &LoopHandle<'static, Data>,
    wayland_display: &OsStr,
) -> Option<PathBuf> {
    let sock_path = ipc_socket_path(wayland_display);
    let _ = std::fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[ipc] bind {:?} failed: {e}", sock_path);
            return None;
        }
    };
    if let Err(e) = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)) {
        eprintln!("[ipc] chmod 0600 {:?} failed: {e}", sock_path);
    }
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("[ipc] set_nonblocking failed: {e}");
    }
    println!("[ipc] listening on {}", sock_path.display());

    let handle_clone = loop_handle.clone();
    let src = Generic::new(listener, Interest::READ, Mode::Level);
    if let Err(e) = loop_handle.insert_source(src, move |_, listener, _data| {
        loop {
            match listener.accept() {
                Ok((stream, _addr)) => {
                    let _ = stream.set_nonblocking(true);
                    let mut buf: Vec<u8> = Vec::new();
                    let client_src = Generic::new(stream, Interest::READ, Mode::Level);
                    let _ = handle_clone.insert_source(client_src, move |_, stream_wrapper, data| {
                        let mut tmp = [0u8; 4096];
                        let s: &UnixStream = stream_wrapper;
                        loop {
                            match (&*s).read(&mut tmp) {
                                Ok(0) => return Ok(PostAction::Remove),
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if buf.len() > MAX_IPC_LINE_BYTES && !buf.contains(&b'\n') {
                                        let err = format!(
                                            "{}\n",
                                            rpc_err(Value::Null, -32600, "line exceeds 64 KiB limit")
                                        );
                                        let _ = (&*s).write_all(err.as_bytes());
                                        buf.clear();
                                        return Ok(PostAction::Remove);
                                    }
                                }
                                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(_) => return Ok(PostAction::Remove),
                            }
                        }

                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                            let line = String::from_utf8_lossy(&line_bytes);
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let resp = handle_rpc_request(trimmed, &mut data.state, Some(s));
                            let out = format!("{resp}\n");
                            if (&*s).write_all(out.as_bytes()).is_err() {
                                return Ok(PostAction::Remove);
                            }
                            let _ = (&*s).flush();
                        }

                        Ok(PostAction::Continue)
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        Ok(PostAction::Continue)
    }) {
        eprintln!("[ipc] failed to register listener in calloop: {:?}", e.error);
        return None;
    }

    Some(sock_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipc_socket_path_uses_wayland_display() {
        let p = ipc_socket_path(OsStr::new("wayland-9"));
        assert!(p.ends_with("mywima-wayland-9.sock"));
    }

    #[test]
    fn test_parse_helpers() {
        assert_eq!(parse_direction("Left"), Some(Direction::Left));
        assert_eq!(parse_direction("invalid"), None);
        assert_eq!(parse_snap_zone("top_right"), Some(SnapTarget::TopRight));
        assert_eq!(parse_snap_zone("maximize"), Some(SnapTarget::Maximize));
        assert_eq!(parse_snap_zone("nope"), None);
    }
}
