//! Model Context Protocol server over stdio (`rcadview --mcp`).
//!
//! Headless (the default) runs an in-process session that reads only below the
//! read roots and writes only below the write root. Bridge mode forwards every
//! tool to a desktop app started with `--control <port>`, over an authenticated
//! loopback connection, so an agent drives the window you are looking at.
use crate::automation::{self, Roots, Session};
use crate::control;
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use std::io::{BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

const DEFAULT_PROTOCOL: &str = "2025-06-18";

pub const USAGE: &str = "usage:
  rcadview --mcp [--headless] [--automation-read-root <dir>]... [--automation-write-root <dir>]
  rcadview --mcp --bridge 127.0.0.1:<port> [--control-token-file <file> | --control-token <hex>]";

#[derive(Debug, Default)]
pub struct Options {
    pub read: Vec<PathBuf>,
    pub write: Option<PathBuf>,
    pub bridge: Option<String>,
    pub token: Option<String>,
    pub token_file: Option<PathBuf>,
    pub headless: bool,
    pub help: bool,
}

/// Launch options. An `Err` is a usage error (exit code 2).
pub fn parse(args: &[String]) -> std::result::Result<Options, String> {
    let mut o = Options::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = || -> std::result::Result<String, String> {
            let v = match &inline {
                Some(v) => v.clone(),
                None => it.next().cloned().ok_or(format!("{flag} needs a value"))?,
            };
            if v.is_empty() {
                return Err(format!("{flag} needs a non-empty value"));
            }
            Ok(v)
        };
        match flag {
            "--headless" | "--help" | "-h" => {
                if inline.is_some() {
                    return Err(format!("{flag} takes no value"));
                }
                if flag == "--headless" {
                    o.headless = true;
                } else {
                    o.help = true;
                }
            }
            "--automation-read-root" => o.read.push(value()?.into()),
            "--automation-write-root" if o.write.is_some() => {
                return Err("--automation-write-root may be given once".into());
            }
            "--automation-write-root" => o.write = Some(value()?.into()),
            "--bridge" | "--control-token" | "--control-token-file"
                if (flag == "--bridge" && o.bridge.is_some())
                    || (flag == "--control-token" && o.token.is_some())
                    || (flag == "--control-token-file" && o.token_file.is_some()) =>
            {
                return Err(format!("{flag} may be given once"));
            }
            "--bridge" => o.bridge = Some(value()?),
            "--control-token" => o.token = Some(value()?),
            "--control-token-file" => o.token_file = Some(value()?.into()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if o.bridge.is_some() {
        if o.headless {
            return Err("--headless and --bridge cannot be combined".into());
        }
        if !o.read.is_empty() || o.write.is_some() {
            return Err(
                "in bridge mode the roots are set on the desktop app; drop the root flags".into(),
            );
        }
    } else if o.token.is_some() || o.token_file.is_some() {
        return Err("--control-token and --control-token-file need --bridge".into());
    }
    if o.token.is_some() && o.token_file.is_some() {
        return Err("use --control-token or --control-token-file, not both".into());
    }
    Ok(o)
}

fn read_token(file: impl Into<PathBuf>) -> Result<String> {
    let file = file.into();
    std::fs::read_to_string(&file)
        .with_context(|| format!("could not read the token file {}", file.display()))
}

fn bridge_token(o: &Options) -> Result<String> {
    let token = if let Some(t) = &o.token {
        t.clone()
    } else if let Some(f) = &o.token_file {
        read_token(f)?
    } else if let Ok(t) = std::env::var("RCAD_CONTROL_TOKEN") {
        t
    } else if let Some(f) = std::env::var_os("RCAD_CONTROL_TOKEN_FILE") {
        read_token(f)?
    } else {
        read_token(control::default_token_file())
            .context("no control token; pass --control-token-file, or start the app with --control so it writes its token file")?
    };
    let token = token.trim().to_owned();
    ensure!(
        control::valid(&token),
        "the control token must be 64 hex characters"
    );
    Ok(token)
}

pub fn run(o: Options) -> Result<()> {
    let mut backend = match &o.bridge {
        Some(addr) => Backend::Bridge(Bridge::new(addr, bridge_token(&o)?)?),
        None => Backend::Headless {
            session: Session::default(),
            roots: Roots::new(&o.read, o.write.as_deref())?,
        },
    };
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    while let Some(line) = control::read_line(&mut input, control::LINE_LIMIT)? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&mut backend, &msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(reply) = reply {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

enum Backend {
    Headless { session: Session, roots: Roots },
    Bridge(Bridge),
}

impl Backend {
    fn bridged(&self) -> bool {
        matches!(self, Backend::Bridge(_))
    }

    fn call(&mut self, name: &str, args: &Value) -> Value {
        match self {
            Backend::Headless { session, roots } => {
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    automation::call(&mut session.target(), roots, name, args)
                }));
                match done {
                    Ok(Ok(content)) => json!({"content": content}),
                    Ok(Err(e)) => automation::failure(format!("{e:#}")),
                    Err(_) => {
                        *session = Session::default();
                        automation::failure("RCAD Viewer could not process this request, so the document was closed.".into())
                    }
                }
            }
            Backend::Bridge(b) => b
                .request("tool.call", json!({"name": name, "arguments": args}))
                .unwrap_or_else(automation::failure),
        }
    }

    fn read_resource(&mut self, uri: &str) -> std::result::Result<Value, String> {
        match self {
            Backend::Headless { session, .. } => automation::read_resource(
                session.doc.as_ref(),
                &session.view,
                session.background,
                uri,
            )
            .map_err(|e| format!("{e:#}")),
            Backend::Bridge(b) => b.request("resource.read", json!({"uri": uri})),
        }
    }

    fn instructions(&self) -> String {
        let base = "Open a CAD file with doc_open, look at it with doc_inspect and render_preview, set it up with view_set, section_set, components_set, explode_set and layers_set, then write results with doc_export.";
        match self {
            Backend::Headless { roots, .. } => {
                format!("{base} Granted roots: {}", roots.describe())
            }
            Backend::Bridge(_) => format!(
                "{base} This session drives a running RCAD Viewer window; ui_inspect and ui_screenshot show its state."
            ),
        }
    }
}

/// Answer one message. Notifications and responses get no reply.
fn handle(backend: &mut Backend, msg: &Value) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => ok(
            id,
            json!({
                "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(DEFAULT_PROTOCOL),
                "capabilities": {"tools": {}, "resources": {}},
                "serverInfo": {"name": "rcad-viewer", "title": "RCAD Viewer", "version": env!("CARGO_PKG_VERSION")},
                "instructions": backend.instructions(),
            }),
        ),
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({"tools": automation::tools(backend.bridged())})),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            if let Err(message) = automation::validate(name, &args, backend.bridged()) {
                return Some(error(id, -32602, &message));
            }
            ok(id, backend.call(name, &args))
        }
        "resources/list" => ok(id, json!({"resources": automation::resources()})),
        "resources/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match backend.read_resource(uri) {
                Ok(result) => ok(id, result),
                Err(message) => error(id, -32002, &message),
            }
        }
        other => error(id, -32601, &format!("method not found: {other}")),
    })
}

