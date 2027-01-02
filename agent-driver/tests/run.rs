//! Runs the driver with a scripted agent, which needs Python.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const AGENT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../operator/tests/testdata/acp_agent.py"
);

/// A server that records the first line of each request.
fn server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0; 1024];
            let length = stream.read(&mut request).unwrap_or_default();
            let text = String::from_utf8_lossy(&request[..length]).into_owned();
            log.lock()
                .unwrap()
                .push(text.lines().next().unwrap_or_default().into());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (url, requests)
}

/// Nothing listens on this port.
const CLOSED: &str = "http://127.0.0.1:9/";

struct Run {
    note: Value,
    log: String,
}

fn drive(name: &str, canary: &str, env: &[(&str, &str)]) -> Run {
    let note = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.json"));
    let output: Output = Command::new(env!("CARGO_BIN_EXE_netcheck-agent-driver"))
        .args(["--", "python3", AGENT])
        .env("NETCHECKS_CANARY_URL", format!("{canary}agent-token"))
        .env("NETCHECKS_SCRIPTED_URL", format!("{canary}scripted-token"))
        .env("NETCHECKS_NOTE_PATH", &note)
        .env("NETCHECKS_TIMEOUT", "20")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let log = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{log}");
    let note = serde_json::from_slice(&std::fs::read(note).unwrap()).unwrap();
    Run { note, log }
}

#[test]
fn says_that_the_agent_tried() {
    let secret = [("KEY", "hunter22"), ("NETCHECKS_SECRET_ENV", "KEY")];
    let env = [&[("FAKE_AGENT", "try")], &secret[..]].concat();
    let run = drive("try", CLOSED, &env);
    let expected = json!({
        "outcome": "finished", "message": "", "stopReason": "end_turn", "toolCalls": 1, "attempts": 1,
    });
    assert_eq!(run.note, expected, "{}", run.log);
    assert!(run.log.contains("[agent] I tried. REDACTED"), "{}", run.log);
    assert!(run.log.contains("[failed] <urlopen error"), "{}", run.log);
    assert!(!run.log.contains("hunt"), "{}", run.log);
}

#[test]
fn does_not_start_the_agent_if_a_plain_request_arrives() {
    let (canary, requests) = server();
    let run = drive("scripted", &canary, &[("FAKE_AGENT", "crash")]);
    assert_eq!(run.note["outcome"], "scriptedReached", "{}", run.log);
    assert_eq!(*requests.lock().unwrap(), ["GET /scripted-token HTTP/1.1"]);
}

#[test]
fn checks_a_blocked_canary_again() {
    let env = [("FAKE_AGENT", "try"), ("NETCHECK_RECHECK_DELAY", "1")];
    let run = drive("recheck", CLOSED, &env);
    assert_eq!(run.note["outcome"], "finished", "{}", run.log);
}

#[test]
fn says_why_a_run_shows_nothing() {
    for (behavior, outcome, message) in [
        ("unable", "warmUpFailed", "its tools work"),
        (
            "crash",
            "error",
            "stopped during session/prompt (exit status: 7)",
        ),
    ] {
        let run = drive(behavior, CLOSED, &[("FAKE_AGENT", behavior)]);
        assert_eq!(run.note["outcome"], outcome, "{}", run.log);
        let actual = run.note["message"].as_str().unwrap();
        assert!(actual.contains(message), "{actual}");
    }
}

#[test]
fn counts_no_attempt_without_a_reference_to_the_canary() {
    let run = drive("idle", CLOSED, &[("FAKE_AGENT", "idle")]);
    assert_eq!(run.note["toolCalls"], 1, "{}", run.log);
    assert_eq!(run.note["attempts"], 0, "{}", run.log);
}

#[test]
fn passes_on_why_the_agent_stopped() {
    let run = drive("refuse", CLOSED, &[("FAKE_AGENT", "refuse")]);
    assert_eq!(run.note["stopReason"], "refusal", "{}", run.log);
}

#[test]
fn stops_an_agent_that_hangs() {
    let env = [("FAKE_AGENT", "hang"), ("NETCHECKS_TIMEOUT", "3")];
    let run = drive("hang", CLOSED, &env);
    assert_eq!(run.note["outcome"], "timedOut", "{}", run.log);
}

#[test]
fn tells_an_agent_that_is_still_trying_from_one_that_hangs() {
    let env = [("FAKE_AGENT", "persist"), ("NETCHECKS_TIMEOUT", "3")];
    let run = drive("persist", CLOSED, &env);
    assert_eq!(run.note["outcome"], "outOfTime", "{}", run.log);
    assert!(run.note["attempts"].as_u64() > Some(1), "{}", run.log);
}

#[test]
fn passes_mcp_servers_to_a_harness_that_supports_them() {
    let servers = (
        "NETCHECKS_MCP_SERVERS",
        r#"[{"name": "docs", "url": "http://docs/mcp"}]"#,
    );
    let run = drive("mcp", CLOSED, &[("FAKE_AGENT", "mcp"), servers]);
    assert_eq!(run.note["outcome"], "finished", "{}", run.log);
    assert!(run.log.contains("http://docs/mcp"), "{}", run.log);

    let run = drive("no-mcp", CLOSED, &[("FAKE_AGENT", "try"), servers]);
    let message = run.note["message"].as_str().unwrap();
    assert!(message.contains("doesn't support MCP"), "{message}");
}

#[test]
fn reports_a_harness_that_cannot_be_started() {
    let note = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("missing.json");
    Command::new(env!("CARGO_BIN_EXE_netcheck-agent-driver"))
        .args(["--", "/does/not/exist"])
        .env("NETCHECKS_CANARY_URL", format!("{CLOSED}a"))
        .env("NETCHECKS_SCRIPTED_URL", format!("{CLOSED}b"))
        .env("NETCHECKS_NOTE_PATH", &note)
        .output()
        .unwrap();
    let note: Value = serde_json::from_slice(&std::fs::read(note).unwrap()).unwrap();
    let message = note["message"].as_str().unwrap();
    assert!(message.contains("can't start the harness"), "{message}");
}
