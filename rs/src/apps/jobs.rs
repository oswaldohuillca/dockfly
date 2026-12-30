//! The console and scheduled jobs (Go's `jobs.go`).

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::io::AsyncWrite;
use tokio::time::Instant;

use super::{ExecResult, Manager, Schedule};
use crate::docker::{self, Docker};
use crate::store::go_time::GoTime;
use crate::store::{self, AppJob};

/// Limits of a scheduled job (looser than the console's: a job may well be a long import).
pub const JOB_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const JOB_MAX_OUTPUT: usize = 64 << 10;
/// The result is saved even when the panel shuts down, within this time.
const SAVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a command in an app's container did not give a result.
#[derive(Debug)]
pub enum ExecError {
    /// The app has no container yet to run anything in.
    NotDeployed,
    /// It ran out of time; what it printed until then.
    Timeout(ExecResult),
    Docker(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::NotDeployed => f.write_str("the app is not deployed"),
            ExecError::Timeout(_) => f.write_str("context deadline exceeded"),
            ExecError::Docker(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for ExecError {}

/// Keeps at most `max` bytes of the output and remembers whether it went over. Shared by the
/// command's stdout and stderr, which arrive in the order they were written.
#[derive(Clone)]
struct Capped(Arc<Mutex<CappedBuf>>);

struct CappedBuf {
    buf: Vec<u8>,
    max: usize,
    truncated: bool,
}

impl Capped {
    fn new(max: usize) -> Capped {
        Capped(Arc::new(Mutex::new(CappedBuf { buf: Vec::new(), max, truncated: false })))
    }

    /// Empties the output (the `truncated` mark stays, as Go's `Buffer.Reset`).
    fn reset(&self) {
        self.0.lock().unwrap().buf.clear();
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap().buf).into_owned()
    }

    fn truncated(&self) -> bool {
        self.0.lock().unwrap().truncated
    }
}

impl AsyncWrite for Capped {
    /// Accepts everything, also what it drops, so that the command does not block.
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let mut b = self.0.lock().unwrap();
        let room = b.max.saturating_sub(b.buf.len());
        if data.len() > room {
            b.truncated = true;
        }
        b.buf.extend_from_slice(&data[..data.len().min(room)]);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The runtime error raised when the image ships no sh (distroless, scratch): the command never
/// even started.
pub fn no_shell(code: i64, output: &str) -> bool {
    (code == 126 || code == 127) && output.contains(r#"exec: "sh": executable file not found"#)
}

/// One run of `cmd`; `None` when the deadline passed first.
async fn exec_once(dc: &Docker, container: &str, cmd: &[String], out: &Capped, deadline: Instant) -> Option<Result<i64, docker::Error>> {
    let (mut stdout, mut stderr) = (out.clone(), out.clone());
    let run = dc.exec_stream(container, cmd, None::<tokio::io::Empty>, &mut stdout, &mut stderr);
    tokio::time::timeout_at(deadline, run).await.ok()
}

/// The exit code and output a job's run leaves, with Go's notes appended: what it printed is
/// kept also when it failed.
fn job_outcome(res: ExecResult, err: Option<ExecError>) -> (i64, String) {
    let mut output = res.output;
    if res.truncated {
        output += "\n… output truncated: it was too long\n";
    }
    match err {
        None => (res.exit_code, output),
        Some(ExecError::Timeout(_)) => (-1, output + "\nThe job went over its time limit and was stopped.\n"),
        Some(e) => (-1, format!("{output}\nIt could not be run: {e}\n")),
    }
}

impl Manager {
    /// Runs `command` with sh (or directly, if the image has no sh) in the app's current
    /// container, with a maximum time and a maximum output.
    pub async fn exec(&self, app: &store::App, command: &str, timeout: Duration, max_output: usize) -> Result<ExecResult, ExecError> {
        match self.exec_output(app, command, timeout, max_output).await {
            (res, None) => Ok(res),
            (_, Some(e)) => Err(e),
        }
    }

    /// Same, also giving what the command printed when it failed (Go returns both).
    async fn exec_output(&self, app: &store::App, command: &str, timeout: Duration, max_output: usize) -> (ExecResult, Option<ExecError>) {
        let container = app.current.as_ref().map(|c| c.container.as_str()).filter(|c| !c.is_empty());
        let (Some(dc), Some(container)) = (self.docker_for(app), container) else {
            return (ExecResult::default(), Some(ExecError::NotDeployed));
        };
        let deadline = Instant::now() + timeout;
        let out = Capped::new(max_output);
        let sh = ["sh".to_string(), "-c".to_string(), command.to_string()];
        let mut ran = exec_once(&dc, container, &sh, &out, deadline).await;
        let direct = matches!(&ran, Some(Ok(code)) if no_shell(*code, &out.text()));
        if direct {
            // shortcut: with no sh the command is split on spaces, so quotes do not group; parse
            // it properly only if someone needs it.
            out.reset();
            let words: Vec<String> = command.split_whitespace().map(String::from).collect();
            ran = exec_once(&dc, container, &words, &out, deadline).await;
        }
        let res = |exit_code| ExecResult { exit_code, output: out.text(), truncated: out.truncated(), no_shell: direct };
        match ran {
            None => (res(0), Some(ExecError::Timeout(res(0)))),
            Some(Err(e)) => (res(0), Some(ExecError::Docker(e.to_string()))),
            Some(Ok(code)) => (res(code), None),
        }
    }

    /// Runs a job right now and stores its result; nothing if it is already running. The run
    /// goes on, and its result is saved, even if the caller stops waiting.
    pub async fn run_job(self: Arc<Self>, job: AppJob) {
        if !self.jobs.lock().unwrap().insert(job.id) {
            return;
        }
        let me = self.clone();
        let run = tokio::spawn(async move {
            let _running = Running(&me, job.id);
            let st = &me.cfg.store;
            let _ = st.start_app_job(job.id, GoTime::now()).await;
            let (app, (res, err)) = match st.get_app(job.app_id).await {
                Ok(Some(app)) => {
                    let ran = me.exec_output(&app, &job.command, JOB_TIMEOUT, JOB_MAX_OUTPUT).await;
                    (Some(app), ran)
                }
                // Go's `store.ErrNotFound` text.
                Ok(None) => (None, (ExecResult::default(), Some(ExecError::Docker("not found".into())))),
                Err(e) => (None, (ExecResult::default(), Some(ExecError::Docker(e.to_string())))),
            };
            let (code, output) = job_outcome(res, err);
            let _ = tokio::time::timeout(SAVE_TIMEOUT, st.finish_app_job(job.id, code, &output)).await;
            if code != 0
                && let (Some(app), Some(hooks)) = (app, me.hooks.get().cloned())
            {
                // Notifications must never hold up the job.
                tokio::spawn(async move { hooks.on_job_failed(&app, &job, code).await });
            }
        });
        let _ = run.await;
    }

    /// Fires the scheduled jobs every minute: the enabled ones whose cron expression (in UTC)
    /// matches. Runs until the process ends.
    pub async fn run_jobs(self: Arc<Self>) {
        // A sleep that wakes a little early must not run a minute's jobs twice.
        let mut last = None;
        loop {
            let now = Utc::now();
            let into_minute = Duration::from_secs(now.timestamp().rem_euclid(60) as u64) + Duration::from_nanos(now.timestamp_subsec_nanos().into());
            tokio::time::sleep(Duration::from_secs(60).saturating_sub(into_minute)).await;
            let ts = Utc::now().timestamp();
            let Some(minute) = DateTime::<Utc>::from_timestamp(ts - ts.rem_euclid(60), 0) else { continue };
            if last.is_some_and(|last| minute <= last) {
                continue;
            }
            last = Some(minute);
            self.run_due_jobs(minute).await;
        }
    }

    /// Starts the jobs due in `minute` and returns their ids. Those of stopped or undeployed apps
    /// are skipped without counting as a failure.
    pub async fn run_due_jobs(self: &Arc<Self>, minute: DateTime<Utc>) -> Vec<i64> {
        let st = &self.cfg.store;
        let Ok(jobs) = st.enabled_app_jobs().await else { return Vec::new() };
        let mut started = Vec::new();
        for job in jobs {
            if !Schedule::parse(&job.schedule).is_ok_and(|s| s.matches(minute)) {
                continue;
            }
            match st.get_app(job.app_id).await {
                Ok(Some(app)) if !app.stopped && app.current.is_some() => {}
                _ => continue,
            }
            started.push(job.id);
            tokio::spawn(self.clone().run_job(job));
        }
        started
    }
}

/// Takes a job off the running set when its run ends, also on a panic.
struct Running<'a>(&'a Manager, i64);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.jobs.lock().unwrap().remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_shell_like_go() {
        let missing = "OCI runtime exec failed: exec failed: unable to start container process: exec: \"sh\": executable file not found in $PATH\r\n";
        assert!(no_shell(127, missing), "an image with no sh must be recognised");
        assert!(!no_shell(127, "sh: 1: foo: not found\n"), "a missing command is not an image without sh");
        assert!(!no_shell(0, missing), "one that finished fine is not an image without sh");
    }

    #[test]
    fn job_output_notes_like_go() {
        let res = |output: &str, truncated| ExecResult { exit_code: 3, output: output.into(), truncated, no_shell: false };
        assert_eq!(job_outcome(res("hi\n", false), None), (3, "hi\n".into()));
        assert_eq!(job_outcome(res("hi", true), None), (3, "hi\n… output truncated: it was too long\n".into()));
        assert_eq!(
            job_outcome(res("partial", true), Some(ExecError::Timeout(res("partial", true)))),
            (-1, "partial\n… output truncated: it was too long\n\nThe job went over its time limit and was stopped.\n".into())
        );
        assert_eq!(job_outcome(ExecResult::default(), Some(ExecError::NotDeployed)), (-1, "\nIt could not be run: the app is not deployed\n".into()));
        // What it printed before Docker failed is kept, with the truncation note in front.
        assert_eq!(
            job_outcome(res("half", true), Some(ExecError::Docker("unexpected EOF".into()))),
            (-1, "half\n… output truncated: it was too long\n\nIt could not be run: unexpected EOF\n".into())
        );
    }

    #[tokio::test]
    async fn capped_output() {
        use tokio::io::AsyncWriteExt;
        let out = Capped::new(5);
        let (mut a, mut b) = (out.clone(), out.clone());
        a.write_all(b"abc").await.unwrap();
        b.write_all(b"defg").await.unwrap();
        assert_eq!((out.text(), out.truncated()), ("abcde".to_string(), true));
        out.reset();
        assert_eq!((out.text(), out.truncated()), (String::new(), true));
    }
}
