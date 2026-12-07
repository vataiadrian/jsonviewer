//! Parent side: starts `EXE --jq-worker`, confines it, sends the job, turns its messages into
//! [`QueryEvent`]s, enforces the output caps and classifies how it ended.
//!
//! Threads: `jv-jq-send` writes the job and then holds stdin open (dropping the handle closes
//! it); `jv-jq` reads stdout; `jv-jq-err` collects the start of stderr.

use super::proto::{self, Job, Msg, Output, Progress, Sink, SinkFormat};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// Stderr kept for classifying a crash.
const STDERR_KEEP: usize = 16 << 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The program ran to its end (`halt`: stopped by `halt` / `halt(n)`).
    Done {
        halt: Option<i32>,
    },
    CompileError(String),
    /// Uncaught jq error or unusable input; outputs before it are valid.
    Error(String),
    Cancelled,
    /// Recursion in the query (or the input) exhausted the stack; the worker died.
    StackOverflow,
    /// The worker hit its memory limit and died.
    MemoryLimit(u64),
    /// Anything else: exit status and the end of stderr.
    Crashed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryEvent {
    Compiled {
        micros: u64,
    },
    Progress(Progress),
    Output(Output),
    /// Outputs beyond the caps: counted, not stored.
    Dropped(u64),
    RecordError {
        offset: u64,
        msg: String,
    },
    Finished(Outcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// Outputs delivered with text.
    pub outputs: u64,
    /// Total text bytes delivered.
    pub text_bytes: u64,
}

const R_NONE: u8 = 0;
const R_CANCEL: u8 = 1;
const R_MEMORY: u8 = 2;
const R_PROTOCOL: u8 = 3;

/// A running query. Dropping it kills the worker.
pub struct QueryHandle {
    pub events: Receiver<QueryEvent>,
    child: Arc<Mutex<Child>>,
    reason: Arc<AtomicU8>,
    /// Dropping the sender releases `jv-jq-send`, which closes the worker's stdin.
    _hold: Sender<()>,
    #[cfg(windows)]
    _job: super::sandbox::JobGuard,
}

impl QueryHandle {
    /// Kills the worker at once; the outcome arrives as `Finished(Cancelled)`.
    pub fn cancel(&self) {
        kill(&self.child, &self.reason, R_CANCEL);
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.lock().ok().map(|c| c.id())
    }
}

impl Drop for QueryHandle {
    fn drop(&mut self) {
        kill(&self.child, &self.reason, R_CANCEL);
    }
}

fn kill(child: &Mutex<Child>, reason: &AtomicU8, why: u8) {
    let _ = reason.compare_exchange(R_NONE, why, Ordering::SeqCst, Ordering::SeqCst);
    if let Ok(mut c) = child.lock() {
        let _ = c.kill();
    }
}

/// Removes a scratch file when dropped.
struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// First choice of the scratch file of an export to `target`: `name.ext.tmp` beside it (a
/// numbered one if that exists, see [`crate::edit::target::create_scratch`]).
pub fn export_tmp(target: &Path) -> PathBuf {
    let mut tmp: PathBuf = target.as_os_str().to_owned().into();
    tmp.set_extension(match target.extension() {
        Some(e) => format!("{}.tmp", e.to_string_lossy()),
        None => "tmp".into(),
    });
    tmp
}

/// Starts the worker (`exe --jq-worker`) for `job`. `notify` is called after every event.
///
/// The worker writes and syncs `job.sink`, if any. With `export`, the sink goes to
/// a new scratch file beside it (JSON Lines if the job has no sink format) and is renamed to `export` only when
/// the run ends with `Done`. Without it the sink file is the caller's after `Done` (it reads and
/// removes it). Either way the file is removed when the run ends any other way.
pub fn spawn(
    exe: &Path,
    mut job: Job,
    caps: Caps,
    export: Option<PathBuf>,
    notify: impl Fn() + Send + Sync + 'static,
) -> io::Result<QueryHandle> {
    if let Some(target) = &export {
        let format = job.sink.take().map_or(SinkFormat::Lines, |s| s.format);
        // Reserved here, never an existing file: `name.ext.tmp` may be the open document.
        let (path, file) = crate::edit::target::create_scratch(target)?;
        drop(file);
        job.sink = Some(Sink { path, format });
    }
    let sink_file = job.sink.as_ref().map(|s| s.path.clone());
    // Until the run's thread owns it, a failed start removes the reserved scratch file.
    let mut scratch = RemoveOnDrop(export.as_ref().and(sink_file.clone()));
    // The index snapshot is the worker's to read: removed when the run ends, also when it
    // cannot start (the guard drops) or is cancelled (the worker is killed).
    let index_file = RemoveOnDrop(job.index.clone());
    let mut cmd = Command::new(exe);
    cmd.arg("--jq-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    cmd.env("MALLOC_ARENA_MAX", "2");
    let mut child = cmd.spawn()?;
    // Confine before the worker gets its job: until then it only waits on stdin.
    #[cfg(windows)]
    let job_guard = match super::sandbox::JobGuard::confine(&child, job.limits.memory) {
        Ok(g) => g,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("the worker's pipes are missing"));
    };
    let child = Arc::new(Mutex::new(child));
    let reason = Arc::new(AtomicU8::new(R_NONE));
    let memory = job.limits.memory;
    let (tx, rx) = unbounded();
    let (hold_tx, hold_rx) = crossbeam_channel::bounded::<()>(0);
    let notify = Arc::new(notify);

    std::thread::Builder::new()
        .name("jv-jq-send".into())
        .spawn(move || {
            // A write error means the worker is already gone; the reader reports why.
            if proto::write_job(&mut stdin, &job).is_ok() {
                let _ = hold_rx.recv(); // until the handle drops
            }
            drop(stdin);
        })?;
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let err_thread = {
        let err_buf = err_buf.clone();
        std::thread::Builder::new()
            .name("jv-jq-err".into())
            .spawn(move || {
                let mut b = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut v) = err_buf.lock()
                        && v.len() < STDERR_KEEP
                    {
                        v.extend_from_slice(b.get(..n).unwrap_or(&[]));
                    }
                }
            })?
    };
    {
        let (child, reason) = (child.clone(), reason.clone());
        std::thread::Builder::new()
            .name("jv-jq".into())
            .spawn(move || {
                let send = |ev: QueryEvent| {
                    let _ = tx.send(ev);
                    notify();
                };
                let end = pump(stdout, caps, memory, &child, &reason, &send);
                let _ = err_thread.join();
                let status = child.lock().ok().and_then(|mut c| c.wait().ok());
                drop(index_file);
                let stderr = err_buf
                    .lock()
                    .map(|v| String::from_utf8_lossy(&v).into_owned())
                    .unwrap_or_default();
                let mut outcome =
                    classify(end, reason.load(Ordering::SeqCst), memory, status, &stderr);
                // The worker has exited: nothing holds the file any more.
                if let Some(tmp) = &sink_file {
                    if !matches!(outcome, Outcome::Done { .. }) {
                        let _ = std::fs::remove_file(tmp);
                    } else if let Some(target) = &export
                        && let Err(e) = std::fs::rename(tmp, target)
                    {
                        let _ = std::fs::remove_file(tmp);
                        outcome = Outcome::Error(format!(
                            "cannot rename the export to {}: {e}",
                            target.display()
                        ));
                    }
                }
                send(QueryEvent::Finished(outcome));
            })?;
    }
    scratch.0 = None;
    Ok(QueryHandle {
        events: rx,
        child,
        reason,
        _hold: hold_tx,
        #[cfg(windows)]
        _job: job_guard,
    })
}

