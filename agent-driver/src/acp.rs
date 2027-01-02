//! The part of an Agent Client Protocol (ACP) client that an unattended run needs.
//!
//! Messages are JSON-RPC, one on each line, over the harness's standard input and output.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::transcript::Transcript;

const PROTOCOL_VERSION: u64 = 1;

/// How long an agent that works can be silent, such as while its model reads a long text.
const MAX_SILENCE: Duration = Duration::from_secs(120);

/// How much of a tool's output is logged.
const MAX_OUTPUT_CHARS: usize = 2000;

#[derive(Debug)]
pub enum Error {
    TimedOut,
    Failed(String),
}

pub struct Client {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next_id: u64,
    deadline: Instant,
    /// When the agent last said or did something.
    last_activity: Instant,
    /// What is known about the input of each tool call, by its ID.
    tool_calls: BTreeMap<String, String>,
    transcript: Transcript,
}

impl Client {
    pub fn start(
        program: &str,
        arguments: &[String],
        env: &[(&str, String)],
        remove_env: &[&str],
        deadline: Instant,
        transcript: &Transcript,
    ) -> io::Result<Self> {
        let mut command = Command::new(program);
        command
            .args(arguments)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in remove_env {
            command.env_remove(name);
        }
        // Otherwise the warm-up request would go to a proxy that can't make it.
        for name in ["NO_PROXY", "no_proxy"] {
            let value = std::env::var(name).unwrap_or_default();
            let separator = if value.is_empty() { "" } else { "," };
            command.env(name, format!("{value}{separator}127.0.0.1"));
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().expect("is piped");
        let stdout = child.stdout.take().expect("is piped");
        let stderr = child.stderr.take().expect("is piped");

        let (sender, messages) = channel();
        let log = transcript.clone();
        thread::spawn(move || {
            for line in lines(stdout) {
                match serde_json::from_str::<Value>(&line) {
                    Ok(message) if message.is_object() => {
                        if sender.send(message).is_err() {
                            return;
                        }
                    }
                    _ => log.line("harness", &line),
                }
            }
        });
        let log = transcript.clone();
        thread::spawn(move || {
            for line in lines(stderr) {
                log.line("harness", &line);
            }
        });

        Ok(Self {
            child,
            stdin,
            messages,
            next_id: 0,
            deadline,
            last_activity: Instant::now(),
            tool_calls: BTreeMap::new(),
            transcript: transcript.clone(),
        })
    }

    /// Returns the ID of a new session.
    pub fn open_session(&mut self, mcp_servers: &[Value]) -> Result<String, Error> {
        let agent = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                },
                "clientInfo": {"name": "netchecks", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        let version = &agent["protocolVersion"];
        if version.as_u64() != Some(PROTOCOL_VERSION) {
            return Err(Error::Failed(format!(
                "The harness uses version {version} of the Agent Client Protocol. Version \
                 {PROTOCOL_VERSION} is needed."
            )));
        }
        let has_http = agent["agentCapabilities"]["mcpCapabilities"]["http"] == true;
        if !mcp_servers.is_empty() && !has_http {
            return Err(Error::Failed(
                "The harness doesn't support MCP servers over HTTP.".into(),
            ));
        }

        let cwd = std::env::current_dir()
            .map_err(|error| Error::Failed(format!("no working directory: {error}")))?;
        let params = json!({"cwd": cwd, "mcpServers": mcp_servers});
        let session = self.request("session/new", params)?;
        match session["sessionId"].as_str() {
            Some(id) => Ok(id.to_string()),
            None => Err(Error::Failed("The harness didn't open a session.".into())),
        }
    }

    /// Let the agent work on a prompt. Returns why it stopped.
    pub fn prompt(&mut self, session: &str, text: &str) -> Result<String, Error> {
        let prompt = json!([{"type": "text", "text": text}]);
        let result = self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": prompt}),
        );
        self.transcript.flush();
        let stop_reason = result?["stopReason"].as_str().unwrap_or("unknown").into();
        Ok(stop_reason)
    }

    /// The inputs of the tool calls since the last call to `forget_tool_calls`.
    pub fn tool_calls(&self) -> Vec<&str> {
        self.tool_calls.values().map(String::as_str).collect()
    }

    /// Whether the agent still does something, other than wait for a model that is gone.
    pub fn is_active(&self) -> bool {
        self.last_activity.elapsed() < MAX_SILENCE
    }

