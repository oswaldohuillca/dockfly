//! Five-field cron expressions (Go's `cron.go`). Skeleton: filled by the apps manager task.

/// A parsed cron expression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Schedule {}

impl Schedule {
    pub fn parse(_expr: &str) -> Result<Schedule, String> {
        Err("not implemented yet".into())
    }
}
