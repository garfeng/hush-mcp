use crate::denoise::{process_output, OutputRequest};
use crate::error::ApiError;
use crate::shell::{kill_process_tree, spawn_shell_child, ShellExecRequest, SpawnedShell};
use crate::types::{ExecContext, GlobalOptions};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_RUNNING_JOBS: usize = 16;
const MAX_STORED_JOBS: usize = 64;
const MAX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;
const LIVE_TAIL_CAP: usize = 120;
const DEFAULT_BG_TIMEOUT_SEC: i64 = 600;
const MAX_WAIT_POLL_SEC: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited,
    TimedOut,
    Killed,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Exited => "exited",
            JobStatus::TimedOut => "timed_out",
            JobStatus::Killed => "killed",
        }
    }
    pub fn is_done(&self) -> bool { !matches!(self, JobStatus::Running) }
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub elapsed_ms: i64,
    pub history_id: String,
    pub output: String,
}

struct JobState {
    status: JobStatus,
    exit_code: Option<i32>,
    duration_ms: i64,
    live_tail: VecDeque<String>,
    final_output: Option<String>,
    history_id: String,
}

struct JobEntry {
    id: String,
    session_id: String,
    command: String,
    cwd: PathBuf,
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    state: Arc<(Mutex<JobState>, Condvar)>,
}

impl JobEntry {
    fn snapshot(&self, tail_lines: usize) -> JobSnapshot {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_ms = if st.status.is_done() { st.duration_ms } else { self.started_at.elapsed().as_millis() as i64 };
        let output = if let Some(ref fin) = st.final_output {
            fin.clone()
        } else {
            let n = if tail_lines == 0 { 40 } else { tail_lines };
            let skip = st.live_tail.len().saturating_sub(n);
            st.live_tail.iter().skip(skip).cloned().collect::<Vec<_>>().join("\n")
        };
        JobSnapshot {
            id: self.id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            status: st.status,
            exit_code: st.exit_code,
            elapsed_ms,
            history_id: st.history_id.clone(),
            output,
        }
    }
}

pub struct JobManager {
    seq: AtomicU64,
    jobs: Mutex<HashMap<String, Arc<JobEntry>>>,
}

impl Default for JobManager {
    fn default() -> Self { Self::new() }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        if let Ok(map) = self.jobs.lock() {
            for entry in map.values() {
                entry.cancel.store(true, Ordering::SeqCst);
            }
        }
    }
}

fn spawn_line_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    state: Arc<(Mutex<JobState>, Condvar)>,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let Some(r) = pipe else { return Vec::new() };
        let mut reader = BufReader::new(r);
        let mut buf = Vec::new();
        let mut line = Vec::new();
        let mut truncated = false;
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if buf.len() < MAX_CAPTURE_BYTES {
                        let take = line.len().min(MAX_CAPTURE_BYTES - buf.len());
                        buf.extend_from_slice(&line[..take]);
                        if take < line.len() { truncated = true; }
                    } else {
                        truncated = true;
                    }
                    let text = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
                    let (lock, _) = &*state;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if st.live_tail.len() >= LIVE_TAIL_CAP { st.live_tail.pop_front(); }
                    st.live_tail.push_back(text);
                }
            }
        }
        if truncated {
            buf.extend_from_slice(b"\n... [output exceeded 32 MB capture limit; remaining bytes discarded]\n");
        }
        buf
    })
}

impl JobManager {
    pub fn new() -> Self {
        Self { seq: AtomicU64::new(1), jobs: Mutex::new(HashMap::new()) }
    }

