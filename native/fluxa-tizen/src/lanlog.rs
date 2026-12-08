//! Fluxa's log on the local network: `http://<TV>:8098/` serves this session's
//! log ("Everything") and the previous session's, to view or download. The
//! "Log on local network" setting (Tizen page) turns it off: at once after the
//! next video opens, and at the next start through the `lanlog-off` marker.
//!
//! The same server takes test commands, for driving the app from a computer
//! (the setting turns them off too):
//!
//! - `/cmd/play?url=<url>[&title=<text>]` plays a stream URL (as "open file")
//! - `/cmd/key?k=up|down|left|right|enter|back` presses a remote key
//! - `/cmd/media?name=<command>[&value=<number>]` a player media command
//! - `/cmd/action?json=<NativeAction JSON>` any host action
//! - `/cmd/mpv?name=<property>&value=<value>` sets an mpv property (sid, aid...)
//! - `/cmd/exit` closes the app
//!
//! Values are percent-encoded. Commands run on the UI thread at its next tick
//! (`take_commands`); the log names each one, never a URL's path or query.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const PORT: u16 = 8098;
const CURRENT: &str = "fluxa.log";
const PREVIOUS: &str = "fluxa-previous.log";
const MARKER: &str = "lanlog-off";

static ENABLED: AtomicBool = AtomicBool::new(true);
static STARTED: AtomicBool = AtomicBool::new(false);
// The launcher (Program.cs) moves the last session's fluxa.log to
// fluxa-previous.log before this library loads.
static DATA: Mutex<Option<PathBuf>> = Mutex::new(None);
static COMMANDS: Mutex<Vec<Command>> = Mutex::new(Vec::new());

/// A test command from the network, run on the UI thread.
pub enum Command {
    /// A host action as JSON (`push_action_json`).
    Action(String),
    Key(String),
    Exit,
}

/// The commands that arrived since the last call.
pub fn take_commands() -> Vec<Command> {
    COMMANDS
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

fn queue(command: Command) {
    if let Ok(mut queue) = COMMANDS.lock() {
        queue.push(command);
    }
}

/// Percent-decoding for query values (`+` is a space).
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| decode(value))
    })
}

fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?']).next())
        .unwrap_or("?")
}

/// `/cmd/...`: queues the command, or says what is wrong with it.
fn command(path: &str, query: &str) -> Result<String, String> {
    match path {
        "/cmd/play" => {
            let url = param(query, "url").filter(|url| url.contains("://"));
            let url = url.ok_or("play needs url=<percent-encoded URL>")?;
            let title = param(query, "title").unwrap_or_else(|| "Network test".into());
            let action = serde_json::json!({"type": "openFile", "uri": url, "title": title});
            queue(Command::Action(action.to_string()));
            Ok(format!("play queued (host {})", host_of(&url)))
        }
        "/cmd/key" => {
            let key = param(query, "k").unwrap_or_default().to_ascii_lowercase();
            if !["up", "down", "left", "right", "enter", "back"].contains(&key.as_str()) {
                return Err("key needs k=up|down|left|right|enter|back".into());
            }
            queue(Command::Key(key.clone()));
            Ok(format!("key {key} queued"))
        }
        "/cmd/media" => {
            let name = param(query, "name").filter(|name| !name.is_empty());
            let name = name.ok_or("media needs name=<command>")?;
            let value = param(query, "value")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0);
            let action =
                serde_json::json!({"type": "mediaCommand", "command": name, "value": value});
            queue(Command::Action(action.to_string()));
            Ok(format!("media {name} {value} queued"))
        }
        "/cmd/action" => {
            let json = param(query, "json").ok_or("action needs json=<NativeAction JSON>")?;
            serde_json::from_str::<serde_json::Value>(&json).map_err(|e| e.to_string())?;
            queue(Command::Action(json));
            Ok("action queued".into())
        }
        "/cmd/mpv" => {
            let name = param(query, "name").unwrap_or_default();
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/');
            if !valid {
                return Err("mpv needs name=<property> (letters, digits, - and /)".into());
            }
            let value = param(query, "value").unwrap_or_default();
            crate::video::queue_property(name.clone(), value.clone());
            Ok(format!("mpv set {name}={value} queued"))
        }
        "/cmd/exit" => {
            queue(Command::Exit);
            Ok("exit queued".into())
        }
        _ => Err("commands: /cmd/play /cmd/key /cmd/media /cmd/action /cmd/mpv /cmd/exit".into()),
    }
}

fn data_dir() -> Option<PathBuf> {
    DATA.lock().ok()?.clone()
}

