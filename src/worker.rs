use crate::config::load_config;
use crate::hook::{
    append_log, build_prompt, count_user_turns_fast, extract_recent_dialogue,
    finalize_window_title, helper_empty_cwd, next_request_id, parse_suggestions_checked,
    resolve_agy_bin, resolve_conversation_meta_with_rpc, ParsedSuggestions, TitleResolution,
    INTERNAL_ENV, SUGGESTIONS_SCHEMA,
};
use crate::learning;
use crate::state::{
    cache_dir, clear_stale_turn_for_conversation, clear_suggestion, is_generic_window_title,
    now_secs, save_suggestion, SuggestionEntry,
};
use crate::stats;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WORKER_POOL_SIZE: usize = 2;
const MAX_TURNS_PER_SESSION: usize = 24;
const CLI_CLEANUP_INTERVAL_SECS: u64 = 24 * 60 * 60;

fn should_run_cli_cleanup(last_epoch: Option<u64>, now: u64) -> bool {
    match last_epoch {
        Some(last) => now.saturating_sub(last) >= CLI_CLEANUP_INTERVAL_SECS,
        None => true,
    }
}

/// Runs `agy-cli-cleanup` non-blockingly at most once per day (rate-limited via stamp file)
/// to prune only aged `empty-cwd` helper CLI sessions (>1 day) without stalling workers.
fn maybe_trigger_cli_cleanup() {
    let stamp = cache_dir().join("cli_cleanup.stamp");
    let now = now_secs();
    let last = fs::read_to_string(&stamp)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok());
    if !should_run_cli_cleanup(last, now) {
        return;
    }
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let bin = PathBuf::from(home)
        .join(".local")
        .join("bin")
        .join("agy-cli-cleanup");
    let is_exec = fs::metadata(&bin)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false);
    if !is_exec {
        return;
    }
    let _ = crate::state::write_file_atomic(&stamp, now.to_string().as_bytes(), 0o600);
    if let Ok(mut child) = Command::new(&bin)
        .args(["--apply", "--empty-cwd-only", "--min-age-days", "1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        append_log("triggered daily agy-cli-cleanup for empty-cwd helper DBs (>1d)");
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}
/// Warm stream-json turns typically complete in 3-7s (p95 ~13.5s); cold spawns include
/// Node/`agy` CLI startup + TLS handshake (13-20s) and need a larger first-turn budget.
const WARM_ASK_TIMEOUT_SECS: u64 = 20;
const COLD_ASK_TIMEOUT_SECS: u64 = 30;
const PREWARM_TIMEOUT_SECS: u64 = 25;
const CANCEL_POLL_SLICE_MS: u64 = 150;
/// Keep warm `agy` process alive for 60 minutes during active work (sleep/wake recycles proactively).
const MAX_IDLE_SECS: u64 = 3600;
const ENSURE_WARM_COOLDOWN_SECS: u64 = 60;
const MAX_QUEUED_JOBS: usize = 24;
const MAX_SOCKET_LINE_BYTES: usize = 64 * 1024;

static LAST_ENSURE_WARM_SEND_EPOCH: AtomicU64 = AtomicU64::new(0);

fn read_capped_socket_line<R: BufRead>(
    reader: R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut line = String::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker socket payload exceeded cap",
        ));
    }
    Ok(Some(line))
}

static WAKE_RECYCLE_QUEUED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Deserialize)]
struct ControlMessage {
    control: String,
    #[serde(default)]
    conversation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug)]
struct QueuedJob {
    job: WorkerJob,
    gen_token: u64,
}

enum WorkerWake {
    Job(QueuedJob),
    Recycle,
    EnsureWarm,
}

#[derive(Debug, Default)]
struct QueueState {
    pending: VecDeque<QueuedJob>,
    /// Monotonic generation token per `conversation_id`. Bumped on both `cancel` and new `enqueue`,
    /// so superseded in-flight requests abort promptly instead of wasting 15-30s on stale turns.
    generations: HashMap<String, u64>,
    recycle_epoch: u64,
    ensure_warm_epoch: u64,
    last_ensure_warm_epoch: u64,
    /// Tracks which worker slots are currently idle with an already-warm `agy` process so single
    /// jobs ALWAYS route to a warm slot instead of waking a cold slot unnecessarily.
    slot_warm: [bool; WORKER_POOL_SIZE],
    slot_busy: [bool; WORKER_POOL_SIZE],
}

