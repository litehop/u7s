//! The apiserver fixture's child must die with the test process even when Drop
//! never runs (SIGKILL from a timeout, abort): a leaked real apiserver per
//! occurrence accumulated on shared hosts.

mod common;

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const PROBE_ENV: &str = "U7S_FIXTURE_CLEANUP_PROBE";

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Re-executed by `child_dies_when_test_process_is_sigkilled`; a no-op otherwise.
#[test]
fn probe_parent() {
    if std::env::var_os(PROBE_ENV).is_none() {
        return;
    }
    let child = common::spawn_guarded(Command::new("sleep").arg("300"));
    println!("CHILD {}", child.id());
    std::thread::sleep(Duration::from_secs(300));
}

#[test]
fn child_dies_when_test_process_is_sigkilled() {
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "probe_parent", "--nocapture"])
        .env(PROBE_ENV, "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines();
    let pid: u32 = loop {
        let l = lines.next().expect("probe exited early").unwrap();
        if let Some(p) = l.strip_prefix("CHILD ") {
            break p.parse().unwrap();
        }
    };
    assert!(alive(pid), "probe child should be running before the kill");

    parent.kill().unwrap();
    parent.wait().unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let leaked = alive(pid);
    if leaked {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    assert!(
        !leaked,
        "child pid {pid} survived its parent being SIGKILLed"
    );
}
