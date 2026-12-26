// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `shadow mcp`: an MCP server on stdio. Each tool runs the CLI with `--json`, so the
//! server never holds the database.

#![allow(clippy::disallowed_types, reason = "requests are JSON of any shape")]

mod client;
mod session;
mod tools;

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::engine::workspace::agent_name;
use crate::storage::models::Event;
use client::{Who, lock};
use session::Session;
use tools::Args;
pub use tools::Role;

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: u64 = 4 * 1024 * 1024;
/// exec and wait stop their own work at their timeout and reply; this is only a backstop.
const TOOL_GRACE: Duration = Duration::from_secs(15);

/// Run the MCP server on stdin and stdout until stdin closes.
pub fn serve(role: Role, agent: Option<String>, tags: Vec<String>) -> Result<()> {
    let agent = agent.context("shadow mcp needs --agent <name>")?;
    if let Some(bad) = tags.iter().chain([&agent]).find(|t| t.starts_with('-')) {
        bail!("'{bad}' cannot start with '-'");
    }
    let mut server = Server::new(Who {
        role,
        agent: agent_name(&agent)?,
        tags,
        exe: std::env::current_exe()?,
        root: std::env::current_dir()?,
        kids: Arc::default(),
    });
    let mut input = io::stdin().lock();
    while let Some(line) = read_line(&mut input)? {
        match line {
            Line::Full(line) => server.receive(&line),
            Line::TooLong => send_error(
                &Value::Null,
                &RpcError::new(RpcError::PARSE, "line over 4 MiB"),
            ),
        }
    }
    server.close();
    Ok(())
}

enum Line {
    Full(Vec<u8>),
    TooLong,
}

fn read_line(input: &mut impl BufRead) -> io::Result<Option<Line>> {
    let mut line = Vec::new();
    if input
        .by_ref()
        .take(MAX_LINE + 1)
        .read_until(b'\n', &mut line)?
        == 0
    {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') && line.len() as u64 > MAX_LINE {
        input.skip_until(b'\n')?;
        return Ok(Some(Line::TooLong));
    }
    Ok(Some(Line::Full(line)))
}

struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    const PARSE: i32 = -32700;
    const INVALID_REQUEST: i32 = -32600;
    const NO_METHOD: i32 = -32601;
    const INVALID_PARAMS: i32 = -32602;

    fn new(code: i32, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
        }
    }
}

fn send(message: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

fn send_result(id: &Value, result: Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn send_error(id: &Value, e: &RpcError) {
    send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}}));
}

/// A checked `tools/call` request.
struct ToolCall {
    name: String,
    args: Value,
    limit: Option<Duration>,
}

impl TryFrom<&Value> for ToolCall {
    type Error = RpcError;

    fn try_from(params: &Value) -> Result<Self, RpcError> {
        let args = &params["arguments"];
        let Some(name) = params["name"]
            .as_str()
            .filter(|_| args.is_null() || args.is_object())
        else {
            return Err(RpcError::new(RpcError::INVALID_PARAMS, "invalid params"));
        };
        let limit = Args(args)
            .timeout()
            .map_err(|e| RpcError::new(RpcError::INVALID_PARAMS, e))?;
        Ok(ToolCall {
            name: name.to_string(),
            args: args.clone(),
            limit: match name {
                "exec" | "wait" => limit.map(|t| t.saturating_add(TOOL_GRACE)),
                _ => limit,
            },
        })
    }
}

/// The calls running now, by request id, each with its stop flag.
type Calls = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

struct Server {
    who: Who,
    session: Arc<Mutex<Session>>,
    calls: Calls,
    /// Sends events, once the client is ready for them.
    follower: Option<Follower>,
}

impl Server {
    fn new(who: Who) -> Self {
        Server {
            session: Arc::new(Mutex::new(Session::new(who.clone()))),
            calls: Calls::default(),
            follower: None,
            who,
        }
    }

