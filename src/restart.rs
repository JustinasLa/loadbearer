//! `lb restart`: restart the daemon the cheap way, keeping running jobs (and,
//! under the systemd unit, the `--secret` values of unfinished jobs), then
//! report which running jobs the new daemon picked back up.

use crate::api::{RecoverState, RecoveredJob, Recovery};
use crate::cli::{Ctx, Fail, R, exit, print_json};
use crate::client::Client;
use crate::init::UNIT_NAME;
use serde::Serialize;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the new daemon has to answer after the restart.
const COME_BACK: Duration = Duration::from_secs(30);

/// How to restart the daemon that answers at the client's URL.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// It is the systemd unit's main process: `systemctl --user restart`.
    Systemd,
    /// It is the unit's, but the unit was written by an older `lb` and a
    /// restart through it would lose jobs or secrets.
    OldUnit(&'static str),
    /// Not run by the unit (`lb serve` in a terminal, or another daemon):
    /// lb can't start it again, so it says what to do.
    Manual,
}

/// `daemon_pid`: what the daemon says its pid is (`None` from a daemon too
/// old to say). `unit_pid`: the unit's `MainPID` while it runs, else `None`.
/// `unit_problem`: what `doctor::unit_problem` says about the unit file.
pub fn plan(
    daemon_pid: Option<u64>,
    unit_pid: Option<u64>,
    unit_problem: Option<&'static str>,
) -> Plan {
    match (daemon_pid, unit_pid) {
        (_, None) => Plan::Manual,
        (Some(d), Some(u)) if d != u => Plan::Manual,
        _ => match unit_problem {
            Some(p) => Plan::OldUnit(p),
            None => Plan::Systemd,
        },
    }
}

