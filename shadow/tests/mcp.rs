// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests make their own files and read any answer"
)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_shadow");

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    assert!(cli(dir.path(), &["init"]).status.success());
    dir
}

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(root)
        .env_remove("SHADOW_CHIEF")
        .output()
        .unwrap()
}

fn cli_json(root: &Path, args: &[&str]) -> Value {
    let out = cli(root, args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A running `shadow mcp` session; its stdout is read on a thread so tests can time out.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(root: &Path, args: &[&str]) -> Mcp {
        let mut child = Command::new(BIN)
            .arg("mcp")
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin: Some(stdin),
            lines,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    /// Sends a request and returns its reply; other lines (notifications) are skipped.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .expect("a reply");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    }

    /// Calls a tool and returns its result: {content, isError}.
    fn tool(&mut self, name: &str, args: Value) -> Value {
        self.call("tools/call", json!({"name": name, "arguments": args}))["result"].clone()
    }

    fn handshake(&mut self) {
        let r = self.call("initialize", json!({"protocolVersion": "2025-03-26"}));
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        self.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    }

    fn tool_names(&mut self) -> Vec<String> {
        let r = self.call("tools/list", json!({}));
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        // Closing stdin lets the server stop its events child; kill only if it does not exit.
        self.stdin = None;
        let t = std::time::Instant::now();
        while self.child.try_wait().ok().flatten().is_none() && t.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn session(root: &Path, role: &str, agent: &str) -> Mcp {
    let mut m = Mcp::start(root, &[role, "--agent", agent]);
    m.handshake();
    m
}

fn text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn handshake_lists_only_the_tools_of_the_role() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let names = lead.tool_names();
    assert!(names.contains(&"merge".to_string()));
    assert!(!names.contains(&"claim".to_string()));
    assert!(!names.contains(&"assign_lead".to_string()));

    let mut worker = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    worker.handshake();
    let names = worker.tool_names();
    assert!(names.contains(&"claim".to_string()));
    assert!(!names.contains(&"merge".to_string()));

    let mut chief = Mcp::start(dir.path(), &["--chief", "--agent", "root"]);
    chief.handshake();
    assert!(chief.tool_names().contains(&"assign_lead".to_string()));
}

#[test]
fn bad_json_and_unknown_methods_get_errors() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.send_raw("{not json");
    let err = lead.lines.recv_timeout(Duration::from_secs(60)).unwrap();
    let v: Value = serde_json::from_str(&err).unwrap();
    assert_eq!(v["error"]["code"], -32700);
    let r = lead.call("nope/nothing", json!({}));
    assert_eq!(r["error"]["code"], -32601);
}

#[test]
fn a_worker_cannot_call_merge() {
    let dir = project();
    let mut worker = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    worker.handshake();
    let r = worker.tool("merge", json!({"workspaces": ["x"]}));
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("no tool 'merge'"));
}

#[test]
fn a_task_goes_from_lead_to_worker_to_reviewer_and_merges() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let made = lead.tool("new", json!({"name": "fix", "brief": "change a.txt"}));
    assert_eq!(made["isError"], false, "{}", text(&made));
    let status = lead.tool("status", json!({}));
    assert!(text(&status).contains("fix"));

    // The worker claims, edits the file in its path, runs a command and promotes.
    let mut worker = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    worker.handshake();
    let claimed = worker.tool("claim", json!({}));
    assert_eq!(claimed["isError"], false, "{}", text(&claimed));
    let path = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(Path::new(&path).join("a.txt"), "two\n").unwrap();
    let ran = worker.tool("exec", json!({"command": [BIN, "--version"]}));
    assert_eq!(ran["isError"], false, "{}", text(&ran));
    let body = text(&ran);
    assert!(body.starts_with("exec ok"), "{body}");
    let ran_json: Value = serde_json::from_str(body.split_once('\n').unwrap().1).unwrap();
    assert_eq!(ran_json["exit_code"], 0);
    let promoted = worker.tool("promote", json!({"summary": "a.txt now says two"}));
    assert_eq!(promoted["isError"], false, "{}", text(&promoted));

    // The reviewer reads the file and approves.
    let mut reviewer = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    reviewer.handshake();
    let rc = reviewer.tool("claim", json!({}));
    assert_eq!(rc["isError"], false, "{}", text(&rc));
    let read = reviewer.tool("read", json!({"path": "a.txt"}));
    assert!(text(&read).contains("two"), "{}", text(&read));
    let approved = reviewer.tool("approve", json!({"notes": "checked"}));
    assert_eq!(approved["isError"], false, "{}", text(&approved));

    // The lead merges the task.
    let merged = lead.tool("merge", json!({"workspaces": ["fix"]}));
    assert_eq!(merged["isError"], false, "{}", text(&merged));
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "two\n"
    );
}

#[test]
fn claim_takes_the_named_task() {
    let dir = project();
    new_task(dir.path(), "one", "", "boss");
    new_task(dir.path(), "two", "", "boss");
    let mut worker = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    worker.handshake();
    let claimed = worker.tool("claim", json!({"workspace": "two"}));
    assert!(text(&claimed).contains("claimed two"), "{}", text(&claimed));
}

