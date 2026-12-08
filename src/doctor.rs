//! `lb doctor`: check everything an agent or human needs and print exact fixes.

use crate::api::{HostInfo, HostStatus};
use crate::cli::{Ctx, print_json};
use crate::config::Config;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn check(name: &str, ok: bool, detail: impl Into<String>, fix: Option<String>) -> Check {
    Check {
        name: name.to_string(),
        ok,
        detail: detail.into(),
        fix: if ok { None } else { fix },
    }
}

/// Directories a non-login, non-interactive shell searches (no ~/.profile).
const MINIMAL_PATH: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

fn find_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| is_executable(p))
}

pub fn on_minimal_path(name: &str) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = MINIMAL_PATH.iter().map(PathBuf::from).collect();
    find_in(&dirs, name)
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    p.is_file()
}

/// Whether the daemon runs this build of lb: the same version and git
/// commit, and (when it runs on this machine) not a binary that was
/// replaced after it started.
fn version_check(h: &serde_json::Value, base: &str) -> Check {
    use crate::version::{Build, VERSION, describe, mismatch, stale_daemon};
    let v = h["version"].as_str().unwrap_or("?");
    let build = Build::from_health(h);
    let differs = mismatch(v, build).is_some();
    let stale = match (h["pid"].as_u64(), h["started_ms"].as_u64()) {
        (Some(pid), Some(started)) if crate::version::is_local_url(base) => {
            stale_daemon(pid, started)
        }
        _ => None,
    };
    let mut detail = format!("lb {VERSION}, daemon {}", describe(v, build));
    if let Some(s) = &stale {
        detail = format!("{detail}; {}", s.describe());
    }
    let unit = std::fs::read_to_string(unit_path()).ok();
    let me = std::env::current_exe().ok();
    check(
        "version",
        !differs && stale.is_none(),
        detail,
        Some(crate::version::restart_fix(unit.as_deref(), me.as_deref())),
    )
}

pub fn unit_path() -> PathBuf {
    crate::config::home_dir().join(".config/systemd/user/loadbearer.service")
}

/// What is wrong with an installed unit written by an older `lb`, if
/// anything: such a unit kills the jobs on this machine at every restart,
/// or drops `--secret` values.
pub fn unit_problem(unit: &str) -> Option<&'static str> {
    let has = |line: &str| unit.lines().any(|l| l.trim() == line);
    if has("KillMode=mixed") {
        Some(
            "the systemd unit stops the jobs on this machine at every daemon restart (KillMode=mixed)",
        )
    } else if !unit
        .lines()
        .any(|l| l.trim().starts_with("FileDescriptorStoreMax="))
    {
        Some(
            "the systemd unit doesn't keep --secret values across a daemon restart (no FileDescriptorStoreMax)",
        )
    } else {
        None
    }
}

/// `lb doctor` warns below this much free disk (MB).
const LOW_DISK_MB: u64 = 5 * 1024;

fn mb_text(mb: u64) -> String {
    format!("{:.1} GB", mb as f64 / 1024.0)
}

pub async fn run(ctx: &Ctx) -> i32 {
    let checks = checks(ctx).await;
    let ok = checks.iter().all(|c| c.ok);
    if ctx.json {
        print_json(&serde_json::json!({ "ok": ok, "checks": checks }));
    } else {
        print_text(&checks);
    }
    if ok { 0 } else { 1 }
}

/// Print checks as `ok`/`FAIL` lines with their fixes, then a verdict.
pub fn print_text(checks: &[Check]) {
    for c in checks {
        println!(
            "{} {}: {}",
            if c.ok { "ok  " } else { "FAIL" },
            c.name,
            c.detail
        );
        if let Some(f) = &c.fix {
            println!("     fix: {f}");
        }
    }
    let ok = checks.iter().all(|c| c.ok);
    println!(
        "{}",
        if ok {
            "all good"
        } else {
            "some checks failed; run the fixes above"
        }
    );
}