/// The running unit's main pid, if the unit is installed and running and
/// a systemd user manager answers.
fn unit_main_pid() -> Option<u64> {
    if !cfg!(target_os = "linux") || !crate::doctor::unit_path().exists() {
        return None;
    }
    let out = Command::new("systemctl")
        .args(["--user", "show", UNIT_NAME, "--property=MainPID", "--value"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .ok()
        .filter(|&p| p != 0)
}

#[derive(Serialize)]
struct Report {
    restarted: bool,
    via: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    /// The new daemon's git commit, when it reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<String>,
    /// The jobs that were running when the old daemon stopped.
    jobs: Vec<RecoveredJob>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

pub async fn run(ctx: &Ctx) -> R<i32> {
    // The report says it when versions differ; skip the generic warning.
    crate::client::quiet_version_warning();
    let c = ctx.client()?.with_reconnect(Duration::ZERO);
    let unit_installed = crate::doctor::unit_path().exists();
    let h = c.health().await.map_err(|e| {
        let start = if unit_installed {
            format!("systemctl --user start {UNIT_NAME}")
        } else {
            "lb serve  # or `lb init --keep-config` to run it as a systemd user service".into()
        };
        Fail::new(
            exit::UNREACHABLE,
            format!(
                "{e}\nNo daemon answers, so there is nothing to restart.\nFix: start it: {start}"
            ),
        )
    })?;
    let old_pid = h["pid"].as_u64();
    let old_started = h["started_ms"].as_u64();
    let unit_problem = std::fs::read_to_string(crate::doctor::unit_path())
        .ok()
        .and_then(|u| crate::doctor::unit_problem(&u));
    match plan(old_pid, unit_main_pid(), unit_problem) {
        Plan::Manual => {
            let pid = old_pid.map_or_else(|| "?".to_string(), |p| p.to_string());
            let fix = format!(
                "stop it with `kill {pid}` (SIGTERM, which leaves its running jobs running) and run `lb serve` again; the new daemon picks the running jobs up, but queued jobs lose their --secret values. `lb init --keep-config` runs it as a systemd user service, which `lb restart` can restart and which keeps them"
            );
            if ctx.json {
                print_json(&Report {
                    restarted: false,
                    via: "manual",
                    version: None,
                    build: None,
                    jobs: Vec::new(),
                    fix: Some(fix),
                });
                return Ok(exit::FAILED);
            }
            return Err(Fail::new(
                exit::FAILED,
                format!(
                    "the daemon at {} (pid {pid}) isn't run by the {UNIT_NAME} systemd user service, so lb can't start it again.\nFix: {fix}.",
                    c.base()
                ),
            ));
        }
        Plan::OldUnit(problem) => {
            return Err(Fail::new(
                exit::CONFIG,
                format!(
                    "{problem}: it was installed by an older lb.\nFix: lb init --keep-config  # installs the current unit and restarts the daemon through it, keeping running jobs"
                ),
            ));
        }
        Plan::Systemd => {}
    }

    if !ctx.json {
        eprintln!("lb: restarting {UNIT_NAME}.service; running jobs keep running");
    }
    let out = Command::new("systemctl")
        .args(["--user", "restart", UNIT_NAME])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Fail::new(exit::FAILED, format!("cannot run systemctl: {e}")))?;
    if !out.status.success() {
        return Err(Fail::new(
            exit::FAILED,
            format!(
                "systemctl --user restart {UNIT_NAME} failed: {}\nSee why: journalctl --user -u {UNIT_NAME} -n 30",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }

    let h = wait_for_new_daemon(&c, old_pid, old_started).await?;
    let version = h["version"].as_str().map(String::from);
    let build = h["build"].as_str().map(String::from);
    let jobs = wait_for_pickups(&c).await;
    let fix = crate::version::mismatch(
        version.as_deref().unwrap_or("?"),
        crate::version::Build::from_health(&h),
    )
    .map(|m| {
        format!(
            "{m}: the unit starts another lb binary. `lb init --keep-config` points it at this one"
        )
    });
    if ctx.json {
        print_json(&Report {
            restarted: true,
            via: "systemd",
            version,
            build,
            jobs,
            fix,
        });
    } else {
        print_text(&c, &jobs).await;
        if let Some(f) = fix {
            eprintln!("lb: warning: {f}");
        }
    }
    Ok(exit::OK)
}

/// Wait until a daemon other than the old one answers. Returns its
/// `/health`.
async fn wait_for_new_daemon(
    c: &Client,
    old_pid: Option<u64>,
    old_started: Option<u64>,
) -> R<serde_json::Value> {
    let give_up = Instant::now() + COME_BACK;
    loop {
        if let Ok(h) = c.health().await {
            // `systemctl restart` returns once the old daemon is gone, so
            // any answer is the new one; these only guard against a
            // daemon that ignored the stop.
            let same = old_started.is_some_and(|s| h["started_ms"].as_u64() == Some(s))
                && old_pid.is_some_and(|p| h["pid"].as_u64() == Some(p));
            if !same {
                return Ok(h);
            }
        }
        if Instant::now() > give_up {
            return Err(Fail::new(
                exit::UNREACHABLE,
                format!(
                    "the daemon didn't answer at {} within {}s of the restart.\nSee why: journalctl --user -u {UNIT_NAME} -n 30",
                    c.base(),
                    COME_BACK.as_secs()
                ),
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Wait (up to `COME_BACK`) until the new daemon has reached the host of
/// every job the old one left running, and return what became of them.
/// A daemon without `/recovery` (another version) reports none.
async fn wait_for_pickups(c: &Client) -> Vec<RecoveredJob> {
    let give_up = Instant::now() + COME_BACK;
    loop {
        let r: Recovery = match c.recovery().await {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let pending = r.jobs.iter().any(|j| j.state == RecoverState::Pending);
        if !pending || Instant::now() > give_up {
            return r.jobs;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

async fn print_text(c: &Client, jobs: &[RecoveredJob]) {
    let of = |s: RecoverState| jobs.iter().filter(move |j| j.state == s);
    let picked = of(RecoverState::PickedUp).count();
    if jobs.is_empty() {
        println!("restarted; no jobs were running");
    } else {
        println!(
            "restarted; picked up {picked} of the {} running",
            plural(jobs.len(), "job", "jobs")
        );
    }
    let host = |j: &RecoveredJob| j.host.clone().unwrap_or_else(|| "?".into());
    for j in of(RecoverState::Rerun) {
        println!(
            "  {} on {}: nothing of it was left there; it runs again from the start",
            j.id,
            host(j)
        );
    }
    for j in of(RecoverState::Lost) {
        let why = match c.job(&j.id).await {
            Ok(job) => job
                .error
                .unwrap_or_else(|| format!("now {}", job.state.as_str())),
            Err(_) => "gone".into(),
        };
        println!(
            "  {} on {}: nothing of it was left there and it can't run again: {why}",
            j.id,
            host(j)
        );
    }
    for j in of(RecoverState::Unreachable) {
        println!(
            "  {} on {}: host unreachable; the daemon keeps trying (`lb cancel {}` gives up on it)",
            j.id,
            host(j),
            j.id
        );
    }
    for j in of(RecoverState::Pending) {
        println!(
            "  {} on {}: still being picked up (`lb status {}`)",
            j.id,
            host(j),
            j.id
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_through_systemd_only_its_own_daemon() {
        assert_eq!(plan(Some(7), Some(7), None), Plan::Systemd);
        // A daemon too old to give its pid: trust the running unit.
        assert_eq!(plan(None, Some(7), None), Plan::Systemd);
        // Another daemon (a terminal `lb serve`, a test) answers at the URL.
        assert_eq!(plan(Some(8), Some(7), None), Plan::Manual);
        // No unit, or it isn't running.
        assert_eq!(plan(Some(7), None, None), Plan::Manual);
        assert_eq!(plan(None, None, Some("old")), Plan::Manual);
        assert_eq!(plan(Some(7), Some(7), Some("old")), Plan::OldUnit("old"));
    }
}