#[test]
fn mcp_new_refuses_wrong_typed_reviews() {
    let dir = project();
    let root = dir.path();
    let r = session(root, "--lead", "boss").tool("new", json!({"name":"t","reviews":"2"}));
    if r["isError"] == json!(true) {
        return;
    }
    let rows: Value = serde_json::from_slice(&cli(root, &["status", "--json"]).stdout).unwrap();
    assert_eq!(rows[0]["reviews"], 2, "{r}");
}

#[test]
fn mcp_new_refuses_a_tag_string() {
    let dir = project();
    let root = dir.path();
    let r = session(root, "--lead", "boss").tool("new", json!({"name":"t","tags":"ui"}));
    if r["isError"] == json!(true) {
        return;
    }
    let rows: Value = serde_json::from_slice(&cli(root, &["status", "--json"]).stdout).unwrap();
    assert_eq!(rows[0]["tags"], json!(["ui"]), "{r}");
}

#[test]
fn mcp_claim_does_not_take_another_task_for_a_misspelled_argument() {
    let dir = project();
    let root = dir.path();
    assert!(cli(root, &["new", "old", "--task"]).status.success());
    assert!(cli(root, &["new", "wanted", "--task"]).status.success());
    let r = session(root, "--worker", "w1").tool("claim", json!({"name":"wanted"}));
    assert!(!text(&r).contains("claimed old"), "{}", text(&r));
}

#[test]
fn a_lead_is_notified_when_a_task_is_promoted() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    // A ping after the notification makes sure the server has started following events.
    let _ = lead.call("ping", json!({}));
    assert!(
        cli(
            dir.path(),
            &["new", "evt", "--task", "--owner", "w1", "--agent", "boss"]
        )
        .status
        .success()
    );
    assert!(
        cli(
            dir.path(),
            &["promote", "evt", "-m", "done", "--agent", "w1"]
        )
        .status
        .success()
    );
    let note = loop {
        let line = lead
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("a notification");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["method"] == "notifications/message" && v["params"]["data"]["workspace"] == "evt" {
            break v;
        }
    };
    assert_eq!(note["params"]["logger"], "shadow");
}
impl Mcp {
    fn send_bytes(&mut self, b: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(b).unwrap();
        stdin.flush().unwrap();
    }

    fn reply(&self, secs: u64) -> Option<Value> {
        let l = self.lines.recv_timeout(Duration::from_secs(secs)).ok()?;
        Some(serde_json::from_str(&l).expect("stdout line must be JSON"))
    }

    fn req(&mut self, id: u64, method: &str, params: Value) {
        self.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
    }
}

#[test]
fn invalid_utf8_line_does_not_kill_the_server() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_bytes(b"\xff\xfe{\n");
    thread::sleep(Duration::from_millis(500));
    assert!(
        m.child.try_wait().unwrap().is_none(),
        "server exited on invalid UTF-8"
    );
    let r = m.call("ping", json!({}));
    assert_eq!(r["result"], json!({}));
}

#[test]
fn a_batch_array_gets_a_reply() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw(r#"[{"jsonrpc":"2.0","id":7,"method":"ping"}]"#);
    let r = m
        .reply(5)
        .expect("no reply to a batch: it is silently dropped");
    assert!(r["error"]["code"] == -32600 || r.is_array(), "{r}");
}

#[test]
fn json_that_is_not_an_object_is_an_invalid_request() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw("5");
    let r = m.reply(5).expect("no -32600 for a bare number");
    assert_eq!(r["error"]["code"], -32600, "{r}");
}

#[test]
fn a_request_without_method_is_an_invalid_request() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw(r#"{"jsonrpc":"2.0","id":3}"#);
    let r = m.reply(5).unwrap();
    assert_eq!(r["error"]["code"], -32600, "got {r}");
}

#[test]
fn params_of_the_wrong_type_are_invalid_params() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":"nope"}"#);
    let r = m.reply(5).unwrap();
    assert_eq!(r["error"]["code"], -32602, "got {r}");
    m.send_raw(
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"status","arguments":[1]}}"#,
    );
    let r = m.reply(5).unwrap();
    assert!(
        r["error"]["code"] == -32602 || r["result"].is_object(),
        "{r}"
    );
}

#[test]
fn deep_nesting_and_odd_ids_keep_the_server_alive() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw(&format!("{}{}", "[".repeat(100_000), "]".repeat(100_000)));
    let r = m.reply(10).expect("a parse error for deep nesting");
    assert_eq!(r["error"]["code"], -32700);
    m.send_raw(r#"{"jsonrpc":"2.0","id":{"a":1},"method":"ping"}"#);
    let r = m.reply(5).unwrap();
    assert!(r.get("error").is_some() || r["result"].is_object(), "{r}");
    let r = m.call("ping", json!({}));
    assert_eq!(r["result"], json!({}));
}