impl QueueState {
    fn maybe_bump_ensure_warm(&mut self, now: u64) -> bool {
        if self.slot_busy[0]
            || (self.last_ensure_warm_epoch > 0
                && now.saturating_sub(self.last_ensure_warm_epoch) < ENSURE_WARM_COOLDOWN_SECS)
        {
            return false;
        }
        self.last_ensure_warm_epoch = now;
        self.ensure_warm_epoch = self.ensure_warm_epoch.saturating_add(1);
        true
    }

    fn should_yield_to_warm_slot(&self, slot: usize, has_warm: bool) -> bool {
        if has_warm || self.pending.len() != 1 {
            return false;
        }
        (0..WORKER_POOL_SIZE).any(|other| other != slot && self.slot_warm[other] && !self.slot_busy[other])
    }
    fn bump_gen(&mut self, conversation_id: &str) -> u64 {
        if conversation_id.is_empty() {
            return 0;
        }
        let next = self
            .generations
            .get(conversation_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        self.generations.insert(conversation_id.to_string(), next);
        if self.generations.len() > 256 {
            self.generations.retain(|cid, _| {
                cid == conversation_id
                    || self.pending.iter().any(|q| q.job.conversation_id == *cid)
            });
        }
        next
    }

    fn enqueue(&mut self, job: WorkerJob) -> u64 {
        let token = self.bump_gen(&job.conversation_id);
        if !job.conversation_id.is_empty() {
            self.pending
                .retain(|q| q.job.conversation_id != job.conversation_id);
        }
        while self.pending.len() >= MAX_QUEUED_JOBS {
            self.pending.pop_front();
        }
        self.pending.push_back(QueuedJob {
            job,
            gen_token: token,
        });
        token
    }

    fn cancel(&mut self, conversation_id: &str) -> bool {
        if conversation_id.is_empty() {
            return false;
        }
        let before = self.pending.len();
        self.bump_gen(conversation_id);
        self.pending
            .retain(|q| q.job.conversation_id != conversation_id);
        self.pending.len() < before
    }

    fn is_cancelled(&self, conversation_id: &str, token: u64) -> bool {
        if conversation_id.is_empty() || token == 0 {
            return false;
        }
        self.generations
            .get(conversation_id)
            .copied()
            .unwrap_or(0)
            != token
    }
}

struct SharedQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
}

impl SharedQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            cv: Condvar::new(),
        }
    }

    fn enqueue(&self, job: WorkerJob) {
        if let Ok(mut st) = self.state.lock() {
            st.enqueue(job);
            // Wake all idle workers so an already-warm slot can always claim single jobs first
            self.cv.notify_all();
        }
    }

    fn cancel(&self, conversation_id: &str) {
        if let Ok(mut st) = self.state.lock() {
            let dropped_queued = st.cancel(conversation_id);
            let nudged = st.maybe_bump_ensure_warm(now_secs());
            if dropped_queued {
                append_log(&format!(
                    "dropped queued stale job for conversation {}",
                    conversation_id
                ));
                stats::record_cancelled();
            }
            if nudged {
                self.cv.notify_all();
            }
        }
    }

    fn request_ensure_warm(&self) {
        if let Ok(mut st) = self.state.lock() {
            if st.maybe_bump_ensure_warm(now_secs()) {
                self.cv.notify_all();
            }
        }
    }

    fn request_recycle(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.recycle_epoch = st.recycle_epoch.saturating_add(1);
            self.cv.notify_all();
        }
    }

    fn is_cancelled(&self, conversation_id: &str, token: u64) -> bool {
        self.state
            .lock()
            .map(|st| st.is_cancelled(conversation_id, token))
            .unwrap_or(false)
    }

    /// Blocks with 0.0% CPU on the condition variable until either a job arrives (preferring an
    /// already-warm idle slot over a cold slot), `recycle_epoch` advances, or slot 0 receives a
    /// rate-limited `ensure_warm` nudge.
    fn wait_next(
        &self,
        slot: usize,
        has_warm: bool,
        seen_recycle: &mut u64,
        seen_ensure_warm: &mut u64,
    ) -> Option<WorkerWake> {
        let mut st = self.state.lock().ok()?;
        st.slot_busy[slot] = false;
        st.slot_warm[slot] = has_warm;
        loop {
            if st.recycle_epoch != *seen_recycle {
                *seen_recycle = st.recycle_epoch;
                st.slot_busy[slot] = true;
                st.slot_warm[slot] = false;
                return Some(WorkerWake::Recycle);
            }
            if !st.pending.is_empty() && !st.should_yield_to_warm_slot(slot, has_warm) {
                if let Some(item) = st.pending.pop_front() {
                    st.slot_busy[slot] = true;
                    return Some(WorkerWake::Job(item));
                }
            }
            if st.ensure_warm_epoch != *seen_ensure_warm {
                *seen_ensure_warm = st.ensure_warm_epoch;
                if slot == 0 {
                    st.slot_busy[slot] = true;
                    return Some(WorkerWake::EnsureWarm);
                }
            }
            st = self.cv.wait(st).ok()?;
        }
    }
}