/// From the setting (read when a video opens): applies now and is kept for
/// the next start.
pub fn set_enabled(on: bool) {
    if ENABLED.swap(on, Ordering::Relaxed) != on {
        eprintln!(
            "fluxa: log on local network {}",
            if on { "on" } else { "off" }
        );
    }
    if let Some(data) = data_dir() {
        let marker = data.join(MARKER);
        if on {
            let _ = std::fs::remove_file(marker);
        } else {
            let _ = std::fs::write(marker, b"off\n");
        }
    }
}

/// Serves `data`'s logs; a second call only moves the server to that folder.
pub fn start(data: &Path) {
    if let Ok(mut slot) = DATA.lock() {
        *slot = Some(data.to_path_buf());
    }
    if STARTED.load(Ordering::Relaxed) {
        return;
    }
    if data.join(MARKER).exists() {
        ENABLED.store(false, Ordering::Relaxed);
        eprintln!("fluxa: log on local network is off (setting)");
        return;
    }
    let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("fluxa: log server on port {PORT}: {error}");
            return;
        }
    };
    STARTED.store(true, Ordering::Relaxed);
    eprintln!("fluxa: log server on port {PORT} (http://<TV address>:{PORT}/)");
    let spawned = std::thread::Builder::new()
        .name("fluxa-lanlog".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let Some(data) = data_dir() else { continue };
                let _ = std::thread::Builder::new()
                    .name("fluxa-lanlog-req".into())
                    .spawn(move || serve(stream, &data));
            }
        });
    if let Err(error) = spawned {
        eprintln!("fluxa: log server thread: {error}");
    }
}

fn serve(mut stream: TcpStream, data: &Path) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        if reader.read_line(&mut line).is_err() {
            return;
        }
        // Headers are not needed; read them so the browser is not reset.
        let mut header = String::new();
        while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
            header.clear();
        }
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    if method != "GET" && method != "HEAD" {
        return respond(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            None,
            b"GET only\n",
            false,
        );
    }
    if !ENABLED.load(Ordering::Relaxed) {
        return respond(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            None,
            b"Log on local network is off (Fluxa Settings > Tizen).\n",
            method == "HEAD",
        );
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path.starts_with("/cmd/") {
        let (status, text) = match command(path, query) {
            Ok(text) => {
                eprintln!("fluxa: network command {text}");
                ("200 OK", text)
            }
            Err(text) => ("400 Bad Request", text),
        };
        return respond(
            &mut stream,
            status,
            "text/plain; charset=utf-8",
            None,
            format!("{text}\n").as_bytes(),
            method == "HEAD",
        );
    }
    let download = query
        .split('&')
        .any(|pair| pair == "download" || pair.starts_with("download="));
    let file = match path {
        "/" | "/index.html" => {
            return respond(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                None,
                index(data).as_bytes(),
                method == "HEAD",
            );
        }
        "/log.txt" => CURRENT,
        "/previous.txt" => PREVIOUS,
        _ => {
            return respond(
                &mut stream,
                "404 Not Found",
                "text/plain",
                None,
                b"not found\n",
                method == "HEAD",
            );
        }
    };
    let mut body = Vec::new();
    match std::fs::File::open(data.join(file)) {
        Ok(mut handle) => {
            let _ = handle.read_to_end(&mut body);
        }
        Err(_) => body.extend_from_slice(b"(no log for this session yet)\n"),
    }
    let name = if file == CURRENT {
        "fluxa-log.txt"
    } else {
        "fluxa-previous-log.txt"
    };
    let disposition = download.then(|| format!("attachment; filename=\"{name}\""));
    respond(
        &mut stream,
        "200 OK",
        "text/plain; charset=utf-8",
        disposition.as_deref(),
        &body,
        method == "HEAD",
    );
}

fn size_label(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => format!("{:.1} KB", meta.len() as f64 / 1024.0),
        Err(_) => "empty".into(),
    }
}

fn index(data: &Path) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
<title>Fluxa log</title><style>body{{font:16px system-ui,sans-serif;margin:2em;max-width:40em}}\
li{{margin:.6em 0}}a{{margin-right:1em}}</style></head><body><h1>Fluxa log</h1><ul>\
<li><b>Everything</b> (this session, {current}) <a href=\"/log.txt\">View</a><a href=\"/log.txt?download\">Download</a></li>\
<li><b>Previous session</b> ({previous}) <a href=\"/previous.txt\">View</a><a href=\"/previous.txt?download\">Download</a></li>\
</ul></body></html>\n",
        current = size_label(&data.join(CURRENT)),
        previous = size_label(&data.join(PREVIOUS)),
    )
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    kind: &str,
    disposition: Option<&str>,
    body: &[u8],
    head: bool,
) {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(disposition) = disposition {
        header.push_str(&format!("Content-Disposition: {disposition}\r\n"));
    }
    header.push_str("\r\n");
    let _ = stream.write_all(header.as_bytes());
    if !head {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}