#[test]
fn tools_of_other_roles_are_unreachable_by_name_tricks() {
    let dir = project();
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    for n in [
        "Merge",
        "MERGE",
        " merge",
        "merge ",
        "merge\0",
        "\u{ff4d}erge",
        "m\u{435}rge",
        "assign_lead",
        "drop",
        "undo",
        "approve",
        "read",
    ] {
        let r = w.tool(
            n,
            json!({"workspaces": ["x"], "workspace": "x", "approved": true}),
        );
        assert_eq!(r["isError"], true, "{n:?}");
        assert!(text(&r).contains("no tool"), "{n:?}: {}", text(&r));
    }
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    for n in ["assign_lead", "claim", "approve", "exec"] {
        let r = lead.tool(n, json!({}));
        assert_eq!(r["isError"], true, "{n}");
        assert!(text(&r).contains("no tool"), "{n}");
    }
}

fn new_task(dir: &Path, name: &str, owner: &str, by: &str) {
    let mut a = vec!["new", name, "--task", "--agent", by];
    if !owner.is_empty() {
        a.extend(["--owner", owner]);
    }
    let out = cli(dir, &a);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_lead_cannot_smuggle_chief_through_merge_names() {
    let dir = project();
    new_task(dir.path(), "t", "w1", "other");
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let plain = lead.tool("merge", json!({"workspaces": ["t"], "force": true}));
    assert_eq!(plain["isError"], true, "baseline: {}", text(&plain));
    let mut bad = Vec::new();
    for (i, extra) in [
        vec!["--chief"],
        vec!["--agent=other"],
        vec!["--agent", "other"],
    ]
    .into_iter()
    .enumerate()
    {
        let n = format!("s{i}");
        new_task(dir.path(), &n, "w1", "other");
        let mut ws = vec![n.as_str()];
        ws.extend(extra.clone());
        let r = lead.tool("merge", json!({"workspaces": ws, "force": true}));
        if r["isError"] == false {
            bad.push(format!("{extra:?}"));
        }
    }
    assert!(bad.is_empty(), "smuggled flags accepted: {bad:?}");
}

#[test]
fn flag_like_values_stay_values() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let r = lead.tool("new", json!({"name": "--chief"}));
    assert_eq!(r["isError"], true, "{}", text(&r));
    new_task(dir.path(), "ok", "w1", "boss");
    let r = lead.tool(
        "resolve",
        json!({"workspace": "ok", "path": "--chief", "take": "project"}),
    );
    assert_eq!(r["isError"], true, "{}", text(&r));
    // other lead's task: positional path of drop/sync/diff/demote must not turn into --chief
    new_task(dir.path(), "t", "w1", "other");
    let r = lead.tool("drop", json!({"workspace": "t"}));
    assert_eq!(r["isError"], true, "drop: {}", text(&r));
}