/// What the message stream said before it ended.
enum End {
    Done {
        halt: Option<i32>,
        error: Option<String>,
    },
    CompileError(String),
    /// EOF or a broken stream without `Done`.
    Cut,
}

fn pump(
    mut stdout: impl Read,
    caps: Caps,
    memory: u64,
    child: &Mutex<Child>,
    reason: &AtomicU8,
    send: &impl Fn(QueryEvent),
) -> End {
    let mut stdout = io::BufReader::with_capacity(256 << 10, &mut stdout);
    let (mut delivered, mut text_bytes, mut compile_error) = (0u64, 0u64, None);
    loop {
        let frame = match proto::read_frame(&mut stdout) {
            Ok(Some(f)) => f,
            Ok(None) => return End::Cut,
            Err(e) => {
                if e.kind() == io::ErrorKind::InvalidData {
                    kill(child, reason, R_PROTOCOL);
                }
                return End::Cut;
            }
        };
        let msg = match proto::decode_msg(frame.0, &frame.1) {
            Ok(m) => m,
            Err(_) => {
                kill(child, reason, R_PROTOCOL);
                return End::Cut;
            }
        };
        match msg {
            Msg::Compiled { micros } => send(QueryEvent::Compiled { micros }),
            Msg::CompileError(e) => compile_error = Some(e),
            Msg::Progress(p) => {
                // Soft limit for platforms without a hard one (macOS); a second line elsewhere.
                if cfg!(not(windows)) && p.rss > memory + (64 << 20) {
                    kill(child, reason, R_MEMORY);
                }
                send(QueryEvent::Progress(p));
            }
            Msg::Output(o) => {
                let n = o.text.len() as u64;
                if delivered < caps.outputs && text_bytes + n <= caps.text_bytes {
                    delivered += 1;
                    text_bytes += n;
                    send(QueryEvent::Output(o));
                } else {
                    send(QueryEvent::Dropped(1));
                }
            }
            Msg::RecordError { offset, msg } => send(QueryEvent::RecordError { offset, msg }),
            Msg::Done { halt, error } => {
                return match compile_error {
                    Some(e) => End::CompileError(e),
                    None => End::Done { halt, error },
                };
            }
        }
    }
}