/// Client side of the desktop control channel. Reconnects on the next call after a drop.
struct Bridge {
    addr: SocketAddr,
    token: String,
    conn: Option<(BufReader<TcpStream>, TcpStream)>,
    next: u64,
    /// How many connection attempts remain before it reports the connection as down.
    wait: u32,
}

impl Bridge {
    fn wait_remaining(&mut self) -> bool {
        if self.wait == 0 {
            return false;
        }
        self.wait -= 1;
        true
    }
}

impl Bridge {
    fn new(addr: &str, token: String) -> Result<Self> {
        let addr: SocketAddr = addr
            .parse()
            .map_err(|_| anyhow!("--bridge takes 127.0.0.1:<port>"))?;
        ensure!(
            addr.ip().is_loopback(),
            "--bridge only connects to a loopback address"
        );
        let mut bridge = Self {
            addr,
            token,
            conn: None,
            next: 0,
            wait: 20,
        };
        bridge.connect()?;
        Ok(bridge)
    }

    fn connect(&mut self) -> Result<()> {
        // Give a just-launched window a moment to bind its port, then fail with
        // a message that says what to do.
        let stream = loop {
            match TcpStream::connect_timeout(&self.addr, Duration::from_millis(250)) {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
                    ) && self.wait_remaining() =>
                {
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "nothing is listening on {}; start RCAD Viewer with --control {}",
                            self.addr,
                            self.addr.port()
                        )
                    });
                }
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(320)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        self.conn = Some((BufReader::new(stream.try_clone()?), stream));
        let token = self.token.clone();
        self.exchange("auth", json!({"token": token}))
            .map_err(|(_, e)| anyhow!("the app refused the connection: {e}"))?;
        Ok(())
    }

    /// One request. The flag in an error says the connection is broken.
    fn exchange(
        &mut self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (bool, String)> {
        self.next += 1;
        let id = self.next;
        let (input, out) = self
            .conn
            .as_mut()
            .ok_or((true, "not connected".to_owned()))?;
        let broken = |e: String| (true, e);
        writeln!(
            out,
            "{}",
            json!({"id": id, "method": method, "params": params})
        )
        .map_err(|e| broken(e.to_string()))?;
        out.flush().map_err(|e| broken(e.to_string()))?;
        let line = control::read_line(input, control::REPLY_LIMIT)
            .map_err(|e| broken(format!("{e:#}")))?
            .ok_or_else(|| broken("the app closed the connection".into()))?;
        let reply: Value = serde_json::from_str(&line).map_err(|e| broken(e.to_string()))?;
        if reply["id"] != json!(id) {
            return Err(broken("the reply did not match the request".into()));
        }
        if let Some(e) = reply.get("error") {
            return Err((false, e["message"].as_str().unwrap_or("error").to_owned()));
        }
        Ok(reply["result"].clone())
    }

    fn request(&mut self, method: &str, params: Value) -> std::result::Result<Value, String> {
        if self.conn.is_none() {
            self.connect().map_err(|e| format!("{e:#}"))?;
        }
        self.exchange(method, params).map_err(|(broken, message)| {
            if broken {
                self.conn = None;
            }
            message
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> std::result::Result<Options, String> {
        parse(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn rpc(b: &mut Backend, method: &str, params: Value) -> Value {
        handle(
            b,
            &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
        )
        .unwrap()
    }

    #[test]
    fn launch_options_follow_the_rules() {
        let o = args(&[
            "--headless",
            "--automation-read-root",
            "C:/a",
            "--automation-read-root=C:/b",
            "--automation-write-root",
            "C:/out",
        ])
        .unwrap();
        assert_eq!(o.read.len(), 2);
        assert!(o.write.is_some());
        assert!(args(&["--automation-write-root", "a", "--automation-write-root=a"]).is_err());
        assert!(args(&["--bridge", "127.0.0.1:7878", "--automation-read-root", "a"]).is_err());
        assert!(args(&["--bridge", "127.0.0.1:7878", "--headless"]).is_err());
        assert!(args(&["--control-token", "abc"]).is_err());
        assert!(
            args(&[
                "--bridge",
                "127.0.0.1:1",
                "--control-token",
                "a",
                "--control-token-file",
                "f"
            ])
            .is_err()
        );
        assert!(args(&["--headless=yes"]).is_err());
        assert!(args(&["--automation-read-root"]).is_err());
        assert!(args(&["--automation-read-root="]).is_err());
        assert!(args(&["stray"]).is_err());
        assert!(args(&["--bridge=127.0.0.1:7878", "--control-token-file", "f"]).is_ok());
    }

    #[test]
    fn handshake_roots_and_strict_calls() {
        let mut b = Backend::Headless {
            session: Session::default(),
            roots: Roots::default(),
        };
        let init = rpc(
            &mut b,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(init["result"]["capabilities"]["resources"].is_object());
        assert_eq!(
            rpc(&mut b, "tools/list", Value::Null)["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            12
        );
        let strict = rpc(
            &mut b,
            "tools/call",
            json!({"name": "doc_open", "arguments": {"path": "a.step", "nope": 1}}),
        );
        assert_eq!(strict["error"]["code"], -32602);
        assert!(
            strict["error"]["message"]
                .as_str()
                .unwrap()
                .contains("nope")
        );
        assert_eq!(
            rpc(&mut b, "tools/call", json!({"name": "ui_inspect"}))["error"]["code"],
            -32602
        );
        let denied = rpc(
            &mut b,
            "tools/call",
            json!({"name": "doc_open", "arguments": {"path": "samples/block.step"}}),
        );
        assert_eq!(
            denied["result"]["isError"], true,
            "no read root means no reads"
        );
        assert_eq!(
            rpc(&mut b, "resources/list", Value::Null)["result"]["resources"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let doc = rpc(&mut b, "resources/read", json!({"uri": "rcad://document"}));
        assert!(
            doc["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("null")
        );
        assert!(
            handle(
                &mut b,
                &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
            )
            .is_none()
        );
        assert_eq!(rpc(&mut b, "nope", Value::Null)["error"]["code"], -32601);
    }

    #[test]
    fn the_bridge_forwards_to_the_control_channel() {
        let token = "ab".repeat(32);
        let (rx, port) = control::start(0, token.clone(), || {}).unwrap();
        std::thread::spawn(move || {
            for req in rx {
                let reply = match req.method.as_str() {
                    "tool.call" => {
                        Ok(json!({"content": [{"type": "text", "text": req.params["name"]}]}))
                    }
                    _ => Err((-32601, "no".to_owned())),
                };
                req.reply.send(reply).ok();
            }
        });
        let addr = format!("127.0.0.1:{port}");
        assert!(Bridge::new(&addr, "cd".repeat(32)).is_err());
        assert!(Bridge::new("10.1.2.3:80", token.clone()).is_err());
        let mut b = Backend::Bridge(Bridge::new(&addr, token).unwrap());
        assert_eq!(
            rpc(&mut b, "tools/list", Value::Null)["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            14
        );
        let reply = rpc(
            &mut b,
            "tools/call",
            json!({"name": "ui_inspect", "arguments": {}}),
        );
        assert_eq!(reply["result"]["content"][0]["text"], "ui_inspect");
        assert_eq!(
            rpc(&mut b, "resources/read", json!({"uri": "rcad://document"}))["error"]["code"],
            -32002
        );
    }
}