pub fn socket_path() -> PathBuf {
    cache_dir().join("worker.sock")
}

/// Non-blocking enqueue from the Stop hook into the daemon's warm worker pool.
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

/// Fast non-blocking cancel sent by the PreInvocation hook when the user submits a new message,
/// freeing the worker slot immediately instead of wasting 15s generating a stale suggestion.
pub fn try_cancel(conversation_id: &str) -> bool {
    if conversation_id.is_empty() {
        return false;
    }
    let sock = socket_path();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(80)));
    let mut line = serde_json::json!({
        "control": "cancel",
        "conversation_id": conversation_id,
    })
    .to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok()
}

/// Silently nudges primary worker[0] to pre-warm if missing or stale after long idle,
/// without ever recycling an already-fresh warm worker. Rate-limited client-side to 60s.
pub fn request_ensure_warm_async() {
    let now = now_secs();
    let prev = LAST_ENSURE_WARM_SEND_EPOCH.load(Ordering::Acquire);
    if prev > 0 && now.saturating_sub(prev) < ENSURE_WARM_COOLDOWN_SECS {
        return;
    }
    if LAST_ENSURE_WARM_SEND_EPOCH
        .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    std::thread::spawn(|| {
        let sock = socket_path();
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(120)));
            let _ = stream.write_all(b"{\"control\":\"ensure_warm\"}\n");
        }
    });
}

/// Proactively asks the worker pool to recycle and pre-warm `agy` in the background after
/// macOS wakes from sleep, so the first post-wake prompt responds fast instead of timing out.
pub fn request_wake_recycle() {
    if WAKE_RECYCLE_QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(2500));
        WAKE_RECYCLE_QUEUED.store(false, Ordering::SeqCst);
        let sock = socket_path();
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
            let _ = stream.write_all(b"{\"control\":\"wake_recycle\"}\n");
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
enum AskOutcome {
    Ok(Vec<String>),
    Cancelled,
    TimedOut,
    Failed,
}

/// Reads a single `\n`-delimited line from `fd` into an internal byte buffer with a hard `deadline`
/// and optional cooperative `is_cancelled` predicate (checked only while an active call is in flight).
fn read_line_with_timeout_cancel<F: Fn() -> bool>(
    fd: RawFd,
    buf: &mut Vec<u8>,
    deadline: Instant,
    is_cancelled: &F,
) -> io::Result<Option<String>> {
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let drained: Vec<u8> = buf.drain(..=pos).collect();
            return Ok(Some(String::from_utf8_lossy(&drained).into_owned()));
        }
        if is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "generation cancelled by newer user turn",
            ));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for warm worker output",
            ));
        }
        let slice_ms = remaining
            .as_millis()
            .min(CANCEL_POLL_SLICE_MS as u128)
            .clamp(1, i32::MAX as u128) as i32;

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            continue;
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