fn classify(
    end: End,
    reason: u8,
    memory: u64,
    status: Option<std::process::ExitStatus>,
    stderr: &str,
) -> Outcome {
    match end {
        End::Done { halt, error: None } => return Outcome::Done { halt },
        End::Done { error: Some(e), .. } => return Outcome::Error(e),
        End::CompileError(e) => return Outcome::CompileError(e),
        End::Cut => {}
    }
    match reason {
        R_CANCEL => return Outcome::Cancelled,
        R_MEMORY => return Outcome::MemoryLimit(memory),
        R_PROTOCOL => return Outcome::Crashed("protocol violation".into()),
        _ => {}
    }
    #[cfg(windows)]
    const STACK_CODES: &[i32] = &[0xC00000FDu32 as i32];
    #[cfg(not(windows))]
    const STACK_CODES: &[i32] = &[];
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.and_then(|s| s.signal())
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let code = status.and_then(|s| s.code());
    if stderr.contains("has overflowed its stack") || code.is_some_and(|c| STACK_CODES.contains(&c))
    {
        return Outcome::StackOverflow;
    }
    if stderr.contains("memory allocation of") || stderr.contains("out of memory") {
        return Outcome::MemoryLimit(memory);
    }
    let tail: String = {
        let t = stderr.trim();
        let start = t.len().saturating_sub(400);
        let mut s = start;
        while !t.is_char_boundary(s) {
            s += 1;
        }
        t.get(s..).unwrap_or("").to_owned()
    };
    let how = match (code, signal) {
        (Some(c), _) => format!("exit code {c:#x}"),
        (None, Some(s)) => format!("signal {s}"),
        _ => "unknown exit".into(),
    };
    Outcome::Crashed(if tail.is_empty() {
        how
    } else {
        format!("{how}: {tail}")
    })
}