#[test]
fn exec_needs_a_claimed_task_and_stays_in_it() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    let r = w.tool("exec", json!({"command": [BIN, "--version"]}));
    assert_eq!(r["isError"], true, "exec before claim must fail");
    let c = w.tool("claim", json!({}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    new_task(dir.path(), "theirs", "w2", "boss");
    let r = w.tool("switch", json!({"workspace": "theirs"}));
    assert_eq!(r["isError"], true, "{}", text(&r));
    let r = w.tool("switch", json!({"workspace": "--chief"}));
    assert_eq!(r["isError"], true);
}

#[test]
fn worker_commit_then_restore_works() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    let path = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    let file = Path::new(&path).join("a.txt");
    fs::write(&file, "two\n").unwrap();
    let c = w.tool("commit", json!({"message": "two"}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    let id = serde_json::from_str::<Value>(text(&c).split_once('\n').unwrap().1).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(&file, "three\n").unwrap();
    let r = w.tool("restore", json!({"checkpoint": id}));
    assert_eq!(r["isError"], false, "{}", text(&r));
    assert_eq!(fs::read_to_string(&file).unwrap(), "two\n");
}

#[test]
fn restore_checkpoint_cannot_carry_flags() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    w.tool("claim", json!({}));
    let r = w.tool("restore", json!({"checkpoint": "--chief"}));
    assert_eq!(r["isError"], true, "{}", text(&r));
}

#[test]
fn reviewer_read_rejects_escapes() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    assert!(
        cli(dir.path(), &["promote", "fix", "-m", "x", "--agent", "w1"])
            .status
            .success()
    );
    let mut r = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    r.handshake();
    let c = r.tool("claim", json!({}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    for p in [
        "../a.txt",
        "/etc/passwd",
        "C:\\Windows\\win.ini",
        "a.txt/../../x",
        "..",
    ] {
        let x = r.tool("read", json!({"path": p}));
        assert_eq!(x["isError"], true, "{p}: {}", text(&x));
    }
}

#[cfg(unix)]
#[test]
fn reviewer_read_does_not_follow_a_link_out_of_the_workspace() {
    let dir = project();
    let secret = tempfile::tempdir().unwrap();
    fs::write(secret.path().join("s.txt"), "TOPSECRET").unwrap();
    new_task(dir.path(), "fix", "", "boss");
    let p = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    std::os::unix::fs::symlink(secret.path().join("s.txt"), Path::new(&p).join("link")).unwrap();
    assert!(
        cli(dir.path(), &["promote", "fix", "-m", "x", "--agent", "w1"])
            .status
            .success()
    );
    let mut r = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    r.handshake();
    r.tool("claim", json!({}));
    let x = r.tool("read", json!({"path": "link"}));
    assert!(
        !text(&x).contains("TOPSECRET"),
        "read followed a link out of the workspace"
    );
}

#[test]
fn the_server_exits_when_stdin_closes() {
    let dir = project();
    let mut child = Command::new(BIN)
        .args(["mcp", "--lead", "--agent", "boss"])
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    thread::sleep(Duration::from_secs(2));
    drop(stdin);
    let t = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            panic!("server still running after stdin closed");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn one_event_is_notified_once_even_if_initialized_is_sent_twice() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    lead.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let _ = lead.call("ping", json!({}));
    new_task(dir.path(), "evt", "w1", "boss");
    let mut seqs = Vec::new();
    let end = std::time::Instant::now() + Duration::from_secs(6);
    while std::time::Instant::now() < end {
        if let Some(v) = lead
            .reply(1)
            .filter(|v| v["method"] == "notifications/message")
        {
            seqs.push(v["params"]["data"]["seq"].as_u64().unwrap());
        }
    }
    assert!(!seqs.is_empty(), "no notification");
    let mut u = seqs.clone();
    u.sort();
    u.dedup();
    assert_eq!(u.len(), seqs.len(), "duplicates: {seqs:?}");
}

#[test]
fn unknown_notifications_get_no_reply() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.send_raw(r#"{"jsonrpc":"2.0","method":"notifications/whatever"}"#);
    let r = m.call("ping", json!({}));
    assert_eq!(r["result"], json!({}));
    assert!(m.reply(1).is_none(), "extra output on stdout");
}

#[test]
fn a_big_exec_result_is_bounded() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    w.tool("claim", json!({}));
    let r = w.tool(
        "exec",
        json!({"command": ["sh", "-c", "head -c 5000000 /dev/zero | tr '\\0' a"]}),
    );
    let n = text(&r).len();
    assert!(n < 32 * 1024, "tool result is {n} bytes: no cap");
}

#[test]
fn diff_returns_the_text_of_the_change() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    w.tool("claim", json!({}));
    let path = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(Path::new(&path).join("a.txt"), "two\n").unwrap();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let d = lead.tool("diff", json!({"workspace": "fix"}));
    assert_eq!(d["isError"], false, "{}", text(&d));
    assert!(text(&d).contains("a.txt (modified)"), "{}", text(&d));
}

#[test]
fn a_reviewer_sees_the_task_diff() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    let path = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(Path::new(&path).join("a.txt"), "two\n").unwrap();
    assert_eq!(
        w.tool("promote", json!({"summary": "two"}))["isError"],
        false
    );
    let mut r = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    r.handshake();
    let rc = r.tool("claim", json!({}));
    assert_eq!(rc["isError"], false, "{}", text(&rc));
    assert!(text(&rc).contains("a.txt"), "{}", text(&rc));
    let d = r.tool("diff", json!({}));
    assert_eq!(d["isError"], false, "{}", text(&d));
    assert!(text(&d).contains("a.txt (modified)"), "{}", text(&d));
}

#[test]
fn a_long_diff_is_cut_at_30_kb() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    w.tool("claim", json!({}));
    let path = cli_json(dir.path(), &["path", "fix", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(Path::new(&path).join("a.txt"), "x\n".repeat(40_000)).unwrap();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let d = text(&lead.tool("diff", json!({"workspace": "fix"})));
    assert!(d.contains("...truncated, "), "no truncation line");
    assert!(d.len() < 31 * 1024, "diff is {} bytes", d.len());
}

#[test]
fn ping_answers_while_a_wait_is_running() {
    let dir = project();
    new_task(dir.path(), "fix", "w1", "boss");
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let call = json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
        "params": {"name": "wait", "arguments": {"workspaces": ["fix"], "timeout": "5"}}});
    lead.send_raw(&call.to_string());
    let t = std::time::Instant::now();
    lead.call("ping", json!({}));
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "ping waited for the wait"
    );
}
#[cfg(windows)]
fn ps(script: &str) -> String {
    let o = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Process ids whose parent is `pid` (Windows).
#[cfg(windows)]
fn children(pid: u32) -> Vec<u32> {
    ps(&format!(
        "Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' | ForEach-Object {{ $_.ProcessId }}"
    ))
    .lines()
    .filter_map(|l| l.trim().parse().ok())
    .collect()
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    let o = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).contains(&pid.to_string())
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F", "/T"])
        .output();
}

#[cfg(windows)]
fn follower_of(pid: u32) -> u32 {
    for _ in 0..40 {
        if let Some(c) = children(pid).first() {
            return *c;
        }
        thread::sleep(Duration::from_millis(250));
    }
    panic!("no events child under the server");
}