/// Every `lb doctor` check, without printing.
pub async fn checks(ctx: &Ctx) -> Vec<Check> {
    let mut checks = Vec::new();

    // Config
    let cfg: Option<Config> = match ctx.load_config() {
        Ok(Some(c)) => {
            checks.push(check(
                "config",
                true,
                format!(
                    "{} ({} hosts, listen {})",
                    ctx.config_path.display(),
                    c.hosts.len(),
                    c.listen
                ),
                None,
            ));
            Some(c)
        }
        Ok(None) => {
            checks.push(check(
                "config",
                ctx.url.is_some(),
                format!("no config at {}", ctx.config_path.display()),
                Some("lb init  # writes a starter config and starts the daemon".into()),
            ));
            None
        }
        Err(f) => {
            checks.push(check(
                "config",
                false,
                f.msg.lines().next().unwrap_or("").to_string(),
                Some(format!("fix the TOML in {}", ctx.config_path.display())),
            ));
            None
        }
    };

    // State dir: jobs.json holds --env values and the logs hold job output.
    if let Some(c) = &cfg {
        let dir = c.state_dir();
        let open = crate::daemon::exposed_state_paths(&dir);
        checks.push(check(
            "state_dir",
            open.is_empty(),
            if open.is_empty() {
                format!("{} is private", dir.display())
            } else {
                let mut names: Vec<String> = open
                    .iter()
                    .take(3)
                    .map(|p| p.display().to_string())
                    .collect();
                if open.len() > 3 {
                    names.push(format!("and {} more", open.len() - 3));
                }
                format!(
                    "other local users can read job specs or logs: {}",
                    names.join(", ")
                )
            },
            Some(format!(
                "chmod -R go-rwx {}  # the daemon also does this when it starts",
                dir.display()
            )),
        ));
    }

    // PATH
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let in_path = find_in(&path_dirs, "lb");
    let in_min = on_minimal_path("lb");
    let exe_s = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "~/.local/bin/lb".into());
    checks.push(check(
        "path",
        in_path.is_some() && in_min.is_some(),
        match (&in_path, &in_min) {
            (Some(p), Some(m)) => format!("{} (minimal PATH: {})", p.display(), m.display()),
            (Some(p), None) => format!(
                "{} is on this PATH but not on the minimal PATH that non-login shells and agents get",
                p.display()
            ),
            _ => "lb is not on PATH".to_string(),
        },
        Some(format!("sudo ln -sf {exe_s} /usr/local/bin/lb")),
    ));

    // ssh
    let ssh_ok = std::process::Command::new("ssh")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    checks.push(check(
        "ssh",
        ssh_ok,
        if ssh_ok {
            "ssh client found"
        } else {
            "ssh not found"
        },
        Some("sudo apt install openssh-client".into()),
    ));

    // Daemon. The version check below reports a mismatch, so skip the
    // client's own warning.
    crate::client::quiet_version_warning();
    let client = ctx.client();
    let mut hosts = None;
    let mut state_disk = None;
    match &client {
        Ok(c) => match c.health().await {
            Ok(h) => {
                let v = h["version"].as_str().unwrap_or("?").to_string();
                if let (Some(dir), Some(free)) =
                    (h["state_dir"].as_str(), h["state_dir_free_mb"].as_u64())
                {
                    state_disk = Some((dir.to_string(), free));
                }
                checks.push(check(
                    "daemon",
                    true,
                    format!("{} (version {v})", c.base()),
                    None,
                ));
                checks.push(version_check(&h, c.base()));
                // Whether queued --secret jobs outlive a restart. Run by
                // hand (`none`) is a choice; under systemd without the store
                // (`unavailable`) is a fault.
                if let Some(kind) = h["secret_store"].as_str() {
                    checks.push(check(
                        "secrets",
                        kind != "unavailable",
                        h["secret_store_detail"].as_str().unwrap_or(kind),
                        Some("lb init --keep-config  # installs the current unit and restarts the daemon with it".into()),
                    ));
                }
                match c.hosts().await {
                    Ok(hs) => hosts = Some(hs),
                    Err(e) => checks.push(check(
                        "auth",
                        false,
                        e.to_string().lines().next().unwrap_or("").to_string(),
                        Some("pass --token or set LB_TOKEN to the daemon's token".into()),
                    )),
                }
            }
            Err(_) => {
                let fix = if unit_path().exists() {
                    "systemctl --user start loadbearer && journalctl --user -u loadbearer -n 30"
                        .to_string()
                } else {
                    "lb init --keep-config  # installs and starts the systemd user service; or run `lb serve` in a terminal".to_string()
                };
                checks.push(check(
                    "daemon",
                    false,
                    format!("not reachable at {}", c.base()),
                    Some(fix),
                ));
            }
        },
        Err(f) => checks.push(check("daemon", false, f.msg.clone(), None)),
    }

    if let Some((dir, free)) = &state_disk {
        checks.push(check(
            "disk:daemon",
            *free >= LOW_DISK_MB,
            format!("{} free for logs and state in {dir}", mb_text(*free)),
            Some(format!(
                "free up space on the disk that holds {dir} (job logs are in its logs/ folder; `max_log_mb` caps each one)"
            )),
        ));
    }

    // A unit installed by an older lb kills the jobs on this machine at
    // every restart, and drops --secret values.
    if let Ok(unit) = std::fs::read_to_string(unit_path()) {
        let problem = unit_problem(&unit);
        checks.push(check(
            "service",
            problem.is_none(),
            problem.unwrap_or(
                "the systemd unit keeps running jobs and their --secret values across a restart",
            ),
            Some("lb init --keep-config  # installs the current unit".into()),
        ));
    }

    // Hosts
    if let Some(hs) = &hosts {
        for h in hs {
            let alias = h.ssh.clone();
            if h.colab && h.status != HostStatus::Online {
                // A Colab host is only there while its notebook runs.
                checks.push(check(
                    &format!("host:{}", h.name),
                    true,
                    "no Colab runtime connected (fine until you want one)".to_string(),
                    Some(
                        "open the notebook from `lb colab setup` in Colab and run its cell".into(),
                    ),
                ));
                continue;
            }
            let ok = h.status == HostStatus::Online && h.enabled && !h.suspect;
            let detail = match h.status {
                HostStatus::Online => format!(
                    "online, {} cores, {} free{}{}",
                    h.cores.unwrap_or(0),
                    h.free,
                    if h.enabled { "" } else { ", drained" },
                    if h.suspect {
                        ", suspect after a lost connection"
                    } else {
                        ""
                    }
                ),
                HostStatus::Unknown => "not probed yet".to_string(),
                HostStatus::Offline => format!(
                    "offline: {}",
                    h.last_error.as_deref().unwrap_or("no answer")
                ),
            };
            let fix = if !h.enabled {
                format!("lb enable {}", h.name)
            } else if h.status == HostStatus::Unknown {
                "wait a few seconds for the first probe, then rerun `lb doctor`".into()
            } else {
                match (alias, h.os.as_str()) {
                    (Some(a), "windows") => format!(
                        "check the machine is awake and on Tailscale, then: ssh -o BatchMode=yes {a} 'C:\\PROGRA~1\\Git\\bin\\bash.exe -c \"nproc\"'"
                    ),
                    (Some(a), _) => format!(
                        "check the machine is up, then: ssh -o BatchMode=yes {a} 'bash -c nproc'"
                    ),
                    (None, _) => "check that bash works locally: bash -c nproc".into(),
                }
            };
            checks.push(check(&format!("host:{}", h.name), ok, detail, Some(fix)));
            if h.status == HostStatus::Online
                && let Some(free) = h.disk_free_mb
            {
                let low = h.disk_low || free < LOW_DISK_MB;
                checks.push(check(
                    &format!("disk:{}", h.name),
                    !low,
                    format!(
                        "{} free where jobs run{}",
                        mb_text(free),
                        if h.disk_low { ", too little: no new jobs go here" } else { "" }
                    ),
                    Some(format!(
                        "free up space on {}'s disk that holds lb's base_dir (~/.loadbearer by default; old git mirrors are in its cache/ folder)",
                        h.name
                    )),
                ));
            }
        }
    } else if let Some(c) = &cfg {
        for h in &c.hosts {
            checks.push(check(
                &format!("host:{}", h.name),
                false,
                "unknown (daemon not reachable)",
                Some("start the daemon first".into()),
            ));
        }
    }

    // Tools: say which configured tools no probed host has.
    if let (Some(hs), Some(c)) = (&hosts, &cfg) {
        checks.extend(tools_check(hs, &c.probe_tools()));
    }

    // Agents
    let missing = crate::agents::missing_installs();
    checks.push(check(
        "agents",
        missing.is_empty(),
        if missing.is_empty() {
            "loadbearer skill and instructions are installed for every agent found".to_string()
        } else {
            format!("missing or outdated: {}", missing.join(", "))
        },
        Some("lb setup-agents".into()),
    ));

    checks
}

