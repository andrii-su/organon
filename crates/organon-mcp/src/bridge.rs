//! Long-lived Python bridge worker (`python -m ai.bridge --serve`).
//!
//! Starting Python and loading the embedding model costs seconds; a worker
//! pays that once per MCP session instead of once per search. Requests and
//! replies are single JSON lines. A worker that exited (idle timeout, crash)
//! is restarted on the next request; a reply that takes longer than the
//! timeout kills it, so a hung Python call cannot block the server forever.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use log::debug;
use organon_core::python::PythonInvocation;

/// Why a worker request failed.
#[derive(Debug)]
pub enum WorkerError {
    /// The worker could not be started or stopped answering. A one-shot
    /// bridge call may still work (e.g. an older Python layer without
    /// `--serve`).
    Transport(String),
    /// The worker ran the request and Python reported an error. Retrying the
    /// same request elsewhere would fail the same way.
    Remote(String),
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "bridge worker unavailable: {msg}"),
            Self::Remote(msg) => write!(f, "python error: {msg}"),
        }
    }
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<std::io::Result<String>>,
    answered: bool,
}

impl Running {
    fn exited_within(&mut self, wait: Duration) -> bool {
        let deadline = std::time::Instant::now() + wait;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => return false,
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One Python bridge process reused across requests.
pub struct BridgeWorker {
    invocation: PythonInvocation,
    env: Vec<(String, String)>,
    timeout: Duration,
    running: Option<Running>,
    /// Set when a fresh worker died before its first reply: the Python layer
    /// does not support worker mode, so stop trying.
    disabled: bool,
}

impl BridgeWorker {
    /// `invocation` must start `python -m ai.bridge --serve`; `env` is set on
    /// the worker process.
    pub fn new(
        invocation: PythonInvocation,
        env: Vec<(String, String)>,
        timeout: Duration,
    ) -> Self {
        Self {
            invocation,
            env,
            timeout,
            running: None,
            disabled: false,
        }
    }

    /// Send one request and return the `ok` value as JSON text.
    pub fn request(&mut self, args: &serde_json::Value) -> Result<String, WorkerError> {
        if self.disabled {
            return Err(WorkerError::Transport("worker mode not supported".into()));
        }
        let exited = match self.running.as_mut() {
            Some(running) => !matches!(running.child.try_wait(), Ok(None)),
            None => true,
        };
        if exited {
            self.running = Some(self.spawn()?);
        }
        let result = self.exchange(args);
        if let Err(WorkerError::Transport(_)) = &result {
            if let Some(running) = self.running.as_mut() {
                // Exited before ever answering: no worker mode in this layer.
                // A slow first reply (timeout) only replaces the process.
                if !running.answered && running.exited_within(Duration::from_millis(500)) {
                    self.disabled = true;
                }
            }
            self.running = None;
        }
        result
    }

    fn spawn(&self) -> Result<Running, WorkerError> {
        let mut cmd = self.invocation.command();
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .map_err(|e| WorkerError::Transport(format!("{}: {e}", self.invocation.display())))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        debug!("bridge worker started: {}", self.invocation.display());
        Ok(Running {
            child,
            stdin,
            lines,
            answered: false,
        })
    }

    fn exchange(&mut self, args: &serde_json::Value) -> Result<String, WorkerError> {
        let running = self.running.as_mut().expect("worker started");
        let transport = |e: &dyn std::fmt::Display| WorkerError::Transport(e.to_string());
        writeln!(running.stdin, "{args}").map_err(|e| transport(&e))?;
        running.stdin.flush().map_err(|e| transport(&e))?;
        let line = match running.lines.recv_timeout(self.timeout) {
            Ok(Ok(line)) => line,
            Ok(Err(e)) => return Err(transport(&e)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(transport(&format!(
                    "no reply within {}s",
                    self.timeout.as_secs()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => return Err(transport(&"worker exited")),
        };
        let mut reply: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| transport(&format!("invalid reply {line:?}: {e}")))?;
        if let Some(ok) = reply.get_mut("ok") {
            running.answered = true;
            return Ok(ok.take().to_string());
        }
        match reply.get("error").and_then(|e| e.as_str()) {
            Some(message) => {
                running.answered = true;
                Err(WorkerError::Remote(message.to_string()))
            }
            None => Err(transport(&format!("reply without ok or error: {line:?}"))),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake worker: a shell script speaking the line protocol.
    fn script(dir: &std::path::Path, body: &str) -> PythonInvocation {
        let path = dir.join("worker.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        PythonInvocation {
            program: path.to_string_lossy().to_string(),
            args: vec![],
            current_dir: None,
        }
    }

    fn worker(inv: PythonInvocation, timeout_ms: u64) -> BridgeWorker {
        BridgeWorker::new(inv, vec![], Duration::from_millis(timeout_ms))
    }

    const ECHO_COUNT: &str = r#"n=0
while read -r line; do n=$((n+1)); echo "{\"ok\": {\"n\": $n, \"pid\": $$}}"; done"#;

    #[test]
    fn reuses_one_process_for_many_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = worker(script(dir.path(), ECHO_COUNT), 5000);
        let a: serde_json::Value = serde_json::from_str(&w.request(&"{}".into()).unwrap()).unwrap();
        let b: serde_json::Value = serde_json::from_str(&w.request(&"{}".into()).unwrap()).unwrap();
        assert_eq!(a["pid"], b["pid"]);
        assert_eq!(b["n"], 2);
    }

    #[test]
    fn restarts_a_worker_that_exited() {
        let dir = tempfile::tempdir().unwrap();
        // Answers one request, then exits (like the idle timeout).
        let body = r#"read -r line; echo "{\"ok\": $$}""#;
        let mut w = worker(script(dir.path(), body), 5000);
        let first = w.request(&"{}".into()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let second = w.request(&"{}".into()).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn python_errors_are_remote_and_keep_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"while read -r line; do echo '{"error": "ValueError: bad"}'; done"#;
        let mut w = worker(script(dir.path(), body), 5000);
        assert!(
            matches!(w.request(&"{}".into()), Err(WorkerError::Remote(m)) if m.contains("bad"))
        );
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Remote(_))
        ));
    }

    #[test]
    fn a_hung_worker_times_out_and_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        // The first instance hangs; the next one answers.
        let body = format!(
            r#"if [ -e '{m}' ]; then while read -r l; do echo '{{"ok": 1}}'; done; else touch '{m}'; read -r l; sleep 30; fi"#,
            m = marker.display()
        );
        let mut w = worker(script(dir.path(), &body), 300);
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Transport(_))
        ));
        assert!(!w.disabled, "a slow worker is replaced, not disabled");
        assert_eq!(w.request(&"{}".into()).unwrap(), "1");
    }

    #[test]
    fn a_layer_without_worker_mode_disables_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = worker(script(dir.path(), "echo 'usage' >&2; exit 2"), 5000);
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Transport(_))
        ));
        assert!(w.disabled);
    }
}