#[allow(dead_code)]
fn read_line_with_timeout(
    fd: RawFd,
    buf: &mut Vec<u8>,
    deadline: Instant,
) -> io::Result<Option<String>> {
    read_line_with_timeout_cancel(fd, buf, deadline, &|| false)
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
    fn spawn(slot: usize, prewarm: bool) -> Option<Self> {
        maybe_trigger_cli_cleanup();
        let agy_bin = resolve_agy_bin();
        let model = load_config().model;
        let mut child = Command::new(&agy_bin)
            .current_dir(helper_empty_cwd())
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
            if !matches!(
                w.ask_with_cancel(
                    "Reply ONLY with raw JSON: {\"req_id\":\"prewarm\",\"suggestions\":[]}",
                    "prewarm",
                    Duration::from_secs(PREWARM_TIMEOUT_SECS),
                    &|| false,
                ),
                AskOutcome::Ok(_)
            ) {
                append_log(&format!(
                    "warm worker[{}] prewarm timed out/failed (model={}); will spawn on demand",
                    slot, model
                ));
                return None;
            }
            append_log(&format!("warm worker[{}] ready (model={})", slot, model));
        } else {
            append_log(&format!(
                "warm worker[{}] spawned on demand (model={})",
                slot, model
            ));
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

    fn ask_timeout(&self) -> Duration {
        if self.turns == 0 {
            Duration::from_secs(COLD_ASK_TIMEOUT_SECS)
        } else {
            Duration::from_secs(WARM_ASK_TIMEOUT_SECS)
        }
    }

    #[allow(dead_code)]
    fn ask_with_timeout(
        &mut self,
        prompt: &str,
        expected_req_id: &str,
        timeout: Duration,
    ) -> Option<Vec<String>> {
        match self.ask_with_cancel(prompt, expected_req_id, timeout, &|| false) {
            AskOutcome::Ok(v) => Some(v),
            _ => None,
        }
    }

    fn ask_with_cancel<F: Fn() -> bool>(
        &mut self,
        prompt: &str,
        expected_req_id: &str,
        timeout: Duration,
        is_cancelled: &F,
    ) -> AskOutcome {
        if is_cancelled() {
            return AskOutcome::Cancelled;
        }
        let fd = self.stdout.as_raw_fd();
        if self.poisoned || has_pending_pipe_activity(fd, &self.read_buf) {
            append_log("warm worker pipe out of sync before ask; marking poisoned");
            self.poisoned = true;
            return AskOutcome::Failed;
        }

        // Poison proactively before writing: any early return (timeout, cancel, EOF, error, mismatch)
        // guarantees this child is killed instead of leaking its late response to the next chat.
        self.poisoned = true;

        let payload = serde_json::json!({
            "event": "user",
            "message": { "content": prompt }
        })
        .to_string();

        if writeln!(self.stdin, "{}", payload).is_err() || self.stdin.flush().is_err() {
            return AskOutcome::Failed;
        }

        let deadline = Instant::now() + timeout;
        loop {
            match read_line_with_timeout_cancel(fd, &mut self.read_buf, deadline, is_cancelled) {
                Ok(Some(line)) => {
                    let Ok(env) = serde_json::from_str::<StreamEnvelope>(&line) else {
                        continue;
                    };
                    if env.event == "result" {
                        let Some(res) = env.result else {
                            return AskOutcome::Failed;
                        };
                        if res.status != "SUCCESS" {
                            append_log(&format!(
                                "warm worker returned non-SUCCESS status {:?}; recycling",
                                res.status
                            ));
                            return AskOutcome::Failed;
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
                                return AskOutcome::Ok(suggestions);
                            }
                            ParsedSuggestions::ReqIdMismatch { expected, got } => {
                                append_log(&format!(
                                    "warm worker req_id mismatch (expected={}, got={}); dropping poisoned worker",
                                    expected, got
                                ));
                                return AskOutcome::Failed;
                            }
                        }
                    }
                }
                Ok(None) => return AskOutcome::Failed,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    return AskOutcome::Cancelled;
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    append_log(&format!(
                        "warm worker timed out after {}s; recycling",
                        timeout.as_secs()
                    ));
                    return AskOutcome::TimedOut;
                }
                Err(_) => return AskOutcome::Failed,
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

fn process_job(slot: usize, warm: &mut Option<WarmAgy>, queue: &SharedQueue, item: &QueuedJob) {
    let job = &item.job;
    let is_cancelled = || queue.is_cancelled(&job.conversation_id, item.gen_token);
    if is_cancelled() {
        stats::record_cancelled();
        return;
    }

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
        append_log(&format!(
            "skip disabled project [w{}] ({:?})",
            slot, pre_title
        ));
        return;
    }

    let Some(snap) = extract_recent_dialogue(&job.transcript_path) else {
        append_log(&format!(
            "worker[{}]: no dialogue found in {}",
            slot, job.transcript_path
        ));
        return;
    };

    // Proactively clear any older-turn entry even if PreInvocation missed or generation later fails
    let _ = clear_stale_turn_for_conversation(
        &job.conversation_id,
        snap.user_turn_count,
        pre_title.as_deref(),
    );

    if cfg.personalize_style {
        learning::observe_user_reply(
            &job.conversation_id,
            &snap.latest_user_message,
            snap.user_turn_count,
        );
    }

    let uris = meta
        .as_ref()
        .map(|m| m.workspace_uris.as_str())
        .unwrap_or("");
    let project_id = meta
        .as_ref()
        .map(|m| m.project_id.as_str())
        .unwrap_or("");
    let ws = crate::workspace::collect_workspace_snapshot_from_content(
        &job.workspace_paths,
        &job.cwd,
        uris,
        &snap.latest_turn_jsonl,
        cfg.workspace_context,
        cfg.direct_action_chip,
    );
    let project_key =
        learning::normalize_project_key(ws.repo_name.as_deref(), pre_title.as_deref(), project_id);

    // 0ms fast-path: publish verified Direct Action Chip immediately while `agy` thinks!
    let assistant_snippet =
        crate::hook::clean_assistant_snippet(&snap.latest_assistant_message, 190);
    let attention_kind = crate::hook::detect_attention_kind(
        &snap.latest_assistant_message,
        ws.pulse.as_deref(),
        !ws.deliverables.is_empty(),
    );
    if cfg.direct_action_chip && !ws.deliverables.is_empty() {
        if let Some(ref title) = pre_title {
            if !is_generic_window_title(title) && !is_cancelled() {
                if let Some(fast_entry) = SuggestionEntry::from_parts(
                    Vec::new(),
                    ws.deliverables.clone(),
                    Some(project_key.clone()),
                    job.conversation_id.clone(),
                    Some(title.clone()),
                    now_secs(),
                )
                .map(|e| {
                    e.with_context(
                        assistant_snippet.clone(),
                        attention_kind,
                        Some(job.transcript_path.clone()),
                    )
                    .with_turn_count(snap.user_turn_count)
                }) {
                    let _ = save_suggestion(fast_entry);
                }
            }
        }
    }

    let lang = learning::detect_language(&snap.latest_user_message);
    let learning_context = if cfg.personalize_style {
        let fallback = stats::recent_style_examples(12);
        learning::build_prompt_context(
            &project_key,
            lang,
            &fallback,
            &snap.latest_exchange_text,
        )
    } else {
        String::new()
    };

    let req_id = next_request_id(&job.conversation_id);
    let prompt = build_prompt(
        &snap,
        true,
        &learning_context,
        ws.pulse.as_deref(),
        &req_id,
    );
    let now = now_secs();
    let started = Instant::now();

    if is_cancelled() {
        stats::record_cancelled();
        return;
    }

    if warm
        .as_ref()
        .map(|w| w.is_stale(&cfg.model, now))
        .unwrap_or(true)
    {
        if let Some(ref w) = warm {
            if now.saturating_sub(w.last_used_epoch) >= MAX_IDLE_SECS {
                append_log(&format!(
                    "recycling idle warm worker[{}] after {}s",
                    slot,
                    now.saturating_sub(w.last_used_epoch)
                ));
            }
        }
        drop(warm.take());
        *warm = WarmAgy::spawn(slot, false);
    }

    let mut outcome = match warm.as_mut() {
        Some(w) => {
            let t = w.ask_timeout();
            w.ask_with_cancel(&prompt, &req_id, t, &is_cancelled)
        }
        None => AskOutcome::Failed,
    };

    if matches!(outcome, AskOutcome::TimedOut) {
        stats::record_timeout();
    }

    // Retry once on transient failure/timeout, but NEVER if cancelled by a newer user turn
    if matches!(outcome, AskOutcome::Failed | AskOutcome::TimedOut) && !is_cancelled() {
        drop(warm.take());
        append_log(&format!(
            "warm worker[{}] respawning after timeout/error/mismatch/EOF",
            slot
        ));
        *warm = WarmAgy::spawn(slot, false);
        outcome = match warm.as_mut() {
            Some(w) => {
                let t = w.ask_timeout();
                w.ask_with_cancel(&prompt, &req_id, t, &is_cancelled)
            }
            None => AskOutcome::Failed,
        };
        if matches!(outcome, AskOutcome::TimedOut) {
            stats::record_timeout();
        }
    }

    if !matches!(outcome, AskOutcome::Ok(_)) || warm.as_ref().is_some_and(|w| w.poisoned) {
        drop(warm.take());
    }

    let suggestions = match outcome {
        AskOutcome::Ok(s) => {
            stats::record_generation(started.elapsed().as_millis() as u64);
            s
        }
        AskOutcome::Cancelled => {
            stats::record_cancelled();
            append_log(&format!(
                "cancelled in-flight generation [w{}] for {:?} (new user turn)",
                slot, pre_title
            ));
            return;
        }
        AskOutcome::TimedOut | AskOutcome::Failed => {
            append_log(&format!(
                "warm worker[{}] failed for {:?} (req_id={})",
                slot, pre_title, req_id
            ));
            return;
        }
    };

    if is_cancelled() {
        stats::record_cancelled();
        return;
    }

    if let Some(after_turns) =
        count_user_turns_fast(&job.transcript_path, snap.transcript_file_len, snap.user_turn_count)
    {
        if after_turns > snap.user_turn_count {
            append_log(&format!(
                "discard stale suggestion [w{}] for {:?} (user already sent turn {})",
                slot, pre_title, after_turns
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
                "skip saving suggestion [w{}] for {}: could not safely resolve title",
                slot, job.conversation_id
            ));
            return;
        }
    };

    if let Some(ref t) = window_title {
        if cfg.is_project_disabled(&[t.as_str()]) {
            let _ = clear_suggestion(&job.conversation_id, Some(t.as_str()));
            append_log(&format!(
                "skip disabled project [w{}] ({:?})",
                slot, window_title
            ));
            return;
        }
    }

    if let Some(entry) = SuggestionEntry::from_parts(
        suggestions.clone(),
        ws.deliverables.clone(),
        Some(project_key.clone()),
        job.conversation_id.clone(),
        window_title.clone(),
        now_secs(),
    )
    .map(|e| {
        e.with_context(
            assistant_snippet,
            attention_kind,
            Some(job.transcript_path.clone()),
        )
        .with_turn_count(snap.user_turn_count)
    }) {
        if let Err(e) = save_suggestion(entry) {
            append_log(&format!("save_suggestion error: {}", e));
        } else {
            if cfg.personalize_style && !suggestions.is_empty() {
                learning::record_offer(
                    &job.conversation_id,
                    &project_key,
                    lang,
                    suggestions.clone(),
                    snap.user_turn_count,
                );
            }
            append_log(&format!(
                "saved {} suggestion(s), {} action(s) [w{} req={} pivot={} turn={}] ({:?}): {:?}",
                suggestions.len(),
                ws.deliverables.len(),
                slot,
                req_id,
                snap.topic_pivoted,
                snap.user_turn_count,
                window_title,
                suggestions
            ));
        }
    } else {
        let _ = clear_suggestion(&job.conversation_id, window_title.as_deref());
        append_log(&format!(
            "cleared/no suggestions [w{} req={}] for {:?}",
            slot, req_id, window_title
        ));
    }
}

pub fn start_worker_thread() {
    maybe_trigger_cli_cleanup();
    let queue = Arc::new(SharedQueue::new());

    // Spawn 2 parallel worker slots: slot 0 pre-warms on startup, slot 1 spawns on demand
    // only when two conversations finish concurrently (0.0% idle CPU via Condvar::wait).
    for slot in 0..WORKER_POOL_SIZE {
        let q = Arc::clone(&queue);
        std::thread::spawn(move || {
            let mut warm = if slot == 0 {
                WarmAgy::spawn(slot, true)
            } else {
                None
            };
            let mut seen_recycle = 0u64;
            let mut seen_ensure_warm = 0u64;
            loop {
                let has_warm = warm.as_ref().is_some_and(|w| !w.poisoned);
                match q.wait_next(slot, has_warm, &mut seen_recycle, &mut seen_ensure_warm) {
                    Some(WorkerWake::Job(item)) => process_job(slot, &mut warm, &q, &item),
                    Some(WorkerWake::Recycle) => {
                        drop(warm.take());
                        if slot == 0 {
                            append_log("proactive wake recycle: pre-warming primary worker[0]");
                            warm = WarmAgy::spawn(slot, true);
                        }
                    }
                    Some(WorkerWake::EnsureWarm) => {
                        if slot != 0 {
                            continue;
                        }
                        let cfg = load_config();
                        if cfg.paused {
                            continue;
                        }
                        let now = now_secs();
                        let needs_warm = warm
                            .as_ref()
                            .map(|w| w.is_stale(&cfg.model, now))
                            .unwrap_or(true);
                        if needs_warm {
                            drop(warm.take());
                            append_log("proactive idle pre-warm: warming primary worker[0]");
                            warm = WarmAgy::spawn(slot, true);
                        }
                    }
                    None => break,
                }
            }
        });
    }

    // Dedicated ultra-lightweight socket accept thread (never blocks on `agy` execution!)
    std::thread::spawn(move || {
        crate::state::harden_cache_permissions();
        let dir = cache_dir();
        let _ = crate::state::ensure_private_dir(&dir);
        let sock = socket_path();
        let _ = fs::remove_file(&sock);

        let Ok(listener) = UnixListener::bind(&sock) else {
            append_log(&format!("failed to bind worker socket {:?}", sock));
            return;
        };
        let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));

        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let reader = BufReader::new(stream);
            match read_capped_socket_line(reader, MAX_SOCKET_LINE_BYTES) {
                Ok(Some(line)) if !line.trim().is_empty() => {
                    if let Ok(ctrl) = serde_json::from_str::<ControlMessage>(&line) {
                        match ctrl.control.as_str() {
                            "wake_recycle" => queue.request_recycle(),
                            "ensure_warm" => queue.request_ensure_warm(),
                            "cancel" => queue.cancel(&ctrl.conversation_id),
                            _ => {}
                        }
                    } else if let Ok(job) = serde_json::from_str::<WorkerJob>(&line) {
                        queue.enqueue(job);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    append_log("ignored oversized worker socket payload (>64 KB)");
                }
                _ => {}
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
            read_line_with_timeout(rfd, &mut buf, deadline)
                .unwrap()
                .as_deref(),
            Some("first line\n")
        );
        assert_eq!(
            read_line_with_timeout(rfd, &mut buf, deadline)
                .unwrap()
                .as_deref(),
            Some("second line\n")
        );

        let short_deadline = Instant::now() + Duration::from_millis(80);
        let err = read_line_with_timeout(rfd, &mut buf, short_deadline).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        unsafe { libc::close(wfd) };
        let eof_deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            read_line_with_timeout(rfd, &mut buf, eof_deadline).unwrap(),
            None
        );
        unsafe { libc::close(rfd) };
    }

    #[test]
    fn detects_pending_pipe_activity_before_ask() {
        let _guard = PIPE_SPAWN_LOCK.lock().unwrap();
        let (rfd, wfd) = cloexec_pipe_locked();

        let mut buf = Vec::new();
        assert!(!has_pending_pipe_activity(rfd, &buf));

        buf.extend_from_slice(b"stale");
        assert!(has_pending_pipe_activity(rfd, &buf));
        buf.clear();
        assert!(!has_pending_pipe_activity(rfd, &buf));

        let msg = b"{\"event\":\"result\"}\n";
        unsafe { libc::write(wfd, msg.as_ptr() as *const libc::c_void, msg.len()) };
        assert!(has_pending_pipe_activity(rfd, &buf));

        let mut sink = [0u8; 64];
        unsafe { libc::read(rfd, sink.as_mut_ptr() as *mut libc::c_void, sink.len()) };
        assert!(!has_pending_pipe_activity(rfd, &buf));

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
        let mut w = spawn_fake_warm_worker(
            r#"read line; sleep 0.25; printf '{"event":"result","result":{"status":"SUCCESS","response":"","structured_output":{"req_id":"req-A","suggestions":["VivaMem 3.1 audit"]}}}\n'; sleep 5"#,
        );

        let r1 = w.ask_with_timeout("prompt A", "req-A", Duration::from_millis(80));
        assert!(r1.is_none());
        assert!(w.poisoned);
        assert!(w.is_stale("test-model", now_secs()));

        std::thread::sleep(Duration::from_millis(320));
        assert!(has_pending_pipe_activity(w.stdout.as_raw_fd(), &w.read_buf));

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

    #[test]
    fn queue_deduplicates_by_conversation_and_cancels_pending() {
        let make_job = |cid: &str, path: &str| WorkerJob {
            conversation_id: cid.to_string(),
            transcript_path: path.to_string(),
            workspace_paths: Vec::new(),
            cwd: String::new(),
            ls_address: None,
            csrf_token: None,
        };
        let mut q = QueueState::default();
        let t1 = q.enqueue(make_job("conv-a", "/tmp/a1"));
        let _tb = q.enqueue(make_job("conv-b", "/tmp/b1"));
        let t2 = q.enqueue(make_job("conv-a", "/tmp/a2"));

        assert_eq!(q.pending.len(), 2);
        assert!(q.is_cancelled("conv-a", t1));
        assert!(!q.is_cancelled("conv-a", t2));
        assert_eq!(q.pending.back().unwrap().job.transcript_path, "/tmp/a2");

        // Cancel conv-a removes it from queue and invalidates t2
        assert!(q.cancel("conv-a"));
        assert!(q.is_cancelled("conv-a", t2));
        assert_eq!(q.pending.len(), 1);
        assert_eq!(q.pending.front().unwrap().job.conversation_id, "conv-b");

        // Warm-slot routing: cold slot 1 yields single pending job to idle warm slot 0
        q.slot_warm = [true, false];
        q.slot_busy = [false, false];
        assert!(q.should_yield_to_warm_slot(1, false));
        assert!(!q.should_yield_to_warm_slot(0, true));

        // When warm slot 0 is busy, cold slot 1 immediately helps in parallel
        q.slot_busy[0] = true;
        assert!(!q.should_yield_to_warm_slot(1, false));

        // When 2+ jobs are queued, cold slot 1 does NOT yield even if slot 0 is idle
        q.slot_busy[0] = false;
        q.enqueue(make_job("conv-c", "/tmp/c1"));
        assert!(!q.should_yield_to_warm_slot(1, false));
    }

    #[test]
    fn in_flight_cancel_aborts_promptly_and_poisons_worker() {
        let mut w = spawn_fake_warm_worker(r#"read line; sleep 5"#);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flag.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let out = w.ask_with_cancel("prompt", "req-c", Duration::from_secs(5), &|| {
            cancelled.load(Ordering::SeqCst)
        });
        assert_eq!(out, AskOutcome::Cancelled);
        assert!(w.poisoned);
        assert!(started.elapsed() < Duration::from_millis(900));
    }

    #[test]
    fn read_capped_socket_line_accepts_valid_and_rejects_oversized() {
        let valid = b"{\"control\":\"cancel\",\"conversation_id\":\"abc\"}\n";
        let got = read_capped_socket_line(io::Cursor::new(valid), 128).unwrap();
        assert_eq!(got.as_deref(), Some("{\"control\":\"cancel\",\"conversation_id\":\"abc\"}\n"));

        assert_eq!(
            read_capped_socket_line(io::Cursor::new(b""), 128).unwrap(),
            None
        );

        let oversized = vec![b'x'; 200];
        let err = read_capped_socket_line(io::Cursor::new(oversized), 128).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn cli_cleanup_rate_limit_and_turn_cap() {
        assert_eq!(MAX_TURNS_PER_SESSION, 24);
        assert!(should_run_cli_cleanup(None, 1000));
        assert!(!should_run_cli_cleanup(Some(1000), 1000 + CLI_CLEANUP_INTERVAL_SECS - 1));
        assert!(should_run_cli_cleanup(Some(1000), 1000 + CLI_CLEANUP_INTERVAL_SECS));
    }

    #[test]
    fn ensure_warm_rate_limits_and_skips_when_slot_0_busy() {
        let mut q = QueueState::default();
        assert!(q.maybe_bump_ensure_warm(1000));
        assert_eq!(q.ensure_warm_epoch, 1);
        assert!(!q.maybe_bump_ensure_warm(1000 + ENSURE_WARM_COOLDOWN_SECS - 1));
        q.slot_busy[0] = true;
        assert!(!q.maybe_bump_ensure_warm(1000 + ENSURE_WARM_COOLDOWN_SECS + 5));
        q.slot_busy[0] = false;
        assert!(q.maybe_bump_ensure_warm(1000 + ENSURE_WARM_COOLDOWN_SECS));
        assert_eq!(q.ensure_warm_epoch, 2);
    }

    #[test]
    fn cancel_nudges_ensure_warm_for_pre_invocation_prewarm() {
        let q = SharedQueue::new();
        q.cancel("conv-prewarm-test");
        let st = q.state.lock().unwrap();
        assert_eq!(st.ensure_warm_epoch, 1);
        assert_eq!(st.generations.get("conv-prewarm-test").copied(), Some(1));
    }
}