/// Where each configured tool was found, as tags for `--requires`. Only a
/// note: a tool no host has is fine until a job needs it. None until a host
/// has been probed.
fn tools_check(hosts: &[HostInfo], tools: &[String]) -> Option<Check> {
    if tools.is_empty() || !hosts.iter().any(|h| h.cores.is_some()) {
        return None;
    }
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for t in tools {
        let on: Vec<&str> = hosts
            .iter()
            .filter(|h| h.tools.contains(t))
            .map(|h| h.name.as_str())
            .collect();
        if on.is_empty() {
            missing.push(t.as_str());
        } else {
            found.push(format!("{t} on {}", on.join(",")));
        }
    }
    let mut detail = found.join("; ");
    if !missing.is_empty() {
        if !detail.is_empty() {
            detail.push_str("; ");
        }
        detail.push_str(&format!(
            "no host has {} (--requires {} fails with exit 76)",
            missing.join(", "),
            missing[0]
        ));
    }
    // Still ok: the fix is only a hint.
    Some(Check {
        name: "tools".into(),
        ok: true,
        fix: (!missing.is_empty()).then(|| {
            "install it on a host so the job shell finds it on PATH, or drop it from `tools` in the config"
                .to_string()
        }),
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, probed: bool, tools: &[&str]) -> HostInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "ssh": null, "os": "linux", "status": "online",
            "enabled": true, "suspect": false,
            "cores": if probed { Some(4) } else { None }, "slots": null,
            "reserve": 0, "used": 0, "running_jobs": 0, "external": 0, "free": 0,
            "busy": null, "mem_free_mb": null, "load1": null, "uname": null,
            "tags": [], "tools": tools, "last_error": null, "last_probe_secs_ago": null,
        }))
        .unwrap()
    }

    #[test]
    fn notes_tools_no_host_has() {
        let tools: Vec<String> = ["cargo", "node", "blender"].map(String::from).to_vec();
        let hs = [
            host("a", true, &["cargo", "node"]),
            host("b", true, &["node"]),
        ];
        let c = tools_check(&hs, &tools).unwrap();
        assert!(c.ok);
        assert_eq!(
            c.detail,
            "cargo on a; node on a,b; no host has blender (--requires blender fails with exit 76)"
        );
        assert!(c.fix.is_some());
        let all = tools_check(&hs, &tools[..2]).unwrap();
        assert!(all.fix.is_none());
        assert!(
            tools_check(&[host("a", false, &[])], &tools).is_none(),
            "not probed yet"
        );
        assert!(tools_check(&hs, &[]).is_none());
    }
}