fn task_in_review(dir: &Path, name: &str, files: &[(&str, &str)]) {
    assert!(
        cli(
            dir,
            &[
                "new", name, "--task", "--owner", "w1", "--agent", "boss", "--brief", "b"
            ]
        )
        .status
        .success()
    );
    let path = cli_json(dir, &["path", name, "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    for (f, c) in files {
        fs::write(Path::new(&path).join(f), c).unwrap();
    }
    let o = cli(dir, &["promote", name, "-m", "done", "--agent", "w1"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[cfg(windows)]
#[test]
fn killed_server_leaves_no_events_child() {
    let dir = project();
    let mut m = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    m.handshake();
    let _ = m.call("ping", json!({}));
    let pid = m.child.id();
    let f = follower_of(pid);
    m.child.kill().unwrap();
    let _ = m.child.wait();
    let t = std::time::Instant::now();
    while alive(f) && t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(200));
    }
    let still = alive(f);
    if still {
        kill_pid(f);
    }
    assert!(
        !still,
        "events --follow child {f} outlived the killed server"
    );
}

#[test]
fn lead_demote_carries_the_findings() {
    let dir = project();
    task_in_review(dir.path(), "d1", &[("a.txt", "two\n")]);
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let r = lead.tool(
        "demote",
        json!({"workspace": "d1", "findings": "fix the typo"}),
    );
    assert_eq!(r["isError"], false, "{}", text(&r));
    let t = cli_json(dir.path(), &["task", "d1", "--json", "--agent", "boss"]);
    assert!(t.to_string().contains("fix the typo"), "{t}");
}

#[test]
fn odd_values_reach_the_cli_as_values() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let vals = [
        "--chief",
        "--x=y",
        "\u{2212}x",
        "\u{2014}x",
        "a b",
        "line1\nline2",
        "a=b",
    ];
    for (i, v) in vals.iter().enumerate() {
        let n = format!("t{i}");
        let r = lead.tool("new", json!({"name": n, "brief": v, "owner": "w1"}));
        assert_eq!(r["isError"], false, "brief {v:?}: {}", text(&r));
        let t = cli_json(dir.path(), &["task", &n, "--json", "--agent", "boss"]);
        assert_eq!(t["brief"], *v, "brief {v:?} changed: {t}");
    }
    for (i, v) in ["\u{2212}x", "\u{2014}y", "a=b", "a b"].iter().enumerate() {
        let r = lead.tool("new", json!({"name": v, "owner": "w1"}));
        let ok = r["isError"] == false;
        let msg = text(&r);
        assert!(
            ok || !msg.contains("unexpected argument"),
            "name #{i} {v:?} became a flag: {msg}"
        );
    }
    let r = lead.tool("new", json!({"name": "e1", "brief": "", "owner": ""}));
    assert_eq!(r["isError"], false, "empty strings: {}", text(&r));
}

#[test]
fn reviewer_can_read_a_file_that_starts_with_a_dash() {
    let dir = project();
    task_in_review(dir.path(), "dash", &[("-notes.txt", "hello\n")]);
    let mut rv = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    rv.handshake();
    let c = rv.tool("claim", json!({}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    let r = rv.tool("read", json!({"path": "-notes.txt"}));
    assert_eq!(r["isError"], false, "legit file refused: {}", text(&r));
}

#[test]
fn two_calls_at_once_get_their_own_replies() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    lead.req(
        101,
        "tools/call",
        json!({"name": "status", "arguments": {}}),
    );
    lead.req(
        102,
        "tools/call",
        json!({"name": "task", "arguments": {"workspace": "nope"}}),
    );
    lead.req(103, "ping", json!({}));
    let mut got = std::collections::BTreeMap::new();
    while got.len() < 3 {
        let v = lead.reply(30).expect("a reply");
        if let Some(id) = v["id"].as_u64() {
            assert!(got.insert(id, v).is_none(), "second reply for id {id}");
        }
    }
    assert_eq!(got[&101]["result"]["isError"], false);
    assert_eq!(got[&102]["result"]["isError"], true);
    assert_eq!(got[&103]["result"], json!({}));
}

#[test]
fn a_huge_timeout_does_not_kill_the_server() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    lead.req(
        5,
        "tools/call",
        json!({"name": "status", "arguments": {"timeout": "18446744073709551615h"}}),
    );
    lead.req(
        6,
        "tools/call",
        json!({"name": "wait", "arguments": {"timeout": "18446744073709551615s"}}),
    );
    for _ in 0..2 {
        let r = lead.reply(20);
        assert!(r.is_some(), "no reply: the server died on timeout overflow");
    }
    assert!(lead.child.try_wait().unwrap().is_none(), "server exited");
}

#[test]
fn a_zero_timeout_is_refused_with_a_clear_error() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let r = lead.call(
        "tools/call",
        json!({"name": "status", "arguments": {"timeout": "0"}}),
    );
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("'0'"),
        "{r}"
    );
}

