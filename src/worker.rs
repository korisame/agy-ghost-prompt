use crate::config::load_config;
use crate::hook::{
    append_log, build_prompt, extract_recent_dialogue, finalize_window_title, next_request_id,
    parse_suggestions_checked, resolve_agy_bin, resolve_conversation_meta_with_rpc,
    ParsedSuggestions, TitleResolution, INTERNAL_ENV, SUGGESTIONS_SCHEMA,
};
use crate::state::{cache_dir, clear_suggestion, now_secs, save_suggestion, SuggestionEntry};
use crate::stats;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_TURNS_PER_SESSION: usize = 12;
const ASK_TIMEOUT_SECS: u64 = 25;
const PREWARM_TIMEOUT_SECS: u64 = 15;
/// Keep warm `agy` process alive for 60 minutes during active work (sleep/wake recycles proactively).
const MAX_IDLE_SECS: u64 = 3600;

static WAKE_RECYCLE_QUEUED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Deserialize)]
struct ControlMessage {
    control: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerJob {
    pub conversation_id: String,
    pub transcript_path: String,
    #[serde(default)]
    pub workspace_paths: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub ls_address: Option<String>,
    #[serde(default)]
    pub csrf_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamEnvelope {
    #[serde(default)]
    event: String,
    #[serde(default)]
    result: Option<StreamResult>,
}

#[derive(Debug, Deserialize)]
struct StreamResult {
    #[serde(default)]
    status: String,
    #[serde(default)]
    response: String,
    #[serde(default)]
    structured_output: Option<serde_json::Value>,
}

pub fn socket_path() -> PathBuf {
    cache_dir().join("worker.sock")
}

/// Non-blocking enqueue from the Stop hook into the daemon's warm worker.
/// Returns `true` if delivered to the warm worker, `false` if caller should fall back.
pub fn try_enqueue(job: &WorkerJob) -> bool {
    let sock = socket_path();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let Ok(mut line) = serde_json::to_string(job) else {
        return false;
    };
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok()
}

/// Proactively asks the worker thread to recycle and pre-warm `agy` in the background after
/// macOS wakes from sleep, so the first post-wake prompt responds in ~1.5s instead of 11–15s.
pub fn request_wake_recycle() {
    if WAKE_RECYCLE_QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        // Brief settle delay so Wi-Fi/TLS is back up after macOS wake
        std::thread::sleep(Duration::from_millis(2500));
        WAKE_RECYCLE_QUEUED.store(false, Ordering::SeqCst);
        let sock = socket_path();
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
            let _ = stream.write_all(b"{\"control\":\"wake_recycle\"}\n");
        }
    });
}

/// Reads a single `\n`-delimited line from `fd` into an internal byte buffer with a hard `deadline`.
/// Returns `Ok(Some(line))` on line read, `Ok(None)` on EOF, or `Err(TimedOut)` if `deadline` elapses.
fn read_line_with_timeout(
    fd: RawFd,
    buf: &mut Vec<u8>,
    deadline: Instant,
) -> io::Result<Option<String>> {
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let drained: Vec<u8> = buf.drain(..=pos).collect();
            return Ok(Some(String::from_utf8_lossy(&drained).into_owned()));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for warm worker output",
            ));
        }
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for warm worker output",
            ));
        }

        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                if buf.is_empty() {
                    return Ok(None);
                }
                let drained = std::mem::take(buf);
                return Ok(Some(String::from_utf8_lossy(&drained).into_owned()));
            }
            buf.extend_from_slice(&chunk[..n as usize]);
        } else if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Ok(None);
        }
    }
}

