//! The machine's CPU, memory and disk usage (Go's `internal/sysinfo`). Inside a container,
//! `/proc/stat` and `/proc/meminfo` are still the host's, which is what matters here: the
//! server's resources, not the container's.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::store::go_float;

/// A snapshot of a server's resources. Sizes are in bytes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Stats {
    #[serde(serialize_with = "go_float")]
    pub cpu_percent: f64,
    pub cores: usize,
    #[serde(serialize_with = "go_float")]
    pub load1: f64,
    #[serde(serialize_with = "go_float")]
    pub load5: f64,
    #[serde(serialize_with = "go_float")]
    pub load15: f64,
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub disk_total: u64,
    pub disk_used: u64,
    pub uptime_seconds: i64,
}

/// Takes the total and the idle time (idle + iowait) from the first line of `/proc/stat`, in ticks.
fn cpu_times(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().next()?;
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 5 || f[0] != "cpu" {
        return None;
    }
    let (mut total, mut idle) = (0u64, 0u64);
    for (i, s) in f[1..].iter().enumerate() {
        let v: u64 = s.parse().ok()?;
        // guest and guest_nice (fields 9 and 10) are already inside user and nice.
        if i < 8 {
            total += v;
        }
        if i == 3 || i == 4 {
            idle += v;
        }
    }
    Some((total, idle))
}

/// The CPU usage between two readings of `/proc/stat`.
fn cpu_percent(before: &str, after: &str) -> f64 {
    let (Some((t0, i0)), Some((t1, i1))) = (cpu_times(before), cpu_times(after)) else { return 0.0 };
    if t1 <= t0 || i1 < i0 {
        return 0.0;
    }
    100.0 * (1.0 - (i1 - i0) as f64 / (t1 - t0) as f64)
}

/// The fields of `/proc/meminfo` (which are in kB) in bytes.
fn meminfo(data: &str) -> HashMap<String, u64> {
    data.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let v: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_string(), v.saturating_mul(1024)))
        })
        .collect()
}

/// Measures the machine's resources; the disk is the one of `disk_path`'s filesystem. It takes
/// about 200 ms: the CPU usage comes from two readings.
#[cfg(target_os = "linux")]
pub async fn read(disk_path: &Path) -> anyhow::Result<Stats> {
    let before = tokio::fs::read_to_string("/proc/stat").await?;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let after = tokio::fs::read_to_string("/proc/stat").await?;
    let mut st = Stats {
        cpu_percent: cpu_percent(&before, &after),
        cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        ..Default::default()
    };
    if let Ok(data) = tokio::fs::read_to_string("/proc/meminfo").await {
        let m = meminfo(&data);
        let get = |k: &str| m.get(k).copied().unwrap_or(0);
        st.mem_total = get("MemTotal");
        st.mem_used = get("MemTotal").saturating_sub(get("MemAvailable"));
        st.swap_total = get("SwapTotal");
        st.swap_used = get("SwapTotal").saturating_sub(get("SwapFree"));
    }
    if let Ok(data) = tokio::fs::read_to_string("/proc/loadavg").await {
        let f: Vec<f64> = data.split_whitespace().take(3).filter_map(|s| s.parse().ok()).collect();
        if let [l1, l5, l15] = f[..] {
            (st.load1, st.load5, st.load15) = (l1, l5, l15);
        }
    }
    if let Ok(data) = tokio::fs::read_to_string("/proc/uptime").await {
        st.uptime_seconds = data.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) as i64;
    }
    if let Ok(fs) = rustix::fs::statvfs(disk_path) {
        // Like df: whatever is not available to Dockfly counts as used.
        st.disk_total = fs.f_blocks.saturating_mul(fs.f_frsize);
        st.disk_used = st.disk_total.saturating_sub(fs.f_bavail.saturating_mul(fs.f_frsize));
    }
    Ok(st)
}

/// Only Linux, where the panel and the agents run, has these readings.
#[cfg(not(target_os = "linux"))]
pub async fn read(_disk_path: &Path) -> anyhow::Result<Stats> {
    anyhow::bail!("system resources are not available on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_between_two_readings() {
        // 1000 ticks between readings, 750 of them idle (700 idle + 50 iowait): 25 % usage.
        let before = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 1 1 1 1\n";
        let after = "cpu  300 0 150 1500 50 0 0 0 0 0\n";
        assert_eq!(cpu_percent(before, after), 25.0);
        assert_eq!(cpu_percent("garbage", after), 0.0);
    }

    #[test]
    fn meminfo_is_in_bytes() {
        let m = meminfo("MemTotal:       16000 kB\nMemAvailable:    4000 kB\nHugePages_Total:       0\n");
        assert_eq!(m["MemTotal"], 16000 * 1024);
        assert_eq!(m["MemAvailable"], 4000 * 1024);
    }

    #[test]
    fn json_names_are_gos() {
        let json = serde_json::to_string(&Stats { cpu_percent: 25.0, cores: 4, ..Default::default() }).unwrap();
        assert!(json.starts_with(r#"{"cpu_percent":25,"cores":4,"load1":0,"#), "{json}");
        assert!(json.ends_with(r#""uptime_seconds":0}"#), "{json}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn read_this_machine() {
        let st = read(Path::new("/")).await.unwrap();
        assert!(st.cores >= 1 && st.mem_total > 0 && st.disk_total >= st.disk_used && st.disk_total > 0, "{st:?}");
    }
}