    fn receive(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        // from_slice also rejects invalid UTF-8 as a parse error
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return send_error(&Value::Null, &RpcError::new(RpcError::PARSE, "parse error"));
        };
        if !message.is_object() {
            let e = RpcError::new(RpcError::INVALID_REQUEST, "invalid request");
            return send_error(&Value::Null, &e);
        }
        let params = &message["params"];
        match message["method"].as_str() {
            Some("notifications/initialized") if self.follower.is_none() => {
                self.follower = Some(Follower::start(&self.who));
                return;
            }
            // The client gave up on a call: stop it the way its timer would.
            Some("notifications/cancelled") => {
                if let Some(stop) = lock(&self.calls).get(&params["requestId"].to_string()) {
                    stop.store(true, Ordering::SeqCst);
                }
                return;
            }
            _ => {}
        }
        let Some(id) = message.get("id") else {
            return;
        };
        if let Err(e) = self.answer(id, message["method"].as_str(), params) {
            send_error(id, &e);
        }
    }

    fn answer(&self, id: &Value, method: Option<&str>, params: &Value) -> Result<(), RpcError> {
        match method {
            Some("initialize") => send_result(id, initialize(params)),
            Some("ping") => send_result(id, json!({})),
            Some("tools/list") => send_result(id, json!({"tools": self.who.role.tools()})),
            Some("tools/call") => self.start(id, ToolCall::try_from(params)?),
            Some(other) => {
                let message = format!("method not found: {other}");
                return Err(RpcError::new(RpcError::NO_METHOD, message));
            }
            None => {
                let message = "invalid request: no method";
                return Err(RpcError::new(RpcError::INVALID_REQUEST, message));
            }
        }
        Ok(())
    }

    /// Run a tool on its own thread, so that ping and other requests still answer.
    fn start(&self, id: &Value, call: ToolCall) {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.calls).insert(id.to_string(), stop.clone());

        let (session, late) = (self.session.clone(), stop.clone());
        thread::spawn(move || {
            let mut session = lock(&session);
            // A call queued past its timer or its cancel must not start.
            session.who.kids.begin(late);
            let reply = session.call(&call.name, Args(&call.args));
            drop(session);
            let _ = tx.send(reply);
        });

        let (id, calls, kids) = (id.clone(), self.calls.clone(), self.who.kids.clone());
        thread::spawn(move || {
            let reply = wait_for(&rx, &stop, call.limit);
            lock(&calls).remove(&id.to_string());
            let reply = reply.unwrap_or_else(|| {
                kids.stop(&stop);
                Err("no result in time: the tool may still be running".into())
            });
            let is_error = reply.is_err();
            let text = reply.unwrap_or_else(|e| e);
            send_result(
                &id,
                json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
            );
        });
    }

    fn close(self) {
        if let Some(follower) = self.follower {
            follower.stop();
        }
        self.who.kids.close(Duration::from_secs(3));
    }
}

fn initialize(params: &Value) -> Value {
    let version = params["protocolVersion"]
        .as_str()
        .filter(|v| VERSIONS.contains(v))
        .unwrap_or(VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}, "logging": {}},
        "serverInfo": {"name": "shadow", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// The result of a call; none once it is stopped or past `limit`.
fn wait_for<T>(rx: &mpsc::Receiver<T>, stop: &AtomicBool, limit: Option<Duration>) -> Option<T> {
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return Some(result),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) || limit.is_some_and(|l| start.elapsed() >= l) {
                    return None;
                }
            }
        }
    }
}

/// Sends new events as `notifications/message`, from an `events --follow` child.
#[derive(Clone, Default)]
struct Follower {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
}

impl Follower {
    fn start(who: &Who) -> Self {
        let follower = Follower::default();
        let last = newest_event(who);
        let (who, this) = (who.clone(), follower.clone());
        thread::spawn(move || this.run(&who, last));
        follower
    }

    /// Follow from event `last`. When the child exits, another goes on from the last one seen.
    fn run(&self, who: &Who, mut last: u64) {
        while !self.stop.load(Ordering::SeqCst) {
            let spawned = who
                .events(Some(last))
                .arg("--follow")
                .set("exit-with", std::process::id())
                .command()
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = spawned {
                let output = child.stdout.take();
                *lock(&self.child) = Some(child);
                // The server may have stopped between the spawn and this store.
                if self.stop.load(Ordering::SeqCst) {
                    return self.kill();
                }
                let lines = output.into_iter().flat_map(|o| BufReader::new(o).lines());
                for line in lines.map_while(Result::ok) {
                    forward(&line, &mut last);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.kill();
    }

    fn kill(&self) {
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Send the event in `line` if it is newer than `last`.
fn forward(line: &str, last: &mut u64) {
    let Ok(event) = serde_json::from_str::<Event>(line) else {
        return;
    };
    if event.seq > *last {
        *last = event.seq;
        send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "info", "logger": "shadow", "data": event},
        }));
    }
}

/// The event number to follow from: the published one, else the newest (never all history).
fn newest_event(who: &Who) -> u64 {
    fs::read_to_string(who.root.join(".shadow").join("events.seq"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| {
            let events = who.events(None).run().stdout;
            events
                .lines()
                .filter_map(|l| Some(serde_json::from_str::<Event>(l).ok()?.seq))
                .max()
                .unwrap_or(0)
        })
}
