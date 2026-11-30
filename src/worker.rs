use crate::config::load_config;
use crate::hook::{
    append_log, build_prompt, clean_suggestion, extract_recent_dialogue, resolve_agy_bin,
    resolve_conversation_meta, INTERNAL_ENV,
};
use crate::state::{cache_dir, clear_suggestion, now_secs, save_suggestion, SuggestionEntry};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

const MAX_TURNS_PER_SESSION: usize = 20;

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerJob {
    pub conversation_id: String,
    pub transcript_path: String,
    #[serde(default)]
    pub workspace_paths: Vec<String>,
    #[serde(default)]
    pub cwd: String,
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

struct WarmAgy {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    turns: usize,
    model: String,
}

impl WarmAgy {
    fn spawn() -> Option<Self> {
        let agy_bin = resolve_agy_bin();
        let model = load_config().model;
        let mut child = Command::new(&agy_bin)
            .current_dir("/tmp")
            .env(INTERNAL_ENV, "1")
            .args([
                "--model",
                &model,
                "--disable-slash-commands",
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
        let stdout = BufReader::new(child.stdout.take()?);
        let mut w = Self {
            child,
            stdin,
            stdout,
            turns: 0,
            model: model.clone(),
        };

        // Pre-warm runtime + prompt cache immediately so first real turn is ~1.5s
        let _ = w.ask("Reply with ONLY the word: ready");
        append_log(&format!("warm worker ready (model={})", model));
        Some(w)
    }

    fn ask(&mut self, prompt: &str) -> Option<String> {
        let payload = serde_json::json!({
            "event": "user",
            "message": { "content": prompt }
        })
        .to_string();

        if writeln!(self.stdin, "{}", payload).is_err() || self.stdin.flush().is_err() {
            return None;
        }

        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).ok()?;
            if n == 0 {
                return None; // EOF / child exited
            }
            let Ok(env) = serde_json::from_str::<StreamEnvelope>(&line) else {
                continue;
            };
            if env.event == "result" {
                self.turns += 1;
                let res = env.result?;
                if res.status == "SUCCESS" {
                    return Some(res.response);
                }
                return None;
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
    let meta = match resolve_conversation_meta(&job.conversation_id) {
        Err(()) => {
            append_log(&format!("skip subagent conversation {}", job.conversation_id));
            return;
        }
        Ok(m) => m,
    };

    let window_title = meta
        .as_ref()
        .and_then(|m| m.title.clone())
        .or_else(crate::ax::get_active_window_title);

    let mut cands: Vec<&str> = job.workspace_paths.iter().map(String::as_str).collect();
    if !job.cwd.is_empty() {
        cands.push(&job.cwd);
    }
    if let Some(ref m) = meta {
        cands.push(&m.project_id);
        cands.push(&m.workspace_uris);
    }
    if let Some(ref t) = window_title {
        cands.push(t);
    }
    if cfg.is_project_disabled(&cands) {
        let _ = clear_suggestion(&job.conversation_id, window_title.as_deref());
        append_log(&format!(
            "skip disabled project [warm] ({:?})",
            window_title
        ));
        return;
    }

    let Some(snap) = extract_recent_dialogue(&job.transcript_path) else {
        append_log(&format!(
            "worker: no dialogue found in {}",
            job.transcript_path
        ));
        return;
    };

    let prompt = build_prompt(&snap, true);

    // Ensure warm child exists, matches current configured model, and hasn't exceeded turn limit
    if warm
        .as_ref()
        .map(|w| w.turns >= MAX_TURNS_PER_SESSION || w.model != cfg.model)
        .unwrap_or(true)
    {
        *warm = WarmAgy::spawn();
    }

    let mut raw_resp = warm.as_mut().and_then(|w| w.ask(&prompt));
    if raw_resp.is_none() {
        // Retry once with a fresh warm child
        append_log("warm worker respawning after error/EOF");
        *warm = WarmAgy::spawn();
        raw_resp = warm.as_mut().and_then(|w| w.ask(&prompt));
    }

    // Discard stale suggestion if user already sent a newer message
    if let Some(after) = extract_recent_dialogue(&job.transcript_path) {
        if after.user_turn_count > snap.user_turn_count {
            append_log(&format!(
                "discard stale suggestion for {:?} (user already sent turn {})",
                window_title, after.user_turn_count
            ));
            return;
        }
    }

    let Some(stdout) = raw_resp else {
        append_log(&format!("warm worker failed for {:?}", window_title));
        return;
    };

    if let Some(suggestion) = clean_suggestion(&stdout) {
        let entry = SuggestionEntry {
            text: suggestion.clone(),
            conversation_id: job.conversation_id.clone(),
            window_title: window_title.clone(),
            updated_at: now_secs(),
        };
        if let Err(e) = save_suggestion(entry) {
            append_log(&format!("save_suggestion error: {}", e));
        } else {
            append_log(&format!(
                "saved suggestion [warm] ({:?}): {:?}",
                window_title, suggestion
            ));
        }
    } else {
        let _ = clear_suggestion(&job.conversation_id, window_title.as_deref());
        append_log(&format!(
            "cleared/no suggestion [warm] for {:?} (raw: {:?})",
            window_title,
            stdout.trim()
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

        // Pre-warm `agy` right away so the first prompt is already fast
        let mut warm = WarmAgy::spawn();

        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(job) = serde_json::from_str::<WorkerJob>(&line) {
                    process_job(&mut warm, &job);
                }
            }
        }
    });
}
