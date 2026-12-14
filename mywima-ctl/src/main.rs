//! Standalone CLI client for interacting with a running `mywima` compositor
//! over its newline-delimited JSON-RPC 2.0 Unix domain socket.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process;

use serde_json::{json, Value};

#[derive(Debug, PartialEq, Eq)]
struct CliOptions {
    socket: Option<PathBuf>,
    json_output: bool,
    args: Vec<String>,
}

fn print_help() {
    println!(
        "mywima-ctl — control and query a running mywima compositor

USAGE:
  mywima-ctl [OPTIONS] <COMMAND>

OPTIONS:
  -s, --socket <PATH>   Path to mywima IPC socket (overrides $MYWIMA_SOCKET)
  -j, --json            Print raw JSON result instead of formatted text
  -h, --help            Print this help message

COMMANDS:
  ping                              Check compositor connectivity
  screenshot [PATH]                 Capture output framebuffer to PNG file
  config                            Show active compositor config & theme tokens
  reload                            Reload config.toml
  outputs                           List connected outputs & usable bounds
  workspaces                        List workspaces and their layout modes
  active-workspace                  Show active workspace details
  workspace <INDEX>                 Switch to workspace (0..8)
  workspace mode <tiling|floating|toggle> [INDEX]
                                    Get/set/toggle workspace layout mode
  windows                           List all managed windows
  active-window                     Show active focused window
  window focus <ID>                 Focus window by ID (unminimizes if needed)
  window close [ID]                 Close window (defaults to active window)
  window toggle-float [ID]          Toggle floating/tiling for window
  window minimize [ID]              Minimize window
  window unminimize [ID]            Unminimize window (or last minimized)
  window snap <ZONE> [ID]           Snap window (left, right, up, down, top_left,
                                    top_right, bottom_left, bottom_right, maximize, unsnap)
  split resize <left|right|up|down> Resize active dwindle tiled split
  dispatch <ACTION>                 Run compositor action/command (e.g. toggle_float, kitty)
  subscribe [TOPICS...]             Stream events (workspace, window, mode, config)
  raw <METHOD> [PARAMS_JSON]        Send a raw JSON-RPC 2.0 method call"
    );
}

fn parse_cli(raw_args: &[String]) -> Result<CliOptions, String> {
    let mut socket = None;
    let mut json_output = false;
    let mut args = Vec::new();

    let mut i = 0;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        match arg.as_str() {
            "-j" | "--json" => json_output = true,
            "-s" | "--socket" => {
                i += 1;
                let path = raw_args
                    .get(i)
                    .ok_or_else(|| format!("missing path after {arg}"))?;
                socket = Some(PathBuf::from(path));
            }
            _ if arg.starts_with("--socket=") => {
                let path = &arg["--socket=".len()..];
                if path.is_empty() {
                    return Err("empty path in --socket=".to_string());
                }
                socket = Some(PathBuf::from(path));
            }
            _ => args.push(arg.clone()),
        }
        i += 1;
    }

    Ok(CliOptions {
        socket,
        json_output,
        args,
    })
}

fn runtime_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(xdg));
    }
    let tmp = PathBuf::from("/tmp");
    if !dirs.contains(&tmp) {
        dirs.push(tmp);
    }
    dirs
}

