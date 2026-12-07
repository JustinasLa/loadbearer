//! Telling a restart from a real stop when `lb serve` gets SIGTERM.
//!
//! systemd sends the same SIGTERM for `systemctl stop` and `systemctl
//! restart`. While it waits for the daemon to exit, the unit's job in the
//! manager says which it is (`systemctl --user list-jobs <unit>` shows
//! `stop` or `restart`), so the daemon asks.
//!
//! - A `restart` job (also `try-restart`, `reload-or-restart`, and what
//!   `lb init` runs): a restart, the jobs keep running.
//! - A `stop` job while the user manager itself is stopping (reboot,
//!   shutdown, logout without linger): the daemon comes back with the
//!   machine, so this counts as a restart too.
//! - Any other `stop` job (`systemctl stop`, `disable --now`): a real stop.
//! - No job, or not under systemd at all (`kill`, `systemctl kill`, a
//!   container's stop): a restart, which loses nothing; `lb cancel` stops jobs.
//!
//! Ctrl-C (SIGINT) of `lb serve` in a terminal is always a real stop; see
//! `server::serve`.

use crate::daemon::Shutdown;
use std::time::Duration;

/// The systemd unit this process runs as, if systemd started it.
pub fn own_unit() -> Option<String> {
    // systemd sets INVOCATION_ID for every unit it starts; a shell in a
    // terminal doesn't have it, even inside a systemd session scope.
    std::env::var_os("INVOCATION_ID")?;
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    unit_from_cgroup(&cgroup)
}

/// The service unit in `/proc/self/cgroup` (cgroup v2, or the v1 `name=systemd` line).
fn unit_from_cgroup(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find(|l| l.starts_with("0::"))
        .or_else(|| text.lines().find(|l| l.contains(":name=systemd:")))?;
    let path = line.splitn(3, ':').nth(2)?;
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    (last.ends_with(".service") && last.len() > ".service".len()).then(|| last.to_string())
}

/// The type of `unit`'s job in `systemctl list-jobs --no-legend --plain` output.
fn job_type(list_jobs: &str, unit: &str) -> Option<String> {
    list_jobs.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let _id = f.next()?;
        if f.next()? != unit {
            return None;
        }
        f.next().map(str::to_string)
    })
}

/// What a SIGTERM means, from the unit's job type and the manager's state
/// (`systemctl is-system-running`).
fn decide(job: Option<&str>, manager: Option<&str>) -> (Shutdown, &'static str) {
    match job {
        Some(j) if j.contains("restart") => (Shutdown::Restart, "systemd is restarting the unit"),
        Some("stop") if manager == Some("stopping") => (
            Shutdown::Restart,
            "the systemd manager itself is stopping (reboot or logout)",
        ),
        Some("stop") => (Shutdown::Stop, "systemd is stopping the unit"),
        _ => (Shutdown::Restart, "no stop job for the unit in systemd"),
    }
}

/// What the SIGTERM this daemon just got means, and why.
pub async fn on_sigterm() -> (Shutdown, String) {
    let Some(unit) = own_unit() else {
        return (Shutdown::Restart, "not started by systemd".into());
    };
    let jobs = systemctl(&["list-jobs", "--no-legend", "--plain", &unit]).await;
    let job = jobs.as_deref().and_then(|t| job_type(t, &unit));
    let manager = match job.as_deref() {
        Some("stop") => systemctl(&["is-system-running"]).await,
        _ => None,
    };
    let (how, why) = decide(job.as_deref(), manager.as_deref().map(str::trim));
    (how, format!("{why} ({unit})"))
}

/// `systemctl --user ARGS` stdout, or None if it can't run within 3 s.
/// (`is-system-running` exits non-zero for states other than `running`.)
async fn systemctl(args: &[&str]) -> Option<String> {
    let mut c = tokio::process::Command::new("systemctl");
    c.arg("--user").args(args).kill_on_drop(true);
    c.stdin(std::process::Stdio::null());
    c.stderr(std::process::Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs(3), c.output())
        .await
        .ok()?
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_unit_in_the_cgroup() {
        let v2 = "0::/user.slice/user-1001.slice/user@1001.service/app.slice/loadbearer.service\n";
        assert_eq!(unit_from_cgroup(v2).as_deref(), Some("loadbearer.service"));
        let v1 = "12:memory:/user.slice\n1:name=systemd:/user.slice/user-1001.slice/user@1001.service/app.slice/run-u7.service\n";
        assert_eq!(unit_from_cgroup(v1).as_deref(), Some("run-u7.service"));
        // A terminal: a session scope, not a service.
        let scope = "0::/user.slice/user-1001.slice/session-4.scope\n";
        assert_eq!(unit_from_cgroup(scope), None);
        assert_eq!(unit_from_cgroup(""), None);
    }

    #[test]
    fn reads_the_job_type() {
        let out = "1263126 lb-scratch.service restart running\n77 other.service stop waiting\n";
        assert_eq!(
            job_type(out, "lb-scratch.service").as_deref(),
            Some("restart")
        );
        assert_eq!(job_type(out, "other.service").as_deref(), Some("stop"));
        assert_eq!(job_type(out, "loadbearer.service"), None);
        assert_eq!(job_type("", "loadbearer.service"), None);
    }

    #[test]
    fn only_a_plain_stop_stops_jobs() {
        let d = |j, m| decide(j, m).0;
        assert_eq!(d(Some("restart"), None), Shutdown::Restart);
        assert_eq!(d(Some("try-restart"), None), Shutdown::Restart);
        assert_eq!(d(Some("stop"), Some("running")), Shutdown::Stop);
        assert_eq!(d(Some("stop"), Some("degraded")), Shutdown::Stop);
        assert_eq!(d(Some("stop"), None), Shutdown::Stop);
        assert_eq!(d(Some("stop"), Some("stopping")), Shutdown::Restart);
        assert_eq!(d(None, None), Shutdown::Restart);
        assert_eq!(d(Some("start"), None), Shutdown::Restart);
    }
}
