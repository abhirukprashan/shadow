// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Load test, run on demand: `cargo test --test load -- --ignored --nocapture`.
//! Agents, reviewers, a lead and a person all use the CLI in one project for about 60 s.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests make their own files and read any answer"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_shadow");
const RUN: Duration = Duration::from_secs(60);

static SLOW: Mutex<Vec<(Duration, String)>> = Mutex::new(Vec::new());

fn sh(root: &Path, args: &[&str]) -> Output {
    let t = Instant::now();
    let out = Command::new(BIN)
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    SLOW.lock().unwrap().push((t.elapsed(), args.join(" ")));
    out
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null)
}

fn rows(p: &Path) -> Vec<serde_json::Value> {
    json(&sh(p, &["status", "--json", "--full"]))
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
#[ignore]
fn ten_agents_two_reviewers_a_lead_and_a_person() {
    let proj = tempfile::tempdir().unwrap();
    let p: PathBuf = proj.path().to_path_buf();
    for i in 0..10 {
        fs::write(p.join(format!("seed{i}.txt")), "seed\n").unwrap();
    }
    assert!(sh(&p, &["init"]).status.success());

    let stop = AtomicBool::new(false);
    let claims = AtomicUsize::new(0);
    let made = AtomicUsize::new(0);
    let merged = AtomicUsize::new(0);
    let promoted = Mutex::new(Vec::<String>::new());
    let person = Mutex::new(Vec::<(String, String)>::new());
    let start = Instant::now();

    std::thread::scope(|s| {
        for a in 0..10 {
            let (p, stop, claims, promoted) = (&p, &stop, &claims, &promoted);
            s.spawn(move || {
                let me = format!("a{a}");
                while !stop.load(SeqCst) {
                    let out = sh(p, &["--agent", &me, "claim", "--json"]);
                    if out.status.code() != Some(0) {
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                    claims.fetch_add(1, SeqCst);
                    let v = json(&out);
                    let (name, path) = (v["name"].as_str().unwrap(), v["path"].as_str().unwrap());
                    fs::write(
                        Path::new(path).join(format!("{name}.txt")),
                        format!("{name}\n"),
                    )
                    .unwrap();
                    sh(p, &["--agent", &me, "exec", name, "--", BIN, "--version"]);
                    if sh(p, &["--agent", &me, "promote", name, "-m", "done"])
                        .status
                        .success()
                    {
                        promoted.lock().unwrap().push(name.to_string());
                    }
                }
            });
        }
        for r in 0..2 {
            let (p, stop) = (&p, &stop);
            s.spawn(move || {
                let me = format!("r{r}");
                while !stop.load(SeqCst) {
                    let out = sh(
                        p,
                        &["--agent", &me, "claim", "--role", "reviewer", "--json"],
                    );
                    if out.status.code() != Some(0) {
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                    let v = json(&out);
                    sh(
                        p,
                        &[
                            "--agent",
                            &me,
                            "approve",
                            v["name"].as_str().unwrap(),
                            "-m",
                            "ok",
                        ],
                    );
                }
            });
        }
        {
            let (p, stop, made, merged) = (&p, &stop, &made, &merged);
            s.spawn(move || {
                while !stop.load(SeqCst) {
                    for _ in 0..2 {
                        let n = made.fetch_add(1, SeqCst);
                        sh(
                            p,
                            &["new", &format!("task{n}"), "--task", "--brief", "work"],
                        );
                    }
                    let out = sh(p, &["merge", "--approved", "--json"]);
                    let n = json(&out)["merged"].as_array().map_or(0, Vec::len);
                    merged.fetch_add(n, SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                }
            });
        }
        {
            let (p, stop, person) = (&p, &stop, &person);
            s.spawn(move || {
                let mut i = 0;
                while !stop.load(SeqCst) {
                    let (name, data) = (format!("person{}.txt", i % 5), format!("edit {i}\n"));
                    fs::write(p.join(&name), &data).unwrap();
                    let mut all = person.lock().unwrap();
                    all.retain(|(n, _)| *n != name);
                    all.push((name, data));
                    i += 1;
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
        }
        std::thread::sleep(RUN);
        stop.store(true, SeqCst);
    });
    let elapsed = start.elapsed();

    // Settle: approve what is left in review, then merge until nothing is approved.
    for _ in 0..30 {
        let r = rows(&p);
        let open = |st: &str| r.iter().filter(|x| x["state"] == st).count();
        if open("review") == 0 && open("approved") == 0 {
            break;
        }
        loop {
            let c = sh(
                &p,
                &["--agent", "rz", "claim", "--role", "reviewer", "--json"],
            );
            if c.status.code() != Some(0) {
                break;
            }
            sh(
                &p,
                &[
                    "--agent",
                    "rz",
                    "approve",
                    json(&c)["name"].as_str().unwrap(),
                    "-m",
                    "ok",
                ],
            );
        }
        let out = sh(&p, &["merge", "--approved", "--json"]);
        merged.fetch_add(json(&out)["merged"].as_array().map_or(0, Vec::len), SeqCst);
    }

    // Every promoted change is in the project, or its task was sent back to work.
    let left = rows(&p);
    for name in promoted.lock().unwrap().iter() {
        let there = fs::read_to_string(p.join(format!("{name}.txt"))).ok();
        let back = left
            .iter()
            .any(|x| x["name"] == name.as_str() && x["state"] == "working");
        assert!(
            there.as_deref() == Some(&format!("{name}\n")) || back,
            "lost: {name}"
        );
    }
    for (name, data) in person.lock().unwrap().iter() {
        assert_eq!(&fs::read_to_string(p.join(name)).unwrap(), data, "{name}");
    }

    // Events are gap-free and in order.
    let ev = String::from_utf8(sh(&p, &["events", "--json"]).stdout).unwrap();
    let seqs: Vec<u64> = ev
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .map(|v| {
            assert!(v.get("gap").is_none(), "gap in events");
            v["seq"].as_u64().unwrap()
        })
        .collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0] + 1),
        "events not gap-free"
    );

    // No temp files, and no workspace folder that status does not know.
    let junk: Vec<_> = walk(&p.join(".shadow"))
        .into_iter()
        .filter(|f| f.extension().is_some_and(|e| e == "tmp"))
        .collect();
    assert!(junk.is_empty(), "{junk:?}");
    let dirs = fs::read_dir(p.join(".shadow-workspaces")).unwrap().count() - 1; // .gitignore
    let live = rows(&p).iter().filter(|x| x["status"] != "merged").count();
    assert_eq!(
        dirs,
        live,
        "{:?}",
        fs::read_dir(p.join(".shadow-workspaces"))
            .unwrap()
            .collect::<Vec<_>>()
    );

    let mut slow = SLOW.lock().unwrap();
    slow.sort_by_key(|x| std::cmp::Reverse(x.0));
    let mins = elapsed.as_secs_f64() / 60.0;
    let report = format!(
        "claims/s {:.2}, merged {} tasks = {:.1}/min, promoted {}, slowest {:?} ({})",
        claims.load(SeqCst) as f64 / elapsed.as_secs_f64(),
        merged.load(SeqCst),
        merged.load(SeqCst) as f64 / mins,
        promoted.lock().unwrap().len(),
        slow[0].0,
        slow[0].1
    );
    println!("{report}");
    let _ = fs::write(std::env::temp_dir().join("shadow-load.txt"), report);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