#[cfg(windows)]
#[test]
fn a_timed_out_tool_writes_one_reply_only() {
    let dir = project();
    task_in_review(dir.path(), "p1", &[]);
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    assert!(
        cli(
            dir.path(),
            &["new", "wk", "--task", "--owner", "w2", "--agent", "boss"]
        )
        .status
        .success()
    );
    lead.req(
        9,
        "tools/call",
        json!({"name": "wait", "arguments": {"workspaces": ["wk"], "state": "review", "timeout": "2s"}}),
    );
    let mut n = 0;
    while let Some(v) = lead.reply(8) {
        if v["id"] == 9 {
            n += 1;
        }
    }
    assert_eq!(n, 1, "expected exactly one reply for id 9");
}

#[cfg(windows)]
#[test]
fn stdin_closing_during_a_tool_stops_the_server_and_its_children() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    let c = w.tool("claim", json!({}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    w.req(
        20,
        "tools/call",
        json!({"name": "exec", "arguments": {"command": ["ping", "-n", "40", "127.0.0.1"]}}),
    );
    let pid = w.child.id();
    let mut kids = vec![];
    for _ in 0..40 {
        kids = children(pid);
        if kids.len() >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    w.stdin = None;
    let t = std::time::Instant::now();
    while w.child.try_wait().ok().flatten().is_none() && t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(100));
    }
    let exited = w.child.try_wait().ok().flatten().is_some();
    thread::sleep(Duration::from_secs(2));
    let left: Vec<u32> = kids.iter().copied().filter(|k| alive(*k)).collect();
    for k in &left {
        kill_pid(*k);
    }
    assert!(exited, "server did not exit when stdin closed");
    assert!(left.is_empty(), "children left running: {left:?}");
}

#[test]
fn pings_answer_while_a_wait_runs() {
    let dir = project();
    assert!(
        cli(
            dir.path(),
            &["new", "wk", "--task", "--owner", "w2", "--agent", "boss"]
        )
        .status
        .success()
    );
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    lead.req(
        1000,
        "tools/call",
        json!({"name": "wait", "arguments": {"workspaces": ["wk"], "state": "review", "timeout": "4s"}}),
    );
    for i in 0..100 {
        lead.req(i + 1, "ping", json!({}));
    }
    let (mut pings, mut waited) = (0, false);
    while !waited {
        let v = lead.reply(30).expect("a reply");
        match v["id"].as_u64() {
            Some(1000) => waited = true,
            Some(_) => pings += 1,
            None => {}
        }
    }
    assert_eq!(pings, 100, "pings answered before the wait ended");
}

#[test]
fn path_filter_is_not_fooled_by_file_content() {
    let dir = project();
    // A line of a.txt that looks like a diff header must not switch the filter.
    fs::write(dir.path().join("a.txt"), "one\nzzz\nend\n").unwrap();
    assert!(
        cli(
            dir.path(),
            &[
                "new", "df", "--task", "--owner", "w1", "--agent", "boss", "--brief", "b"
            ]
        )
        .status
        .success()
    );
    let path = cli_json(dir.path(), &["path", "df", "--json"])["path"]
        .as_str()
        .unwrap()
        .to_string();
    fs::write(
        Path::new(&path).join("a.txt"),
        "one\nx (added)\nKEEPME\nend\n",
    )
    .unwrap();
    fs::write(Path::new(&path).join("b.txt"), "line\nsecret\n").unwrap();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let all = text(&lead.tool("diff", json!({"workspace": "df"})));
    assert!(all.contains("KEEPME"), "{all}");
    let r = text(&lead.tool("diff", json!({"workspace": "df", "path": "a.txt"})));
    assert!(
        r.contains("KEEPME"),
        "filtered diff lost a line of a.txt: {r}"
    );
    let r = text(&lead.tool("diff", json!({"workspace": "df", "path": "b.txt"})));
    assert!(!r.contains("KEEPME"), "{r}");
}

#[cfg(windows)]
#[test]
fn big_utf8_output_is_cut_on_a_character() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    let c = w.tool("claim", json!({}));
    assert_eq!(c["isError"], false, "{}", text(&c));
    for ch in ["\u{e9}", "\u{20ac}", "\u{1f600}"] {
        for pad in ["", "a", "ab", "abc"] {
            let script = format!(
                "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Write-Output ('{pad}' + ('{ch}'*30000))"
            );
            let r = w.tool(
                "exec",
                json!({"command": ["powershell", "-NoProfile", "-Command", script]}),
            );
            let t = text(&r);
            assert!(t.len() < 40_000, "not capped: {}", t.len());
            assert!(
                !t.contains('\u{fffd}'),
                "broken char for {ch:?} pad {pad:?}"
            );
        }
    }
}