    pub fn start(
        &self,
        session_id: &str,
        ctx: &ExecContext,
        req: &ShellExecRequest,
        wait_sec: u64,
    ) -> Result<JobSnapshot, ApiError> {
        {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let running = map.values().filter(|e| !e.state.0.lock().unwrap_or_else(|x| x.into_inner()).status.is_done()).count();
            if running >= MAX_RUNNING_JOBS {
                return Err(ApiError::new("RESOURCE_EXHAUSTED", format!("too many running background jobs (max {})", MAX_RUNNING_JOBS)));
            }
            if map.len() >= MAX_STORED_JOBS {
                let mut done: Vec<(String, Instant)> = map.iter()
                    .filter(|(_, e)| e.state.0.lock().unwrap_or_else(|x| x.into_inner()).status.is_done())
                    .map(|(k, e)| (k.clone(), e.started_at))
                    .collect();
                done.sort_by_key(|(_, t)| *t);
                for (k, _) in done.into_iter().take(map.len() - MAX_STORED_JOBS + 1) {
                    map.remove(&k);
                }
            }
        }

        let SpawnedShell { mut child, cwd, .. } = spawn_shell_child(ctx, req)?;
        let id = format!("job_{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new((
            Mutex::new(JobState {
                status: JobStatus::Running,
                exit_code: None,
                duration_ms: 0,
                live_tail: VecDeque::new(),
                final_output: None,
                history_id: String::new(),
            }),
            Condvar::new(),
        ));
        let entry = Arc::new(JobEntry {
            id: id.clone(),
            session_id: session_id.to_string(),
            command: req.command.clone(),
            cwd: cwd.clone(),
            started_at: Instant::now(),
            cancel: cancel.clone(),
            state: state.clone(),
        });
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), entry.clone());

        let timeout_sec = req
            .timeout_sec
            .filter(|&t| t >= 0)
            .or_else(|| (ctx.opts.job_timeout >= 0).then_some(ctx.opts.job_timeout))
            .unwrap_or(DEFAULT_BG_TIMEOUT_SEC);
        let opts: GlobalOptions = ctx.opts.clone();
        let cmd_str = req.command.clone();
        let cwd_str = cwd.display().to_string();
        let st_clone = state.clone();
        let cancel_clone = cancel.clone();

        thread::spawn(move || {
            let start = Instant::now();
            let out_h = spawn_line_reader(child.stdout.take(), st_clone.clone());
            let err_h = spawn_line_reader(child.stderr.take(), st_clone.clone());
            let deadline = (timeout_sec > 0).then(|| start + Duration::from_secs(timeout_sec as u64));

            let (mut status, mut poll_ms) = (JobStatus::Exited, 2u64);
            let exit_code: i32 = loop {
                if cancel_clone.load(Ordering::Relaxed) {
                    status = JobStatus::Killed;
                    kill_process_tree(&mut child);
                    break 130;
                }
                match child.try_wait() {
                    Ok(Some(s)) => break s.code().unwrap_or(1),
                    Ok(None) => {
                        if deadline.is_some_and(|dl| Instant::now() >= dl) {
                            status = JobStatus::TimedOut;
                            kill_process_tree(&mut child);
                            break 124;
                        }
                        thread::sleep(Duration::from_millis(poll_ms));
                        poll_ms = (poll_ms * 2).min(25);
                    }
                    Err(_) => break 1,
                }
            };

            let stdout = String::from_utf8_lossy(&out_h.join().unwrap_or_default()).into_owned();
            let stderr = String::from_utf8_lossy(&err_h.join().unwrap_or_default()).into_owned();
            let duration_ms = start.elapsed().as_millis() as i64;
            let processed = process_output(OutputRequest {
                command: &cmd_str, stdout: &stdout, stderr: &stderr, cwd: &cwd_str,
                exit_code, duration_ms, builtin: false, opts: &opts, source_tag: "mcp", record_stats: true,
            });

            let (lock, cvar) = &*st_clone;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.status = status;
            st.exit_code = Some(exit_code);
            st.duration_ms = duration_ms;
            st.final_output = Some(processed.text);
            st.history_id = processed.history_id;
            cvar.notify_all();
        });

        if wait_sec > 0 {
            let (lock, cvar) = &*entry.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let dl = Instant::now() + Duration::from_secs(wait_sec.min(MAX_WAIT_POLL_SEC));
            while !st.status.is_done() {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else { break };
                let (guard, res) = cvar.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
                st = guard;
                if res.timed_out() { break; }
            }
        }
        Ok(entry.snapshot(40))
    }

    pub fn status(&self, job_id: &str, wait_sec: u64, tail_lines: usize) -> Result<JobSnapshot, ApiError> {
        let entry = self.jobs.lock().unwrap_or_else(|e| e.into_inner())
            .get(job_id).cloned()
            .ok_or_else(|| ApiError::not_found(format!("background job not found: {}", job_id)))?;
        if wait_sec > 0 {
            let (lock, cvar) = &*entry.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let dl = Instant::now() + Duration::from_secs(wait_sec.min(MAX_WAIT_POLL_SEC));
            while !st.status.is_done() {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else { break };
                let (guard, res) = cvar.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
                st = guard;
                if res.timed_out() { break; }
            }
        }
        Ok(entry.snapshot(tail_lines))
    }

    pub fn kill(&self, job_id: &str) -> Result<JobSnapshot, ApiError> {
        let entry = self.jobs.lock().unwrap_or_else(|e| e.into_inner())
            .get(job_id).cloned()
            .ok_or_else(|| ApiError::not_found(format!("background job not found: {}", job_id)))?;
        entry.cancel.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*entry.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let dl = Instant::now() + Duration::from_secs(2);
        while !st.status.is_done() {
            let Some(rem) = dl.checked_duration_since(Instant::now()) else { break };
            let (guard, res) = cvar.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
            st = guard;
            if res.timed_out() { break; }
        }
        drop(st);
        Ok(entry.snapshot(40))
    }

    pub fn list(&self, session_id: Option<&str>) -> Vec<JobSnapshot> {
        let entries: Vec<Arc<JobEntry>> = self.jobs.lock().unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|e| session_id.is_none_or(|sid| e.session_id == sid))
            .cloned()
            .collect();
        let mut snaps: Vec<JobSnapshot> = entries.into_iter().map(|e| e.snapshot(0)).collect();
        snaps.sort_by(|a, b| a.id.cmp(&b.id));
        snaps
    }

    pub fn kill_session_jobs(&self, session_id: &str) {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for entry in map.values() {
            if entry.session_id == session_id {
                entry.cancel.store(true, Ordering::SeqCst);
            }
        }
    }
}