/// Returns `true` if unread bytes (or EOF/error) are already pending on `fd` or inside `buf`.
/// Before sending a new turn on a warm stream-json pipe, stdout MUST be completely quiet;
/// any pre-existing data proves the child is out of sync (e.g. a late response from a prior turn).
fn has_pending_pipe_activity(fd: RawFd, buf: &[u8]) -> bool {
    if !buf.is_empty() {
        return true;
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

struct WarmAgy {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    read_buf: Vec<u8>,
    turns: usize,
    model: String,
    last_used_epoch: u64,
    /// Set to `true` before writing any request and cleared ONLY after a matching
    /// `req_id` `SUCCESS` result is read cleanly. A poisoned child is NEVER reused.
    poisoned: bool,
}

impl WarmAgy {
    fn spawn(prewarm: bool) -> Option<Self> {
        let agy_bin = resolve_agy_bin();
        let model = load_config().model;
        let mut child = Command::new(&agy_bin)
            .current_dir("/tmp")
            .env(INTERNAL_ENV, "1")
            .args([
                "--model",
                &model,
                "--disable-slash-commands",
                "--json-schema",
                SUGGESTIONS_SCHEMA,
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let mut w = Self {
            child,
            stdin,
            stdout,
            read_buf: Vec::with_capacity(4096),
            turns: 0,
            model: model.clone(),
            last_used_epoch: now_secs(),
            poisoned: false,
        };

        if prewarm {
            // Pre-warm runtime + prompt cache on startup so first real turn is ~1.5-2s,
            // with a hard timeout so offline boot/wake never stalls the worker socket.
            if w.ask_with_timeout(
                "Reply ONLY with raw JSON: {\"req_id\":\"prewarm\",\"suggestions\":[]}",
                "prewarm",
                Duration::from_secs(PREWARM_TIMEOUT_SECS),
            )
            .is_none()
            {
                append_log(&format!(
                    "warm worker prewarm timed out/failed (model={}); will spawn on demand",
                    model
                ));
                return None;
            }
            append_log(&format!("warm worker ready (model={})", model));
        } else {
            append_log(&format!("warm worker spawned on demand (model={})", model));
        }
        Some(w)
    }

    fn is_stale(&self, target_model: &str, now: u64) -> bool {
        self.poisoned
            || has_pending_pipe_activity(self.stdout.as_raw_fd(), &self.read_buf)
            || self.turns >= MAX_TURNS_PER_SESSION
            || self.model != target_model
            || now.saturating_sub(self.last_used_epoch) >= MAX_IDLE_SECS
    }

    fn ask(&mut self, prompt: &str, req_id: &str) -> Option<Vec<String>> {
        self.ask_with_timeout(prompt, req_id, Duration::from_secs(ASK_TIMEOUT_SECS))
    }

    fn ask_with_timeout(
        &mut self,
        prompt: &str,
        expected_req_id: &str,
        timeout: Duration,
    ) -> Option<Vec<String>> {
        let fd = self.stdout.as_raw_fd();
        if self.poisoned || has_pending_pipe_activity(fd, &self.read_buf) {
            append_log("warm worker pipe out of sync before ask; marking poisoned");
            self.poisoned = true;
            return None;
        }

        // Poison proactively before writing: any early return (timeout, EOF, error, req_id mismatch)
        // guarantees this child is killed instead of leaking its late response to the next chat.
        self.poisoned = true;

        let payload = serde_json::json!({
            "event": "user",
            "message": { "content": prompt }
        })
        .to_string();

        if writeln!(self.stdin, "{}", payload).is_err() || self.stdin.flush().is_err() {
            return None;
        }

        let deadline = Instant::now() + timeout;
        loop {
            match read_line_with_timeout(fd, &mut self.read_buf, deadline) {
                Ok(Some(line)) => {
                    let Ok(env) = serde_json::from_str::<StreamEnvelope>(&line) else {
                        continue;
                    };
                    if env.event == "result" {
                        let res = env.result?;
                        if res.status != "SUCCESS" {
                            append_log(&format!(
                                "warm worker returned non-SUCCESS status {:?}; recycling",
                                res.status
                            ));
                            return None;
                        }
                        match parse_suggestions_checked(
                            res.structured_output.as_ref(),
                            &res.response,
                            Some(expected_req_id),
                        ) {
                            ParsedSuggestions::Ok(suggestions) => {
                                self.turns += 1;
                                self.last_used_epoch = now_secs();
                                self.poisoned = false;
                                return Some(suggestions);
                            }
                            ParsedSuggestions::ReqIdMismatch { expected, got } => {
                                append_log(&format!(
                                    "warm worker req_id mismatch (expected={}, got={}); dropping poisoned worker",
                                    expected, got
                                ));
                                return None;
                            }
                        }
                    }
                }
                Ok(None) => return None, // EOF / child exited
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    append_log(&format!(
                        "warm worker timed out after {}s; recycling",
                        timeout.as_secs()
                    ));
                    return None;
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for WarmAgy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn process_job(warm: &mut Option<WarmAgy>, job: &WorkerJob) {
    let cfg = load_config();
    if cfg.paused {
        return;
    }
    let meta = match resolve_conversation_meta_with_rpc(
        &job.conversation_id,
        job.ls_address.as_deref(),
        job.csrf_token.as_deref(),
    ) {
        Err(()) => {
            append_log(&format!("skip subagent conversation {}", job.conversation_id));
            return;
        }
        Ok(m) => m,
    };

    let pre_title = meta.as_ref().and_then(|m| m.title.clone());

    let mut cands: Vec<&str> = job.workspace_paths.iter().map(String::as_str).collect();
    if !job.cwd.is_empty() {
        cands.push(&job.cwd);
    }
    if let Some(ref m) = meta {
        cands.push(&m.project_id);
        cands.push(&m.workspace_uris);
    }
    if let Some(ref t) = pre_title {
        cands.push(t);
    }
    if cfg.is_project_disabled(&cands) {
        let _ = clear_suggestion(&job.conversation_id, pre_title.as_deref());
        append_log(&format!("skip disabled project [warm] ({:?})", pre_title));
        return;
    }

    let Some(snap) = extract_recent_dialogue(&job.transcript_path) else {
        append_log(&format!(
            "worker: no dialogue found in {}",
            job.transcript_path
        ));
        return;
    };

    let style_examples = if cfg.personalize_style {
        stats::recent_style_examples(3)
    } else {
        Vec::new()
    };
    let workspace_pulse = if cfg.workspace_context {
        let uris = meta
            .as_ref()
            .map(|m| m.workspace_uris.as_str())
            .unwrap_or("");
        crate::workspace::build_workspace_pulse(
            &job.workspace_paths,
            &job.cwd,
            uris,
            &job.transcript_path,
        )
    } else {
        None
    };
    let req_id = next_request_id(&job.conversation_id);
    let prompt = build_prompt(
        &snap,
        true,
        &style_examples,
        workspace_pulse.as_deref(),
        &req_id,
    );
    let now = now_secs();
    let started = Instant::now();

    if warm
        .as_ref()
        .map(|w| w.is_stale(&cfg.model, now))
        .unwrap_or(true)
    {
        if let Some(ref w) = warm {
            if now.saturating_sub(w.last_used_epoch) >= MAX_IDLE_SECS {
                append_log(&format!(
                    "recycling idle warm worker after {}s",
                    now.saturating_sub(w.last_used_epoch)
                ));
            }
        }
        drop(warm.take());
        *warm = WarmAgy::spawn(false);
    }

    let mut suggestions_opt = warm.as_mut().and_then(|w| w.ask(&prompt, &req_id));
    if suggestions_opt.is_none() {
        drop(warm.take());
        append_log("warm worker respawning after timeout/error/mismatch/EOF");
        *warm = WarmAgy::spawn(false);
        suggestions_opt = warm.as_mut().and_then(|w| w.ask(&prompt, &req_id));
    }
    if suggestions_opt.is_none() || warm.as_ref().is_some_and(|w| w.poisoned) {
        // CRITICAL: always kill & drop any child whose retry timed out or failed so its late
        // stdout `result` event can NEVER be read by the next conversation's job.
        drop(warm.take());
    }
    if suggestions_opt.is_some() {
        stats::record_generation(started.elapsed().as_millis() as u64);
    }

    if let Some(after) = extract_recent_dialogue(&job.transcript_path) {
        if after.user_turn_count > snap.user_turn_count {
            append_log(&format!(
                "discard stale suggestion for {:?} (user already sent turn {})",
                pre_title, after.user_turn_count
            ));
            return;
        }
    }

    let window_title = match finalize_window_title(
        &job.conversation_id,
        pre_title,
        job.ls_address.as_deref(),
        job.csrf_token.as_deref(),
    ) {
        TitleResolution::Matched(t) => Some(t),
        TitleResolution::UntitledActive => None,
        TitleResolution::Subagent => {
            append_log(&format!(
                "skip subagent conversation {} (post-gen)",
                job.conversation_id
            ));
            return;
        }
        TitleResolution::UnsafeToSave => {
            append_log(&format!(
                "skip saving suggestion [warm] for {}: could not safely resolve title",
                job.conversation_id
            ));
            return;
        }
    };

    if let Some(ref t) = window_title {
        if cfg.is_project_disabled(&[t.as_str()]) {
            let _ = clear_suggestion(&job.conversation_id, Some(t.as_str()));
            append_log(&format!("skip disabled project [warm] ({:?})", window_title));
            return;
        }
    }

    let Some(suggestions) = suggestions_opt else {
        append_log(&format!(
            "warm worker failed for {:?} (req_id={})",
            window_title, req_id
        ));
        return;
    };

    if let Some(entry) = SuggestionEntry::from_suggestions(
        suggestions.clone(),
        job.conversation_id.clone(),
        window_title.clone(),
        now_secs(),
    ) {
        if let Err(e) = save_suggestion(entry) {
            append_log(&format!("save_suggestion error: {}", e));
        } else {
            append_log(&format!(
                "saved {} suggestion(s) [warm req={}] ({:?}): {:?}",
                suggestions.len(),
                req_id,
                window_title,
                suggestions
            ));
        }
    } else {
        let _ = clear_suggestion(&job.conversation_id, window_title.as_deref());
        append_log(&format!(
            "cleared/no suggestions [warm req={}] for {:?}",
            req_id, window_title
        ));
    }
}

pub fn start_worker_thread() {
    std::thread::spawn(|| {
        let dir = cache_dir();
        let _ = fs::create_dir_all(&dir);
        let sock = socket_path();
        let _ = fs::remove_file(&sock);

        let Ok(listener) = UnixListener::bind(&sock) else {
            append_log(&format!("failed to bind worker socket {:?}", sock));
            return;
        };

        let mut warm = WarmAgy::spawn(true);

        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(ctrl) = serde_json::from_str::<ControlMessage>(&line) {
                    if ctrl.control == "wake_recycle" {
                        append_log("proactive wake recycle: pre-warming fresh worker");
                        drop(warm.take());
                        warm = WarmAgy::spawn(true);
                    }
                } else if let Ok(job) = serde_json::from_str::<WorkerJob>(&line) {
                    process_job(&mut warm, &job);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    static PIPE_SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn cloexec_pipe_locked() -> (RawFd, RawFd) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (fds[0], fds[1])
    }

    #[test]
    fn read_line_with_timeout_handles_buffered_lines_timeout_and_eof() {
        let _guard = PIPE_SPAWN_LOCK.lock().unwrap();
        let (rfd, wfd) = cloexec_pipe_locked();

        let payload = b"first line\nsecond line\n";
        let written = unsafe {
            libc::write(wfd, payload.as_ptr() as *const libc::c_void, payload.len())
        };
        assert_eq!(written as usize, payload.len());

        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            read_line_with_timeout(rfd, &mut buf, deadline).unwrap().as_deref(),
            Some("first line\n")
        );
        assert_eq!(
            read_line_with_timeout(rfd, &mut buf, deadline).unwrap().as_deref(),
            Some("second line\n")
        );

        // No more data written -> must time out promptly instead of deadlocking
        let short_deadline = Instant::now() + Duration::from_millis(80);
        let err = read_line_with_timeout(rfd, &mut buf, short_deadline).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Close writer -> must return Ok(None) EOF
        unsafe { libc::close(wfd) };
        let eof_deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(read_line_with_timeout(rfd, &mut buf, eof_deadline).unwrap(), None);
        unsafe { libc::close(rfd) };
    }

    #[test]
    fn detects_pending_pipe_activity_before_ask() {
        let _guard = PIPE_SPAWN_LOCK.lock().unwrap();
        let (rfd, wfd) = cloexec_pipe_locked();

        let mut buf = Vec::new();
        assert!(!has_pending_pipe_activity(rfd, &buf));

        // Buffered bytes in user-space read_buf
        buf.extend_from_slice(b"stale");
        assert!(has_pending_pipe_activity(rfd, &buf));
        buf.clear();
        assert!(!has_pending_pipe_activity(rfd, &buf));

        // Unread bytes waiting in OS kernel pipe (simulating a late response from prior timed-out turn)
        let msg = b"{\"event\":\"result\"}\n";
        unsafe { libc::write(wfd, msg.as_ptr() as *const libc::c_void, msg.len()) };
        assert!(has_pending_pipe_activity(rfd, &buf));

        // Drain pipe -> quiet again
        let mut sink = [0u8; 64];
        unsafe { libc::read(rfd, sink.as_mut_ptr() as *mut libc::c_void, sink.len()) };
        assert!(!has_pending_pipe_activity(rfd, &buf));

        // Closed writer (EOF/POLLHUP) must also report activity so dead child is recycled
        unsafe { libc::close(wfd) };
        assert!(has_pending_pipe_activity(rfd, &buf));
        unsafe { libc::close(rfd) };
    }

    fn spawn_fake_warm_worker(shell_script: &str) -> WarmAgy {
        let _guard = PIPE_SPAWN_LOCK.lock().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", shell_script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        WarmAgy {
            child,
            stdin,
            stdout,
            read_buf: Vec::with_capacity(4096),
            turns: 0,
            model: "test-model".to_string(),
            last_used_epoch: now_secs(),
            poisoned: false,
        }
    }

    #[test]
    fn timeout_poisons_worker_and_blocks_late_buffered_cross_session_leak() {
        // Fake child waits 250ms before replying with req-A's result
        let mut w = spawn_fake_warm_worker(
            r#"read line; sleep 0.25; printf '{"event":"result","result":{"status":"SUCCESS","response":"","structured_output":{"req_id":"req-A","suggestions":["VivaMem 3.1 audit"]}}}\n'; sleep 5"#,
        );

        // Turn 1 times out at 80ms -> must return None and leave worker poisoned
        let r1 = w.ask_with_timeout("prompt A", "req-A", Duration::from_millis(80));
        assert!(r1.is_none());
        assert!(w.poisoned);
        assert!(w.is_stale("test-model", now_secs()));

        // Wait for the late req-A response to land in stdout kernel pipe
        std::thread::sleep(Duration::from_millis(320));
        assert!(has_pending_pipe_activity(w.stdout.as_raw_fd(), &w.read_buf));

        // Even if someone tried asking req-B on the same worker, it MUST refuse instead of
        // returning req-A's buffered suggestion!
        let r2 = w.ask_with_timeout("prompt B", "req-B", Duration::from_millis(500));
        assert!(r2.is_none());
        assert!(w.poisoned);
    }

    #[test]
    fn req_id_mismatch_from_worker_poisons_and_rejects_response() {
        let mut w = spawn_fake_warm_worker(
            r#"read line; printf '{"event":"result","result":{"status":"SUCCESS","response":"","structured_output":{"req_id":"req-WRONG","suggestions":["Wrong session prompt"]}}}\n'; sleep 2"#,
        );
        let res = w.ask_with_timeout("prompt B", "req-B", Duration::from_secs(2));
        assert!(res.is_none());
        assert!(w.poisoned);
        assert!(w.is_stale("test-model", now_secs()));
    }
}