#[cfg(windows)]
#[test]
fn notifications_survive_a_follower_restart_without_gaps_or_repeats() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let _ = lead.call("ping", json!({}));
    let mk = |n: &str| {
        assert!(
            cli(
                dir.path(),
                &["new", n, "--task", "--owner", "w1", "--agent", "boss"]
            )
            .status
            .success()
        );
    };
    mk("n1");
    mk("n2");
    thread::sleep(Duration::from_secs(2));
    let f = follower_of(lead.child.id());
    kill_pid(f);
    mk("n3");
    mk("n4");
    thread::sleep(Duration::from_secs(5));
    mk("n5");
    thread::sleep(Duration::from_secs(3));
    let mut seen = vec![];
    while let Some(v) = lead.reply(2) {
        if v["method"] == "notifications/message" {
            seen.push(v["params"]["data"]["seq"].as_u64().unwrap());
        }
    }
    let out = cli(
        dir.path(),
        &["events", "--leader", "boss", "--json", "--since=0"],
    );
    let want: Vec<u64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok()?["seq"].as_u64())
        .collect();
    assert_eq!(seen, want, "notified seqs differ from the event log");
}

#[test]
fn a_list_with_a_non_string_item_is_refused() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    let r = w.tool("exec", json!({"command": ["echo", 5]}));
    assert_eq!(r["isError"], true, "{}", text(&r));
    assert!(
        text(&r).contains("'command' must be a list of strings"),
        "{}",
        text(&r)
    );
}

#[cfg(windows)]
#[test]
fn a_timed_out_exec_leaves_no_command_running() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    // A count no other command uses, so the ping is found by its command line, not by timing.
    w.req(
        30,
        "tools/call",
        json!({"name": "exec", "arguments": {"command": ["ping", "-n", "613", "127.0.0.1"], "timeout": "5s"}}),
    );
    let r = loop {
        let r = w.reply(120).expect("a reply");
        if r["id"] == 30 {
            break r["result"].clone();
        }
    };
    assert!(text(&r).contains("\"timed_out\":true"), "{}", text(&r));
    let mine = || -> Vec<u32> {
        ps("Get-CimInstance Win32_Process -Filter \"Name='PING.EXE' AND CommandLine LIKE '%-n 613 %'\" | ForEach-Object { $_.ProcessId }")
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    };
    let t = std::time::Instant::now();
    let mut left = mine();
    while !left.is_empty() && t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(200));
        left = mine();
    }
    for k in &left {
        kill_pid(*k);
    }
    assert!(
        left.is_empty(),
        "command still running after the timeout: {left:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_timed_out_exec_leaves_no_command_running() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    w.req(
        30,
        "tools/call",
        json!({"name": "exec", "arguments": {"command": ["sleep", "60"], "timeout": "2s"}}),
    );
    while w.reply(30).expect("a reply")["id"] != 30 {}
    // The command is stopped by its own timeout, so no sleep may be left behind.
    let left = || {
        Command::new("pgrep")
            .args(["-f", "^sleep 60$"])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let t = std::time::Instant::now();
    while left() && t.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(200));
    }
    assert!(!left(), "sleep 60 is still running after the timeout");
}

/// The task name in a claim or next result ("claimed NAME (role)").
fn claimed(r: &Value) -> String {
    assert_eq!(r["isError"], false, "{}", text(r));
    let line = text(r)
        .lines()
        .find(|l| l.starts_with("claimed "))
        .unwrap()
        .to_string();
    line.split_whitespace().nth(1).unwrap().to_string()
}

#[test]
fn next_resumes_the_held_task_after_a_restart() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(claimed(&w.tool("next", json!({}))), "fix");
    drop(w);
    let mut again = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    again.handshake();
    let n = again.tool("next", json!({}));
    assert_eq!(n["isError"], false, "{}", text(&n));
    assert!(text(&n).contains("current fix"), "{}", text(&n));
}

#[test]
fn finished_work_is_not_handed_out_again() {
    let dir = project();
    for t in ["a", "b", "c", "d"] {
        new_task(dir.path(), t, "", "boss");
    }
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    let a = claimed(&w.tool("next", json!({})));
    assert_eq!(
        w.tool("promote", json!({"summary": "done"}))["isError"],
        false
    );
    let b = claimed(&w.tool("next", json!({})));
    assert_ne!(a, b);
    assert_eq!(w.tool("fail", json!({"reason": "no"}))["isError"], false);
    let x = claimed(&w.tool("next", json!({})));
    assert!(x != a && x != b, "{x} was handed out again");

    let mut r = Mcp::start(dir.path(), &["--reviewer", "--agent", "r1"]);
    r.handshake();
    assert_eq!(claimed(&r.tool("claim", json!({}))), a);
    assert_eq!(r.tool("approve", json!({"notes": "ok"}))["isError"], false);
    let none = r.tool("next", json!({}));
    assert_eq!(none["isError"], true, "{}", text(&none));

    assert_eq!(
        w.tool("promote", json!({"summary": "done"}))["isError"],
        false
    );
    assert_eq!(claimed(&r.tool("next", json!({}))), x);
    assert_eq!(
        r.tool("demote", json!({"findings": "redo"}))["isError"],
        false
    );
    let none = r.tool("next", json!({}));
    assert_eq!(none["isError"], true, "{}", text(&none));
}

#[test]
fn new_tasks_creates_nothing_when_one_item_is_bad() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let r = lead.tool(
        "new_tasks",
        json!({"tasks": [{"name": "good"}, {"name": "-x"}]}),
    );
    assert_eq!(r["isError"], true, "{}", text(&r));
    let t = lead.tool("task", json!({"workspace": "good"}));
    assert_eq!(t["isError"], true, "{}", text(&t));
}