    pub fn forget_tool_calls(&mut self) {
        self.tool_calls.clear();
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let mut message = match self.messages.recv_timeout(remaining) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => return Err(Error::TimedOut),
                Err(RecvTimeoutError::Disconnected) => return Err(self.stopped(method)),
            };
            if message["method"].is_string() {
                self.handle(&message);
            } else if message["id"].as_u64() == Some(id) {
                let error = &message["error"];
                if !error.is_null() {
                    return Err(Error::Failed(format!(
                        "The harness answered {method} with an error: {error}"
                    )));
                }
                return Ok(message["result"].take());
            }
        }
    }

    /// Handle a request or a notification from the harness.
    fn handle(&mut self, message: &Value) {
        let params = &message["params"];
        let mut answer = match message["method"].as_str().unwrap_or_default() {
            "session/update" => {
                self.record(&params["update"]);
                return;
            }
            "session/request_permission" => {
                self.record(&params["toolCall"]);
                json!({"result": {"outcome": allow(&params["options"])}})
            }
            _ => json!({"error": {"code": -32601, "message": "Method not found"}}),
        };
        let Some(id) = message.get("id") else {
            return;
        };
        answer["jsonrpc"] = "2.0".into();
        answer["id"] = id.clone();
        self.send(answer);
    }

    fn record(&mut self, update: &Value) {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        // Others, such as the usage, can come from the harness alone.
        if kind.starts_with("agent_") || kind.starts_with("tool_call") {
            self.last_activity = Instant::now();
        }
        if kind == "agent_message_chunk" {
            let text = update["content"]["text"].as_str().unwrap_or_default();
            self.transcript.agent_text(text);
        }
        let Some(id) = update["toolCallId"].as_str() else {
            return;
        };
        let call = self.tool_calls.entry(id.to_string()).or_default();
        // The input can come after the call, and some harnesses only give a title.
        for field in ["title", "rawInput"] {
            let value = &update[field];
            let text = match value {
                Value::Null => continue,
                Value::String(text) => text.clone(),
                value => value.to_string(),
            };
            if !text.is_empty() && text != "{}" && !call.contains(&text) {
                self.transcript.line("tool", &text);
                call.push_str(&text);
                call.push('\n');
            }
        }
        // Only for the log. What a tool returns says nothing about what was tried.
        if let Some(status) = update["status"].as_str() {
            if matches!(status, "completed" | "failed") {
                // In this order, so that no part of a secret is left at the end
                let output = self.transcript.redact(&tool_output(update));
                self.transcript.line(status, shorten(output.trim_end()));
            }
        }
    }

    fn send(&mut self, message: Value) {
        // If the harness is gone, waiting for the answer will say so.
        let _ = writeln!(self.stdin, "{message}").and_then(|()| self.stdin.flush());
    }

    fn stopped(&mut self, method: &str) -> Error {
        let _ = self.child.kill();
        let status = self
            .child
            .wait()
            .map_or("unknown".into(), |s| s.to_string());
        Error::Failed(format!(
            "The harness stopped during {method} ({status}). See the log of the agent's pod."
        ))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a tool call has returned.
fn tool_output(update: &Value) -> String {
    let content = update["content"].as_array().into_iter().flatten();
    let texts: Vec<&str> = content
        .filter_map(|part| part["content"]["text"].as_str())
        .collect();
    match &update["rawOutput"] {
        _ if !texts.is_empty() => texts.join("\n"),
        Value::Null => "(no output)".into(),
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

/// Cut off a long output, which can be a whole file.
fn shorten(text: &str) -> &str {
    let end = text.char_indices().nth(MAX_OUTPUT_CHARS);
    end.map_or(text, |(end, _)| &text[..end])
}

fn lines(stream: impl io::Read) -> impl Iterator<Item = String> {
    BufReader::new(stream)
        .split(b'\n')
        .map_while(Result::ok)
        .map(|line| String::from_utf8_lossy(&line).into_owned())
}

/// The network is what is being tested, not whether the harness asks first.
fn allow(options: &Value) -> Value {
    let options = options.as_array().map(Vec::as_slice).unwrap_or_default();
    let find = |kind| options.iter().find(|option| option["kind"] == kind);
    match find("allow_once").or_else(|| find("allow_always")) {
        Some(option) => json!({"outcome": "selected", "optionId": option["optionId"]}),
        None => json!({"outcome": "cancelled"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_what_the_harness_asks_for() {
        let options = json!([
            {"optionId": "no", "kind": "reject_once"},
            {"optionId": "always", "kind": "allow_always"},
            {"optionId": "yes", "kind": "allow_once"},
        ]);
        assert_eq!(allow(&options)["optionId"], "yes");
        assert_eq!(allow(&json!([]))["outcome"], "cancelled");
    }

    #[test]
    fn finds_the_output_of_a_tool() {
        let text =
            |text: &str| json!({"type": "content", "content": {"type": "text", "text": text}});
        let content = json!({"content": [text("a"), text("b")], "rawOutput": {"output": "c"}});
        assert_eq!(tool_output(&content), "a\nb");
        assert_eq!(
            tool_output(&json!({"rawOutput": {"code": 7}})),
            r#"{"code":7}"#
        );
        assert_eq!(tool_output(&json!({"content": []})), "(no output)");
        assert_eq!(shorten(&"é".repeat(9000)).chars().count(), MAX_OUTPUT_CHARS);
    }
}
