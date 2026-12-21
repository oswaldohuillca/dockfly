//! Commands in containers and resource usage (Go's `exec.go` and the usage half of `apps.go`).

use std::pin::pin;

use bollard::container::LogOutput;
use bollard::exec::{StartExecOptions, StartExecResults};
use bollard::models::{ContainerCpuStats, ContainerStatsResponse, ExecConfig};
use bollard::query_parameters::StatsOptions;
use futures_util::{FutureExt, StreamExt};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::{Docker, Error, go_float};

/// A container's consumption right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct ContainerUsage {
    /// Over every core of the server: 100 = all of them busy.
    #[serde(serialize_with = "go_float")]
    pub cpu_percent: f64,
    pub mem_used: u64,
    /// Its limit or, when it has none, the server's memory.
    pub mem_limit: u64,
}

/// The usage `docker stats` shows for one sample.
pub(super) fn usage(s: &ContainerStatsResponse) -> ContainerUsage {
    let mem = s.memory_stats.as_ref();
    let mut u = ContainerUsage {
        cpu_percent: 0.0,
        mem_used: mem.and_then(|m| m.usage).unwrap_or(0),
        mem_limit: mem.and_then(|m| m.limit).unwrap_or(0),
    };
    // The file cache does not count as used memory (inactive_file on cgroup v2,
    // total_inactive_file on v1).
    let stats = mem.and_then(|m| m.stats.as_ref());
    for key in ["inactive_file", "total_inactive_file"] {
        let cache = stats.and_then(|s| s.get(key)).copied().unwrap_or(0);
        if cache > 0 && cache < u.mem_used {
            u.mem_used -= cache;
            break;
        }
    }
    let sample = |c: Option<&ContainerCpuStats>| {
        let total = c.and_then(|c| c.cpu_usage.as_ref()).and_then(|u| u.total_usage).unwrap_or(0);
        (total, c.and_then(|c| c.system_cpu_usage).unwrap_or(0))
    };
    let ((total, system), (pre_total, pre_system)) = (sample(s.cpu_stats.as_ref()), sample(s.precpu_stats.as_ref()));
    if system > pre_system && total >= pre_total {
        u.cpu_percent = (total - pre_total) as f64 / (system - pre_system) as f64 * 100.0;
    }
    u
}

type Sink<'a> = &'a mut (dyn AsyncWrite + Send + Unpin);

impl Docker {
    /// Runs `cmd` in a container, sending its standard output to `stdout` and its error output to
    /// `stderr` (kept apart: stdout may be a binary dump). `stdin`, when given, is fed to the
    /// command. Returns the command's exit code. Dropping the future stops reading.
    pub async fn exec_stream(
        &self,
        container: &str,
        cmd: &[String],
        stdin: Option<impl AsyncRead + Send + Unpin>,
        stdout: Sink<'_>,
        stderr: Sink<'_>,
    ) -> Result<i64, Error> {
        let config = ExecConfig {
            cmd: Some(cmd.to_vec()),
            attach_stdin: Some(stdin.is_some()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let id = self.short.create_exec(container, config).await?.id;
        let start = StartExecOptions { detach: false, tty: false, output_capacity: None };
        let StartExecResults::Attached { mut output, mut input } = self.long.start_exec(&id, Some(start)).await? else {
            return Err(Error::Other("Docker did not attach to the command".into()));
        };
        // Input is sent while the output is read; once it is done the write side is closed so
        // that the command sees EOF.
        let mut feed = pin!(async move {
            if let Some(mut stdin) = stdin {
                tokio::io::copy(&mut stdin, &mut input).await?;
                input.shutdown().await?;
            }
            Ok::<(), std::io::Error>(())
        });
        let mut drain = pin!(async {
            while let Some(frame) = output.next().await {
                match frame? {
                    LogOutput::StdErr { message } => stderr.write_all(&message).await?,
                    other => stdout.write_all(&other.into_bytes()).await?,
                }
            }
            Ok::<(), Error>(())
        });
        // If the input was cut short (e.g. its download failed), the command only got part of it,
        // even when it exits with code 0.
        let cut_short = |e: std::io::Error| Error::Other(format!("input was cut short midway: {e}"));
        let mut fed = false;
        let drained = loop {
            tokio::select! {
                r = &mut drain => break r,
                r = &mut feed, if !fed => match r {
                    Ok(()) => fed = true,
                    Err(e) => return Err(cut_short(e)),
                },
            }
        };
        // Go's order: cancellation, then input cut short, then the output's error. Cancelling is
        // dropping this future, so it never reaches here; bollard's timeout covers only the
        // response head, which `start_exec` already returned.
        if !fed {
            match feed.now_or_never() {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(cut_short(e)),
                None => return Err(cut_short(std::io::Error::other("the command ended before reading all of it"))),
            }
        }
        drained?;
        Ok(self.short.inspect_exec(&id).await?.exit_code.unwrap_or(0))
    }

    /// Measures a container's CPU and memory. Docker takes two CPU samples a second apart, so it
    /// takes that long to answer.
    pub async fn container_usage(&self, id: &str) -> Result<ContainerUsage, Error> {
        let options = StatsOptions { stream: false, one_shot: false };
        match self.short.stats(id, Some(options)).next().await {
            Some(stats) => Ok(usage(&stats?)),
            None => Err(Error::Other("Docker sent no stats".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> ContainerStatsResponse {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn container_usage() {
        // A trimmed-down real answer from /containers/{id}/stats (cgroup v2).
        let s = parse(
            r#"{"cpu_stats":{"cpu_usage":{"total_usage":600},"system_cpu_usage":3000,"online_cpus":4},
            "precpu_stats":{"cpu_usage":{"total_usage":100},"system_cpu_usage":1000},
            "memory_stats":{"usage":500,"limit":2000,"stats":{"inactive_file":100}}}"#,
        );
        assert_eq!(usage(&s), ContainerUsage { cpu_percent: 25.0, mem_used: 400, mem_limit: 2000 });
        // cgroup v1 names the cache total_inactive_file; a cache as big as the usage is not subtracted.
        let s = parse(r#"{"memory_stats":{"usage":500,"limit":2000,"stats":{"total_inactive_file":200}}}"#);
        assert_eq!(usage(&s).mem_used, 300);
        let s = parse(r#"{"memory_stats":{"usage":500,"stats":{"inactive_file":500}}}"#);
        assert_eq!(usage(&s).mem_used, 500);
        // The first sample of a just-started container has no previous one: no percentage.
        let s = parse(r#"{"cpu_stats":{"cpu_usage":{"total_usage":5},"system_cpu_usage":0},"memory_stats":{}}"#);
        assert_eq!(usage(&s).cpu_percent, 0.0);
        // Samples going backwards (a restarted container) give 0, not a wrapped number.
        let s = parse(
            r#"{"cpu_stats":{"cpu_usage":{"total_usage":50},"system_cpu_usage":3000},
            "precpu_stats":{"cpu_usage":{"total_usage":100},"system_cpu_usage":1000}}"#,
        );
        assert_eq!(usage(&s).cpu_percent, 0.0);
        assert_eq!(serde_json::to_string(&usage(&s)).unwrap(), r#"{"cpu_percent":0,"mem_used":0,"mem_limit":0}"#);
    }
}