fn discover_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Ok(sock) = env::var("MYWIMA_SOCKET") {
        let trimmed = sock.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(wd) = env::var("WAYLAND_DISPLAY") {
        let wd = wd.trim();
        if !wd.is_empty() {
            for dir in runtime_dirs() {
                let candidate = dir.join(format!("mywima-{wd}.sock"));
                if candidate.exists() {
                    return Ok(candidate);
                }
            }
        }
    }

    // Fallback: look for an active `mywima-*.sock` in runtime dirs, preferring newest.
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for dir in runtime_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("mywima-") && name_str.ends_with(".sock") {
                let path = entry.path();
                if UnixStream::connect(&path).is_ok() {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    candidates.push((mtime, path));
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .next()
        .map(|(_, p)| p)
        .ok_or_else(|| {
            "could not find a running mywima IPC socket (set MYWIMA_SOCKET or pass --socket)"
                .to_string()
        })
}

fn build_rpc_call(args: &[String]) -> Result<(&'static str, String, Value, bool), String> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    match cmd {
        "ping" => Ok(("system.ping", "system.ping".to_string(), json!({}), false)),
        "screenshot" => {
            let params = match args.get(1) {
                Some(path) => json!({ "path": path }),
                None => json!({}),
            };
            Ok((
                "system.screenshot",
                "system.screenshot".to_string(),
                params,
                false,
            ))
        }
        "config" => Ok(("config.get", "config.get".to_string(), json!({}), false)),
        "reload" => Ok(("config.reload", "config.reload".to_string(), json!({}), false)),
        "outputs" => Ok(("output.list", "output.list".to_string(), json!({}), false)),
        "workspaces" => Ok((
            "workspace.list",
            "workspace.list".to_string(),
            json!({}),
            false,
        )),
        "active-workspace" => Ok((
            "workspace.active",
            "workspace.active".to_string(),
            json!({}),
            false,
        )),
        "windows" => Ok(("window.list", "window.list".to_string(), json!({}), false)),
        "active-window" => Ok((
            "window.active",
            "window.active".to_string(),
            json!({}),
            false,
        )),
        "workspace" => build_workspace_call(&args[1..]),
        "window" => build_window_call(&args[1..]),
        "split" => build_split_call(&args[1..]),
        "dispatch" => {
            if args.len() < 2 {
                return Err("usage: mywima-ctl dispatch <ACTION>".to_string());
            }
            let action = args[1..].join(" ");
            Ok((
                "action.dispatch",
                "action.dispatch".to_string(),
                json!({ "action": action }),
                false,
            ))
        }
        "subscribe" => {
            let events: Vec<&str> = args[1..].iter().map(|s| s.as_str()).collect();
            Ok((
                "subscribe",
                "subscribe".to_string(),
                json!({ "events": events }),
                true,
            ))
        }
        "raw" => {
            let method = args
                .get(1)
                .ok_or_else(|| "usage: mywima-ctl raw <METHOD> [PARAMS_JSON]".to_string())?;
            let params = match args.get(2) {
                Some(raw_json) => serde_json::from_str::<Value>(raw_json)
                    .map_err(|e| format!("invalid JSON params: {e}"))?,
                None => json!({}),
            };
            let is_sub = method == "subscribe";
            Ok(("raw", method.clone(), params, is_sub))
        }
        _ => Err(format!("unknown command '{cmd}' (try --help)")),
    }
}

fn build_workspace_call(args: &[String]) -> Result<(&'static str, String, Value, bool), String> {
    let sub = args
        .first()
        .ok_or_else(|| "usage: mywima-ctl workspace <INDEX|list|active|mode ...>".to_string())?;
    match sub.as_str() {
        "list" => Ok((
            "workspace.list",
            "workspace.list".to_string(),
            json!({}),
            false,
        )),
        "active" => Ok((
            "workspace.active",
            "workspace.active".to_string(),
            json!({}),
            false,
        )),
        "switch" => {
            let idx_str = args
                .get(1)
                .ok_or_else(|| "usage: mywima-ctl workspace switch <INDEX>".to_string())?;
            let ws = parse_u64(idx_str, "workspace index")?;
            Ok((
                "workspace.switch",
                "workspace.switch".to_string(),
                json!({ "workspace": ws }),
                false,
            ))
        }
        "mode" => {
            let Some(mode_arg) = args.get(1) else {
                return Ok((
                    "workspace.active",
                    "workspace.active".to_string(),
                    json!({}),
                    false,
                ));
            };
            let ws_opt = match args.get(2) {
                Some(idx) => Some(parse_u64(idx, "workspace index")?),
                None => None,
            };
            if mode_arg.eq_ignore_ascii_case("toggle") {
                let params = match ws_opt {
                    Some(w) => json!({ "workspace": w }),
                    None => json!({}),
                };
                Ok((
                    "workspace.toggle_mode",
                    "workspace.toggle_mode".to_string(),
                    params,
                    false,
                ))
            } else {
                let params = match ws_opt {
                    Some(w) => json!({ "workspace": w, "mode": mode_arg }),
                    None => json!({ "mode": mode_arg }),
                };
                Ok((
                    "workspace.set_mode",
                    "workspace.set_mode".to_string(),
                    params,
                    false,
                ))
            }
        }
        other => {
            let ws = parse_u64(other, "workspace index")?;
            Ok((
                "workspace.switch",
                "workspace.switch".to_string(),
                json!({ "workspace": ws }),
                false,
            ))
        }
    }
}

fn build_window_call(args: &[String]) -> Result<(&'static str, String, Value, bool), String> {
    let sub = args
        .first()
        .ok_or_else(|| "usage: mywima-ctl window <list|active|focus|close|toggle-float|minimize|unminimize|snap>".to_string())?;
    match sub.as_str() {
        "list" => Ok(("window.list", "window.list".to_string(), json!({}), false)),
        "active" => Ok((
            "window.active",
            "window.active".to_string(),
            json!({}),
            false,
        )),
        "focus" => {
            let id = parse_u64(
                args.get(1)
                    .ok_or_else(|| "usage: mywima-ctl window focus <ID>".to_string())?,
                "window id",
            )?;
            Ok((
                "window.focus",
                "window.focus".to_string(),
                json!({ "id": id }),
                false,
            ))
        }
        "close" => Ok((
            "window.close",
            "window.close".to_string(),
            optional_id_params(args.get(1))?,
            false,
        )),
        "toggle-float" | "toggle_float" => Ok((
            "window.toggle_float",
            "window.toggle_float".to_string(),
            optional_id_params(args.get(1))?,
            false,
        )),
        "minimize" => Ok((
            "window.minimize",
            "window.minimize".to_string(),
            optional_id_params(args.get(1))?,
            false,
        )),
        "unminimize" => Ok((
            "window.unminimize",
            "window.unminimize".to_string(),
            optional_id_params(args.get(1))?,
            false,
        )),
        "snap" => {
            let zone = args
                .get(1)
                .ok_or_else(|| "usage: mywima-ctl window snap <ZONE> [ID]".to_string())?;
            let params = match args.get(2) {
                Some(id_str) => json!({ "zone": zone, "id": parse_u64(id_str, "window id")? }),
                None => json!({ "zone": zone }),
            };
            Ok(("window.snap", "window.snap".to_string(), params, false))
        }
        other => Err(format!("unknown window subcommand '{other}'")),
    }
}

fn build_split_call(args: &[String]) -> Result<(&'static str, String, Value, bool), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    let dir = match sub {
        "resize" => args
            .get(1)
            .ok_or_else(|| "usage: mywima-ctl split resize <left|right|up|down>".to_string())?,
        "left" | "right" | "up" | "down" => sub,
        _ => return Err("usage: mywima-ctl split resize <left|right|up|down>".to_string()),
    };
    Ok((
        "split.resize",
        "split.resize".to_string(),
        json!({ "direction": dir }),
        false,
    ))
}