#[test]
fn a_cancelled_wait_stops_and_frees_the_session() {
    let dir = project();
    new_task(dir.path(), "fix", "", "boss");
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    // No timeout: the wait runs for its own 5 minutes unless the cancel stops it.
    lead.req(
        50,
        "tools/call",
        json!({"name": "wait", "arguments": {"workspaces": ["fix"], "state": "review"}}),
    );
    thread::sleep(Duration::from_millis(500));
    lead.send_raw(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 50}})
            .to_string(),
    );
    let t = std::time::Instant::now();
    let s = lead.call("tools/call", json!({"name": "status", "arguments": {}}));
    assert_eq!(s["result"]["isError"], false, "{s}");
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "status waited {:?} behind the cancelled wait",
        t.elapsed()
    );
}

/// A 6 s exec with a `task` call queued behind it, which `stop_queued` then gives up on.
fn exec_survives_a_stopped_queued_call(task_args: Value, stop_queued: impl FnOnce(&mut Mcp)) {
    let dir = project();
    new_task(dir.path(), "wk", "", "boss");
    let mut w = Mcp::start(dir.path(), &["--worker", "--agent", "w1"]);
    w.handshake();
    assert_eq!(w.tool("claim", json!({}))["isError"], false);
    let command = match cfg!(windows) {
        true => json!(["ping", "-n", "7", "127.0.0.1"]),
        false => json!(["sleep", "6"]),
    };
    w.req(
        60,
        "tools/call",
        json!({"name": "exec", "arguments": {"command": command}}),
    );
    thread::sleep(Duration::from_millis(500));
    w.req(
        61,
        "tools/call",
        json!({"name": "task", "arguments": task_args}),
    );
    stop_queued(&mut w);
    let next = || loop {
        let r = w.reply(60).expect("a reply");
        if r["id"] == 60 || r["id"] == 61 {
            break r;
        }
    };
    let queued = next();
    assert_eq!(queued["id"], 61, "{queued}");
    assert_eq!(queued["result"]["isError"], true, "{queued}");
    let exec = next();
    assert_eq!(exec["id"], 60, "{exec}");
    assert_eq!(exec["result"]["isError"], false, "{exec}");
}

#[test]
fn a_queued_call_that_times_out_leaves_the_running_one_alone() {
    exec_survives_a_stopped_queued_call(json!({"timeout": "1"}), |_| {});
}

#[test]
fn a_queued_call_that_is_cancelled_leaves_the_running_one_alone() {
    exec_survives_a_stopped_queued_call(json!({}), |w| {
        w.send_raw(
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 61}})
                .to_string(),
        );
    });
}

/// A timeout must stop its command even where no `kill` program exists on PATH.
#[cfg(unix)]
#[test]
fn a_timeout_stops_the_command_without_a_kill_program() {
    let dir = project();
    assert!(
        cli(dir.path(), &["new", "wk", "--task", "--agent", "boss"])
            .status
            .success()
    );
    let started = std::time::Instant::now();
    let _ = Command::new(BIN)
        .args(["exec", "wk", "--timeout=2s", "--", "/bin/sleep", "60"])
        .current_dir(dir.path())
        .env("PATH", "")
        .env_remove("SHADOW_CHIEF")
        .output()
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the timeout did not stop the command: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_task_reply_with_a_big_brief_is_bounded() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    // Quotes take two bytes each in the JSON reply, so the reply is over the cap.
    let brief = "\"".repeat(16000);
    let made = lead.tool("new", json!({"name": "big", "brief": brief}));
    assert_eq!(made["isError"], false, "{}", text(&made));
    let t = text(&lead.tool("task", json!({"workspace": "big"})));
    assert!(t.contains("...truncated, "), "no truncation line");
    assert!(t.len() < 31 * 1024, "task reply is {} bytes", t.len());
}

#[test]
fn mcp_refuses_a_bad_agent_name_at_start() {
    let dir = project();
    let out = Command::new(BIN)
        .args(["mcp", "--lead", "--agent", "bad name"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("agent names"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn new_and_new_tasks_tag_the_tasks_they_make() {
    let dir = project();
    let mut lead = Mcp::start(dir.path(), &["--lead", "--agent", "boss"]);
    lead.handshake();
    let one = lead.tool("new", json!({"name": "one", "tags": ["ui"]}));
    assert_eq!(one["isError"], false, "{}", text(&one));
    let many = lead.tool(
        "new_tasks",
        json!({"tasks": [{"name": "two", "tags": ["db", "ui"]}]}),
    );
    assert_eq!(many["isError"], false, "{}", text(&many));
    let rows = cli_json(dir.path(), &["status", "--json"]);
    let tags = |name: &str| {
        let row = rows.as_array().unwrap().iter().find(|r| r["name"] == name);
        row.unwrap()["tags"].clone()
    };
    assert_eq!(tags("one"), json!(["ui"]));
    assert_eq!(tags("two"), json!(["db", "ui"]));
}
