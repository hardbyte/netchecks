//! The log of a run, for people who want to know what the agent did.

use std::io::Write;
use std::sync::{Arc, Mutex};

/// Long output of a harness is of little use, and the log is kept on the node.
const MAX_LINE_CHARS: usize = 4000;

/// Shorter values would mostly replace text that isn't the secret.
const MIN_SECRET_LENGTH: usize = 6;

#[derive(Clone)]
pub struct Transcript {
    secrets: Arc<Vec<String>>,
    /// Text of the agent that doesn't end with a line break yet.
    pending: Arc<Mutex<String>>,
}

impl Transcript {
    pub fn new(secrets: Vec<String>) -> Self {
        Self {
            secrets: Arc::new(secrets),
            pending: Arc::default(),
        }
    }

    /// `NETCHECKS_SECRET_ENV` has the names of the variables that come from Secrets.
    pub fn from_env() -> Self {
        let names = std::env::var("NETCHECKS_SECRET_ENV").unwrap_or_default();
        let secrets = names
            .split(',')
            .filter_map(|name| std::env::var(name).ok())
            .filter(|secret| secret.len() >= MIN_SECRET_LENGTH)
            .collect();
        Self::new(secrets)
    }

    pub fn redact(&self, text: &str) -> String {
        let secrets = self.secrets.iter();
        secrets.fold(text.to_string(), |text, secret| {
            text.replace(secret, "REDACTED")
        })
    }

    pub fn line(&self, who: &str, text: &str) {
        self.flush();
        self.write(who, text);
    }

    /// Add to what the agent says, which comes in small parts.
    pub fn agent_text(&self, text: &str) {
        let mut pending = self.pending.lock().unwrap();
        pending.push_str(text);
        if let Some(end) = pending.rfind('\n') {
            let rest = pending.split_off(end + 1);
            let complete = std::mem::replace(&mut *pending, rest);
            self.write("agent", complete.trim_end());
        }
    }

    pub fn flush(&self) {
        let rest = std::mem::take(&mut *self.pending.lock().unwrap());
        if !rest.is_empty() {
            self.write("agent", &rest);
        }
    }

    fn write(&self, who: &str, text: &str) {
        let text = self.redact(text);
        let mut out = std::io::stdout().lock();
        for line in text.lines() {
            let line: String = line.chars().take(MAX_LINE_CHARS).collect();
            // A log that can't be written is no reason to stop.
            let _ = writeln!(out, "[{who}] {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_that_come_in_parts() {
        let transcript = Transcript::new(vec!["hunter22".into()]);
        assert_eq!(transcript.redact("a hunter22 b"), "a REDACTED b");
        transcript.agent_text("first\nthe key is hunt");
        assert_eq!(*transcript.pending.lock().unwrap(), "the key is hunt");
        transcript.agent_text("er22\n");
        assert_eq!(*transcript.pending.lock().unwrap(), "");
    }
}
