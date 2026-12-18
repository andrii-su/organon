//! Long-lived Python bridge worker (`python -m ai.bridge --serve`).
//!
//! Starting Python and loading the embedding model costs seconds; a worker
//! pays that once per MCP session instead of once per search. Requests and
//! replies are single JSON lines. A worker that exited (idle timeout, crash)
//! is restarted on the next request; a reply that takes longer than the
//! timeout kills it (with its process group, so `uv run` leaves no orphan
//! Python), so a hung Python call cannot block the server forever.
//!
//! A worker announces itself with a `{"ready": true}` line before reading
//! requests. A process that exits without it is a Python layer without
//! worker mode, and the worker is disabled for the session.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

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
    /// No reply within the timeout. The worker was killed; running the same
    /// request again would likely hang the same way.
    Timeout(String),
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "bridge worker unavailable: {msg}"),
            Self::Remote(msg) => write!(f, "python error: {msg}"),
            Self::Timeout(msg) => write!(f, "bridge worker timed out: {msg}"),
        }
    }
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<std::io::Result<String>>,
    /// Has replied to a request (so the model is loaded).
    answered: bool,
    /// Last request or reply; the worker exits when idle too long.
    last_used: Instant,
}

impl Drop for Running {
    fn drop(&mut self) {
        // The worker runs in its own process group: kill all of it, so a
        // Python child of `uv run` does not outlive a killed `uv`.
        #[cfg(unix)]
        if let Ok(pgid) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: kill(2) has no memory effects; a negative pid names the
            // process group the worker leads (spawned with process_group(0)).
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Time limits of a worker.
#[derive(Debug, Clone, Copy)]
pub struct WorkerTimeouts {
    /// Longest wait for a reply from a warm worker.
    pub reply: Duration,
    /// Longest wait for the ready line and the first reply: they include
    /// `uv` syncing the environment and the first model download.
    pub cold: Duration,
    /// The worker exits after this long without a request (`--idle-seconds`).
    pub idle: Duration,
}

/// One Python bridge process reused across requests.
pub struct BridgeWorker {
    /// Candidates in order; the first that starts is kept.
    invocations: Vec<PythonInvocation>,
    env: Vec<(String, String)>,
    timeouts: WorkerTimeouts,
    running: Option<Running>,
    /// Set when a worker exited before its ready line: the Python layer
    /// does not support worker mode, so stop trying.
    disabled: bool,
}

impl BridgeWorker {
    /// Each invocation must start `python -m ai.bridge --serve`; they are
    /// tried in order until one can be spawned (e.g. `uv` missing from
    /// PATH). `--idle-seconds` is added from `timeouts.idle`. `env` is set
    /// on the worker process.
    pub fn new(
        invocations: Vec<PythonInvocation>,
        env: Vec<(String, String)>,
        timeouts: WorkerTimeouts,
    ) -> Self {
        let idle = format!("{:.3}", timeouts.idle.as_secs_f64());
        let invocations = invocations
            .into_iter()
            .map(|mut invocation| {
                invocation
                    .args
                    .extend(["--idle-seconds".to_string(), idle.clone()]);
                invocation
            })
            .collect();
        Self {
            invocations,
            env,
            timeouts,
            running: None,
            disabled: false,
        }
    }

    /// Send one request and return the `ok` value as JSON text.
    ///
    /// A request is sent once: a worker that dies on it is not retried here
    /// (the caller may fall back to a one-shot call).
    pub fn request(&mut self, args: &serde_json::Value) -> Result<String, WorkerError> {
        self.ensure_running()?;
        let result = self.exchange(args);
        self.finish(result)
    }

    /// Drop the process after a transport failure or timeout.
    fn finish(&mut self, result: Result<String, WorkerError>) -> Result<String, WorkerError> {
        if matches!(
            result,
            Err(WorkerError::Transport(_) | WorkerError::Timeout(_))
        ) {
            self.running = None;
        }
        result
    }

    /// Start a worker unless a live one exists that is not about to exit.
    fn ensure_running(&mut self) -> Result<(), WorkerError> {
        if self.disabled {
            return Err(WorkerError::Transport("worker mode not supported".into()));
        }
        // Replace a worker close to its idle exit, rather than race it: a
        // request written just as it exits would be lost.
        let idle = self.timeouts.idle;
        let margin = (idle / 10).min(Duration::from_secs(30));
        if let Some(running) = self.running.as_mut() {
            let alive = matches!(running.child.try_wait(), Ok(None));
            if alive && running.last_used.elapsed() + margin < idle {
                return Ok(());
            }
        }
        self.running = None;
        let running = self.spawn()?;
        match running.lines.recv_timeout(self.timeouts.cold) {
            Ok(Ok(line)) if is_ready(&line) => {}
            Ok(Ok(line)) => {
                self.disabled = true;
                return Err(WorkerError::Transport(format!(
                    "expected a ready line, got {line:?}"
                )));
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(WorkerError::Timeout(format!(
                    "not ready within {}s (first start syncs the Python environment)",
                    self.timeouts.cold.as_secs()
                )))
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                // Exited before announcing itself: no worker mode here.
                self.disabled = true;
                return Err(WorkerError::Transport("worker exited at startup".into()));
            }
        }
        self.running = Some(running);
        Ok(())
    }

    fn spawn(&self) -> Result<Running, WorkerError> {
        let mut last = String::from("no invocation");
        for invocation in &self.invocations {
            let mut cmd = invocation.command();
            cmd.envs(self.env.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    last = format!("{}: {e}", invocation.display());
                    continue;
                }
                Err(e) => {
                    return Err(WorkerError::Transport(format!(
                        "{}: {e}",
                        invocation.display()
                    )))
                }
            };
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
            debug!("bridge worker started: {}", invocation.display());
            return Ok(Running {
                child,
                stdin,
                lines,
                answered: false,
                last_used: Instant::now(),
            });
        }
        Err(WorkerError::Transport(last))
    }

    fn exchange(&mut self, args: &serde_json::Value) -> Result<String, WorkerError> {
        let running = self.running.as_mut().expect("worker started");
        let transport = |e: &dyn std::fmt::Display| WorkerError::Transport(e.to_string());
        writeln!(running.stdin, "{args}").map_err(|e| transport(&e))?;
        running.stdin.flush().map_err(|e| transport(&e))?;
        running.last_used = Instant::now();
        // The first reply may wait for the embedding model to download.
        let limit = if running.answered {
            self.timeouts.reply
        } else {
            self.timeouts.cold
        };
        let line = match running.lines.recv_timeout(limit) {
            Ok(Ok(line)) => line,
            Ok(Err(e)) => return Err(transport(&e)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(WorkerError::Timeout(format!(
                    "no reply within {}s",
                    limit.as_secs()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => return Err(transport(&"worker exited")),
        };
        let mut reply: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| transport(&format!("invalid reply {line:?}: {e}")))?;
        running.last_used = Instant::now();
        running.answered = true;
        if let Some(ok) = reply.get_mut("ok") {
            return Ok(ok.take().to_string());
        }
        match reply.get("error").and_then(|e| e.as_str()) {
            Some(message) => Err(WorkerError::Remote(message.to_string())),
            None => Err(transport(&format!("reply without ok or error: {line:?}"))),
        }
    }
}

fn is_ready(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|v| v.get("ready") == Some(&serde_json::Value::Bool(true)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const READY: &str = r#"echo '{"ready": true}'"#;

    /// A fake worker: a shell script speaking the line protocol.
    ///
    /// Run through `/bin/sh` rather than executed itself: exec'ing a file
    /// just written fails with ETXTBSY ("Text file busy") when another test
    /// thread forks while the write handle is still open in this process.
    fn script(dir: &std::path::Path, body: &str) -> PythonInvocation {
        let path = dir.join("worker.sh");
        std::fs::write(&path, format!("{body}\n")).unwrap();
        PythonInvocation {
            program: "/bin/sh".to_string(),
            args: vec![path.to_string_lossy().to_string()],
            current_dir: None,
        }
    }

    fn timeouts(reply_ms: u64) -> WorkerTimeouts {
        WorkerTimeouts {
            reply: Duration::from_millis(reply_ms),
            cold: Duration::from_millis(reply_ms),
            idle: Duration::from_secs(600),
        }
    }

    fn worker(inv: PythonInvocation, timeout_ms: u64) -> BridgeWorker {
        BridgeWorker::new(vec![inv], vec![], timeouts(timeout_ms))
    }

    fn echo_count() -> String {
        format!(
            r#"{READY}
n=0
while read -r line; do n=$((n+1)); echo "{{\"ok\": {{\"n\": $n, \"pid\": $$}}}}"; done"#
        )
    }

    #[test]
    fn reuses_one_process_for_many_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = worker(script(dir.path(), &echo_count()), 5000);
        let a: serde_json::Value = serde_json::from_str(&w.request(&"{}".into()).unwrap()).unwrap();
        let b: serde_json::Value = serde_json::from_str(&w.request(&"{}".into()).unwrap()).unwrap();
        assert_eq!(a["pid"], b["pid"]);
        assert_eq!(b["n"], 2);
    }

    #[test]
    fn restarts_a_worker_that_exited() {
        let dir = tempfile::tempdir().unwrap();
        // Answers one request, then exits (like the idle timeout).
        let body = format!(r#"{READY}; read -r line; echo "{{\"ok\": $$}}""#);
        let mut w = worker(script(dir.path(), &body), 5000);
        let first = w.request(&"{}".into()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let second = w.request(&"{}".into()).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn a_worker_near_its_idle_exit_is_replaced_before_use() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = BridgeWorker::new(
            vec![script(dir.path(), &echo_count())],
            vec![],
            WorkerTimeouts {
                idle: Duration::from_millis(300),
                ..timeouts(5000)
            },
        );
        let pid = |reply: String| {
            serde_json::from_str::<serde_json::Value>(&reply).unwrap()["pid"].clone()
        };
        let first = pid(w.request(&"{}".into()).unwrap());
        assert_eq!(pid(w.request(&"{}".into()).unwrap()), first);
        std::thread::sleep(Duration::from_millis(300));
        assert_ne!(pid(w.request(&"{}".into()).unwrap()), first);
    }

    #[test]
    fn the_idle_limit_is_passed_to_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(r#"{READY}; read -r line; echo "{{\"ok\": \"$*\"}}""#);
        let mut w = worker(script(dir.path(), &body), 5000);
        assert_eq!(
            w.request(&"{}".into()).unwrap(),
            "\"--idle-seconds 600.000\""
        );
    }

    #[test]
    fn a_worker_dying_on_a_request_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        // Every instance counts the request, then dies on it.
        let body = format!(
            "{READY}; read -r line; echo x >> '{c}'; exit 1",
            c = count.display()
        );
        let mut w = worker(script(dir.path(), &body), 5000);
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Transport(_))
        ));
        assert!(!w.disabled);
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
    }

    #[test]
    fn python_errors_are_remote_and_keep_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"{READY}; while read -r line; do echo '{{"error": "ValueError: bad"}}'; done"#
        );
        let mut w = worker(script(dir.path(), &body), 5000);
        assert!(
            matches!(w.request(&"{}".into()), Err(WorkerError::Remote(m)) if m.contains("bad"))
        );
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Remote(_))
        ));
    }

    #[test]
    fn a_hung_worker_times_out_and_its_whole_group_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let pidfile = dir.path().join("sleep.pid");
        // The first instance hangs in a child process (like Python under
        // `uv run`); the next one answers.
        let body = format!(
            r#"{READY}
if [ -e '{m}' ]; then while read -r l; do echo '{{"ok": 1}}'; done
else touch '{m}'; read -r l; sleep 30 & echo $! > '{p}'; wait; fi"#,
            m = marker.display(),
            p = pidfile.display()
        );
        let mut w = worker(script(dir.path(), &body), 300);
        assert!(matches!(
            w.request(&"{}".into()),
            Err(WorkerError::Timeout(_))
        ));
        assert!(!w.disabled, "a slow worker is replaced, not disabled");
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let proc_dir = std::path::PathBuf::from(format!("/proc/{}", pid.trim()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!proc_dir.exists(), "the hung child outlived the worker");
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

    #[test]
    fn a_missing_program_falls_through_to_the_next_invocation() {
        let dir = tempfile::tempdir().unwrap();
        let missing = PythonInvocation {
            program: dir.path().join("no-such-uv").to_string_lossy().to_string(),
            args: vec![],
            current_dir: None,
        };
        let mut w = BridgeWorker::new(
            vec![missing, script(dir.path(), &echo_count())],
            vec![],
            timeouts(5000),
        );
        assert!(w.request(&"{}".into()).is_ok());
    }
}