fn parse_u64(s: &str, label: &str) -> Result<u64, String> {
    s.parse::<u64>()
        .map_err(|_| format!("invalid {label} '{s}' (expected integer)"))
}

fn optional_id_params(arg: Option<&String>) -> Result<Value, String> {
    match arg {
        Some(s) => Ok(json!({ "id": parse_u64(s, "window id")? })),
        None => Ok(json!({})),
    }
}

fn format_pretty_output(method: &str, result: &Value) {
    match method {
        "workspace.list" => {
            if let Some(arr) = result.as_array() {
                println!(
                    "{:<5} {:<9} {:<9} {:<8} {:<9} {}",
                    "IDX", "ACTIVE", "MODE", "WINDOWS", "FLOATING", "MINIMIZED"
                );
                for ws in arr {
                    let idx = ws["index"].as_u64().unwrap_or(0);
                    let active = if ws["active"].as_bool().unwrap_or(false) {
                        "*"
                    } else {
                        ""
                    };
                    let mode = ws["mode"].as_str().unwrap_or("-");
                    let wins = ws["window_count"].as_u64().unwrap_or(0);
                    let floating = ws["floating_count"].as_u64().unwrap_or(0);
                    let min = ws["minimized_count"].as_u64().unwrap_or(0);
                    println!("{idx:<5} {active:<9} {mode:<9} {wins:<8} {floating:<9} {min}");
                }
                return;
            }
        }
        "window.list" => {
            if let Some(arr) = result.as_array() {
                if arr.is_empty() {
                    println!("(no windows)");
                    return;
                }
                println!(
                    "{:<20} {:<4} {:<10} {:<16} {:<16} {}",
                    "ID", "WS", "STATE", "GEOMETRY", "APP_ID", "TITLE"
                );
                for w in arr {
                    let id = w["id"].as_u64().unwrap_or(0);
                    let ws = w["workspace"].as_u64().unwrap_or(0);
                    let state = if w["minimized"].as_bool().unwrap_or(false) {
                        "min"
                    } else if w["fullscreen"].as_bool().unwrap_or(false) {
                        "full"
                    } else if w["maximized"].as_bool().unwrap_or(false) {
                        "max"
                    } else if w["floating"].as_bool().unwrap_or(false) {
                        "float"
                    } else {
                        "tiled"
                    };
                    let focus_mark = if w["focused"].as_bool().unwrap_or(false) {
                        "*"
                    } else {
                        " "
                    };
                    let geom = format!(
                        "{},{} {}x{}",
                        w["x"].as_i64().unwrap_or(0),
                        w["y"].as_i64().unwrap_or(0),
                        w["w"].as_i64().unwrap_or(0),
                        w["h"].as_i64().unwrap_or(0)
                    );
                    let app = w["app_id"].as_str().unwrap_or("");
                    let title = w["title"].as_str().unwrap_or("");
                    println!(
                        "{id:<20} {ws:<4} {focus_mark}{state:<9} {geom:<16} {app:<16} {title}"
                    );
                }
                return;
            }
        }
        "output.list" => {
            if let Some(arr) = result.as_array() {
                for o in arr {
                    println!(
                        "{}: {}x{} @ {},{} (usable {}x{} @ {},{}, scale {})",
                        o["name"].as_str().unwrap_or("?"),
                        o["width"].as_i64().unwrap_or(0),
                        o["height"].as_i64().unwrap_or(0),
                        o["x"].as_i64().unwrap_or(0),
                        o["y"].as_i64().unwrap_or(0),
                        o["usable_w"].as_i64().unwrap_or(0),
                        o["usable_h"].as_i64().unwrap_or(0),
                        o["usable_x"].as_i64().unwrap_or(0),
                        o["usable_y"].as_i64().unwrap_or(0),
                        o["scale"].as_f64().unwrap_or(1.0),
                    );
                }
                return;
            }
        }
        _ => {}
    }

    println!(
        "{}",
        serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
    );
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }

    let opts = parse_cli(&raw_args)?;
    if opts.args.is_empty() {
        print_help();
        return Ok(());
    }

    let (_kind, method, params, is_subscribe) = build_rpc_call(&opts.args)?;
    let sock_path = discover_socket(opts.socket.as_deref())?;

    let mut stream = UnixStream::connect(&sock_path)
        .map_err(|e| format!("failed to connect to {}: {e}", sock_path.display()))?;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let line = format!("{req}\n");
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write error: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("read error: {e}"))?;
    if n == 0 {
        return Err("compositor closed connection without replying".to_string());
    }

    let resp: Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| format!("invalid JSON-RPC response: {e}"))?;

    if let Some(err) = resp.get("error") {
        let code = err["code"].as_i64().unwrap_or(-1);
        let msg = err["message"].as_str().unwrap_or("unknown error");
        return Err(format!("RPC error ({code}): {msg}"));
    }

    let result = resp.get("result").unwrap_or(&Value::Null);
    if opts.json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
        );
    } else if !is_subscribe {
        format_pretty_output(&method, result);
    }

    if is_subscribe {
        loop {
            let mut ev_line = String::new();
            match reader.read_line(&mut ev_line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = ev_line.trim();
                    if !trimmed.is_empty() {
                        println!("{trimmed}");
                    }
                }
                Err(e) => return Err(format!("stream error: {e}")),
            }
        }
    }

    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("mywima-ctl: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_flags() {
        let raw: Vec<String> = vec![
            "--socket",
            "/tmp/test.sock",
            "-j",
            "workspace",
            "mode",
            "floating",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let opts = parse_cli(&raw).unwrap();
        assert_eq!(opts.socket, Some(PathBuf::from("/tmp/test.sock")));
        assert!(opts.json_output);
        assert_eq!(opts.args, vec!["workspace", "mode", "floating"]);
    }

    #[test]
    fn test_build_rpc_calls() {
        let (_, method, params, sub) = build_rpc_call(&["ping".into()]).unwrap();
        assert_eq!(method, "system.ping");
        assert_eq!(params, json!({}));
        assert!(!sub);

        let (_, method, params, _) =
            build_rpc_call(&["workspace".into(), "mode".into(), "toggle".into()]).unwrap();
        assert_eq!(method, "workspace.toggle_mode");
        assert_eq!(params, json!({}));

        let (_, method, params, _) =
            build_rpc_call(&["window".into(), "snap".into(), "left".into(), "42".into()])
                .unwrap();
        assert_eq!(method, "window.snap");
        assert_eq!(params, json!({ "zone": "left", "id": 42 }));

        let (_, method, params, sub) =
            build_rpc_call(&["subscribe".into(), "workspace".into(), "window".into()]).unwrap();
        assert_eq!(method, "subscribe");
        assert_eq!(params, json!({ "events": ["workspace", "window"] }));
        assert!(sub);
    }
}
