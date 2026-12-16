//! Loopback control channel for the desktop app (`--control <port>`).
//!
//! Newline-delimited JSON over TCP, bound to 127.0.0.1. A connection must first
//! send `{"id":..,"method":"auth","params":{"token":"<64 hex>"}}`; anything else
//! closes it. Requests then go to the window's thread, one at a time.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// Longest request line.
pub const LINE_LIMIT: u64 = 1 << 20;
/// Longest reply line.
pub const REPLY_LIMIT: u64 = 8 << 20;
const MAX_CONNECTIONS: usize = 16;

pub type Reply = std::result::Result<Value, (i64, String)>;

pub struct Request {
    pub method: String,
    pub params: Value,
    pub reply: Sender<Reply>,
}

pub fn default_token_file() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("rcadview")
        .join("control.token")
}

pub fn valid(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Read the token file, or create it with 256 random bits.
pub fn load_or_create_token(file: &Path) -> Result<String> {
    if let Ok(text) = std::fs::read_to_string(file) {
        let token = text.trim().to_owned();
        ensure!(
            valid(&token),
            "{} does not hold a 64-character hex token",
            file.display()
        );
        return Ok(token);
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| anyhow::anyhow!("no secure random source: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, &token).with_context(|| format!("could not write {}", file.display()))?;
    Ok(token)
}

/// One line, at most `limit` bytes. `None` at the end of the stream.
pub fn read_line(input: &mut impl BufRead, limit: u64) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let n = input.by_ref().take(limit + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    ensure!(n as u64 <= limit, "message is over the {limit}-byte limit");
    Ok(Some(String::from_utf8(buf)?.trim_end().to_owned()))
}

/// Listen on 127.0.0.1:`port` (0 picks one). Returns the request queue and the port.
pub fn start(
    port: u16,
    token: String,
    wake: impl Fn() + Send + Sync + 'static,
) -> Result<(Receiver<Request>, u16)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("could not listen on 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let (tx, rx) = channel();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
    let token = Arc::new(token);
    let live = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                if live.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    live.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let (tx, wake, token, live) =
                    (tx.clone(), wake.clone(), token.clone(), live.clone());
                std::thread::spawn(move || {
                    serve(stream, &token, &tx, &*wake).ok();
                    live.fetch_sub(1, Ordering::SeqCst);
                });
            }
        })?;
    Ok((rx, port))
}

fn serve(stream: TcpStream, token: &str, tx: &Sender<Request>, wake: &dyn Fn()) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(600)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut out = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    let mut authenticated = false;
    while let Some(line) = read_line(&mut input, LINE_LIMIT)? {
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                send(
                    &mut out,
                    json!({"id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}),
                )?;
                continue;
            }
        };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !authenticated {
            let given = msg
                .pointer("/params/token")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method == "auth" && same(given.as_bytes(), token.as_bytes()) {
                authenticated = true;
                send(
                    &mut out,
                    json!({"id": id, "result": {"authenticated": true}}),
                )?;
                continue;
            }
            send(
                &mut out,
                json!({"id": id, "error": {"code": -32001, "message": "authentication failed"}}),
            )?;
            return Ok(());
        }
        let (reply, answer) = channel();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        tx.send(Request {
            method: method.to_owned(),
            params,
            reply,
        })?;
        wake();
        let response = match answer.recv_timeout(Duration::from_secs(300)) {
            Ok(Ok(result)) => json!({"id": id, "result": result}),
            Ok(Err((code, message))) => {
                json!({"id": id, "error": {"code": code, "message": message}})
            }
            Err(_) => {
                json!({"id": id, "error": {"code": -32002, "message": "the app did not answer in time"}})
            }
        };
        send(&mut out, response)?;
    }
    Ok(())
}

fn send(out: &mut TcpStream, reply: Value) -> Result<()> {
    let mut line = reply.to_string();
    if line.len() as u64 > REPLY_LIMIT {
        line = json!({"id": reply["id"], "error": {"code": -32003, "message": "the reply is over 8 MiB; ask for a smaller max_side"}}).to_string();
    }
    writeln!(out, "{line}")?;
    out.flush()?;
    Ok(())
}

/// Compare without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("control.token");
        let first = load_or_create_token(&file).unwrap();
        assert!(valid(&first));
        assert_eq!(load_or_create_token(&file).unwrap(), first);
        std::fs::write(&file, "short").unwrap();
        assert!(load_or_create_token(&file).is_err());
    }

    #[test]
    fn requests_need_the_token_first() {
        let token = "ab".repeat(32);
        let (rx, port) = start(0, token.clone(), || {}).unwrap();
        std::thread::spawn(move || {
            for req in rx {
                req.reply.send(Ok(json!({"echo": req.method}))).ok();
            }
        });
        let talk = |lines: &[Value]| -> Vec<Value> {
            let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let mut out = stream.try_clone().unwrap();
            let mut input = BufReader::new(stream);
            lines
                .iter()
                .map_while(|l| {
                    writeln!(out, "{l}").ok()?;
                    read_line(&mut input, REPLY_LIMIT)
                        .ok()?
                        .map(|s| serde_json::from_str(&s).unwrap())
                })
                .collect()
        };
        let refused = talk(&[
            json!({"id": 1, "method": "ui.inspect"}),
            json!({"id": 2, "method": "ui.inspect"}),
        ]);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0]["error"]["code"], -32001);
        let wrong =
            talk(&[json!({"id": 1, "method": "auth", "params": {"token": "cd".repeat(32)}})]);
        assert_eq!(wrong[0]["error"]["code"], -32001);
        let ok = talk(&[
            json!({"id": 1, "method": "auth", "params": {"token": token}}),
            json!({"id": 2, "method": "ui.inspect"}),
        ]);
        assert_eq!(ok[1]["result"]["echo"], "ui.inspect");
        assert_eq!(ok[1]["id"], 2);
    }
}
