//! `lb init`: first-run setup. Writes a starter config (this machine plus
//! machines from `~/.ssh/config`), installs and starts the systemd user
//! service, then runs the `lb doctor` checks.

use crate::cli::{Ctx, Fail, InitArgs, exit, print_json};
use crate::config::{self, Config, Os, home_dir, is_safe_name};
use serde::Serialize;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The unit in the repo, embedded so a prebuilt binary can install it.
pub const UNIT_TEMPLATE: &str = include_str!("../deploy/loadbearer.service");
pub(crate) const UNIT_NAME: &str = "loadbearer";

/// One `--host [NAME=]ALIAS[:OS]`.
#[derive(Debug, Clone, PartialEq)]
pub struct HostArg {
    pub name: String,
    pub alias: String,
    pub os: Option<Os>,
}

pub fn parse_host_arg(s: &str) -> Result<HostArg, String> {
    let bad = |why: &str| format!("--host {s:?}: {why} (want [NAME=]ALIAS[:linux|:windows])");
    let (rest, os) = match s.rsplit_once(':') {
        Some((r, "linux")) => (r, Some(Os::Linux)),
        Some((r, "windows")) => (r, Some(Os::Windows)),
        _ => (s, None),
    };
    let (name, alias) = match rest.split_once('=') {
        Some((n, a)) => (n.to_string(), a.to_string()),
        None => (name_from(rest), rest.to_string()),
    };
    if alias.is_empty() || alias.starts_with('-') || alias.contains(char::is_whitespace) {
        return Err(bad("bad ssh alias"));
    }
    if !is_safe_name(&name) {
        return Err(bad("the name must use only [A-Za-z0-9_.-]"));
    }
    Ok(HostArg { name, alias, os })
}

/// A host name lb accepts, made from an ssh alias or a hostname.
pub fn name_from(s: &str) -> String {
    let n: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let n: String = n.trim_start_matches('.').chars().take(64).collect();
    if n.is_empty() { "host".to_string() } else { n }
}

/// This machine's short hostname as a host name.
fn local_hostname() -> String {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| {
            Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        })
        .unwrap_or_default();
    let short = raw.trim().split('.').next().unwrap_or("").to_string();
    if short.is_empty() {
        "local".to_string()
    } else {
        name_from(&short)
    }
}

/// `Host` aliases from an ssh config (and the files it `Include`s), without
/// wildcard patterns, in file order.
pub fn ssh_aliases(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect_aliases(path, &mut out, 0);
    out
}

fn collect_aliases(path: &Path, out: &mut Vec<String>, depth: u32) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        let (key, args) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, a)) => (
                k,
                a.trim_start_matches(|c: char| c.is_whitespace() || c == '='),
            ),
            None => continue,
        };
        if key.eq_ignore_ascii_case("host") {
            for a in args.split_whitespace() {
                let a = a.trim_matches('"');
                if !a.is_empty() && !a.contains(['*', '?', '!']) && !out.iter().any(|o| o == a) {
                    out.push(a.to_string());
                }
            }
        } else if key.eq_ignore_ascii_case("include") && depth < 4 {
            for pat in args.split_whitespace() {
                for f in include_files(pat) {
                    collect_aliases(&f, out, depth + 1);
                }
            }
        }
    }
}

/// Files an `Include` names: relative to ~/.ssh, `*` in the last part only.
fn include_files(pat: &str) -> Vec<PathBuf> {
    let p = config::expand_tilde(pat);
    let p = if p.is_absolute() {
        p
    } else {
        home_dir().join(".ssh").join(p)
    };
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some((pre, post)) = name.split_once('*') else {
        return vec![p];
    };
    let Some(dir) = p.parent() else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.len() >= pre.len() + post.len() && n.starts_with(pre) && n.ends_with(post)
        })
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

/// How a host's OS was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OsSource {
    Local,
    Flag,
    Probed,
    Assumed,
}

#[derive(Debug, Clone, Serialize)]
pub struct NewHost {
    pub name: String,
    pub ssh: Option<String>,
    pub os: Os,
    pub os_source: OsSource,
}

/// The starter config. Pure, so it is easy to test.
pub fn render_config(hosts: &[NewHost]) -> String {
    let mut s = String::from(
        "# loadbearer config, written by `lb init`. Every key: docs/REFERENCE.md#config\n\
         # (or the commented example, examples/config.toml, in the loadbearer repo).\n\
         \n\
         listen = \"127.0.0.1:7878\"      # keep it on loopback; set `token` if you expose it\n\
         # tools = [\"cargo\", \"go\", \"python3\", \"node\", \"docker\", \"blender\"]  # on PATH -> a tag (--requires cargo)\n",
    );
    for h in hosts {
        s.push('\n');
        match (&h.ssh, h.os_source) {
            (None, _) => s.push_str("# This machine: it runs the daemon, and jobs here run without ssh.\n"),
            (Some(_), OsSource::Assumed) => s.push_str(
                "# lb init could not ask this machine for its OS: set os = \"windows\" if it runs Windows.\n",
            ),
            (Some(_), _) => {}
        }
        s.push_str("[[host]]\n");
        s.push_str(&format!("name = {}\n", toml_str(&h.name)));
        if let Some(a) = &h.ssh {
            s.push_str(&format!("ssh = {}\n", toml_str(a)));
        }
        let os_note = match h.os {
            Os::Windows => "                 # jobs run in Git Bash",
            Os::Linux => "",
        };
        s.push_str(&format!("os = \"{}\"{os_note}\n", h.os.as_str()));
        if h.ssh.is_none() {
            s.push_str("# reserve_cores = 1              # keep a core free for other work\n");
        }
    }
    s
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Ask a machine for its OS over ssh. Works whatever its login shell is:
/// cmd prints `Windows_NT ...`, PowerShell `%OS%` then `Windows_NT`, a Unix
/// shell `%OS% :OS` then `Linux`.
const OS_PROBE: &str = "echo %OS% $env:OS; uname -s";

pub fn classify_os(stdout: &str) -> Option<Os> {
    if stdout.contains("Windows_NT") {
        Some(Os::Windows)
    } else if stdout.contains("Linux") {
        Some(Os::Linux)
    } else {
        None
    }
}

fn probe_os(alias: &str) -> Option<Os> {
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "--",
            alias,
            OS_PROBE,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    classify_os(&out)
}

/// Settle every host's OS, asking the machines in parallel.
fn resolve_hosts(args: &[HostArg]) -> Vec<NewHost> {
    let handles: Vec<_> = args
        .iter()
        .cloned()
        .map(|a| {
            std::thread::spawn(move || {
                let (os, os_source) = match a.os {
                    Some(os) => (os, OsSource::Flag),
                    None => match probe_os(&a.alias) {
                        Some(os) => (os, OsSource::Probed),
                        None => (Os::Linux, OsSource::Assumed),
                    },
                };
                NewHost {
                    name: a.name,
                    ssh: Some(a.alias),
                    os,
                    os_source,
                }
            })
        })
        .collect();
    handles
        .into_iter()
        .map(|h| h.join().expect("probe thread"))
        .collect()
}

/// Parse the answer to the host prompt: numbers into `aliases`, or aliases.
pub fn pick_aliases(answer: &str, aliases: &[String]) -> Result<Vec<HostArg>, String> {
    let mut out: Vec<HostArg> = Vec::new();
    for w in answer.split([' ', ',', '\t']).filter(|w| !w.is_empty()) {
        let h = match w.parse::<usize>() {
            Ok(i) if (1..=aliases.len()).contains(&i) => parse_host_arg(&aliases[i - 1])?,
            Ok(i) => return Err(format!("{i} is not on the list")),
            Err(_) => parse_host_arg(w)?,
        };
        if !out.iter().any(|o| o.name == h.name) {
            out.push(h);
        }
    }
    Ok(out)
}

fn prompt_hosts() -> Result<Vec<HostArg>, Fail> {
    let aliases = ssh_aliases(&home_dir().join(".ssh/config"));
    if aliases.is_empty() {
        println!(
            "No hosts in ~/.ssh/config. Add machines later with `lb init --force --host NAME=ALIAS`, or edit the config."
        );
        return Ok(Vec::new());
    }
    println!("Machines in ~/.ssh/config:");
    for (i, a) in aliases.iter().enumerate() {
        println!("  {:>2}) {a}", i + 1);
    }
    loop {
        print!("Which should run jobs? Numbers or names, space-separated; Enter for none: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
            return Ok(Vec::new());
        }
        match pick_aliases(line.trim(), &aliases) {
            Ok(h) => return Ok(h),
            Err(e) => println!("{e}"),
        }
    }
}

/// `ExecStart` argument quoting: `%` and `$` are systemd specifiers.
pub fn systemd_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._+-:@,".contains(c));
    if plain {
        return s.to_string();
    }
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => q.push_str("\\\\"),
            '"' => q.push_str("\\\""),
            '%' => q.push_str("%%"),
            '$' => q.push_str("$$"),
            c => q.push(c),
        }
    }
    q.push('"');
    q
}

/// The unit, with `ExecStart` pointing at this `lb` (and `--config` when the
/// config is not at the default path).
pub fn render_unit(exe: &Path, config_path: Option<&Path>) -> String {
    let mut exec = format!("ExecStart={} serve", systemd_quote(&exe.to_string_lossy()));
    if let Some(c) = config_path {
        exec.push_str(&format!(
            " --config {}",
            systemd_quote(&c.to_string_lossy())
        ));
    }
    let mut out = String::from(
        "# systemd user unit for the loadbearer daemon, written by `lb init`.\n\
         # Rerun `lb init --keep-config` after moving the lb binary.\n",
    );
    for line in UNIT_TEMPLATE.lines().skip_while(|l| l.starts_with('#')) {
        if line.starts_with("ExecStart=") {
            out.push_str(&exec);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// A systemd user manager we can talk to (not on macOS, or WSL without systemd).
fn systemd_available() -> bool {
    cfg!(target_os = "linux")
        && Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

fn user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "$USER".to_string())
}

/// Whether systemd keeps this user's services running after logout.
fn linger_on() -> Option<bool> {
    let user = user_name();
    let out = Command::new("loginctl")
        .args(["show-user", &user, "--property=Linger", "--value"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success());
    match out {
        Some(o) => Some(String::from_utf8_lossy(&o.stdout).trim() == "yes"),
        None => Path::new("/var/lib/systemd/linger")
            .is_dir()
            .then(|| Path::new("/var/lib/systemd/linger").join(&user).exists()),
    }
}

#[derive(Debug, Default, Serialize)]
pub struct ServiceReport {
    pub unit: PathBuf,
    pub exec_start: String,
    /// The unit file was new or changed.
    pub unit_changed: bool,
    /// A changed unit file kept here before it was replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
    pub running: bool,
    pub restarted: bool,
    pub linger: Option<bool>,
}

fn install_service(
    ctx: &Ctx,
    config_changed: bool,
    warnings: &mut Vec<String>,
) -> Result<ServiceReport, Fail> {
    let fail = |m: String| Fail::new(exit::FAILED, m);
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| fail(format!("cannot find the lb binary's path: {e}")))?;
    let custom = (ctx.config_path != config::default_config_path())
        .then(|| std::path::absolute(&ctx.config_path).unwrap_or(ctx.config_path.clone()));
    let text = render_unit(&exe, custom.as_deref());
    let unit = crate::doctor::unit_path();
    let mut r = ServiceReport {
        exec_start: text
            .lines()
            .find(|l| l.starts_with("ExecStart="))
            .unwrap_or_default()
            .trim_start_matches("ExecStart=")
            .to_string(),
        unit: unit.clone(),
        ..Default::default()
    };
    let old = std::fs::read_to_string(&unit).ok();
    if old.as_deref() != Some(text.as_str()) {
        if let Some(dir) = unit.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| fail(format!("cannot create {}: {e}", dir.display())))?;
        }
        if old.is_some() {
            let bak = unit.with_extension("service.bak");
            std::fs::copy(&unit, &bak)
                .map_err(|e| fail(format!("cannot back up {}: {e}", unit.display())))?;
            r.backup = Some(bak);
        }
        std::fs::write(&unit, &text)
            .map_err(|e| fail(format!("cannot write {}: {e}", unit.display())))?;
        r.unit_changed = true;
    }
    systemctl(&["daemon-reload"]).map_err(fail)?;
    systemctl(&["enable", UNIT_NAME]).map_err(fail)?;
    let active = systemctl(&["is-active", "--quiet", UNIT_NAME]).is_ok();
    if active && (r.unit_changed || config_changed) {
        systemctl(&["restart", UNIT_NAME]).map_err(fail)?;
        r.restarted = true;
    } else if !active {
        systemctl(&["start", UNIT_NAME]).map_err(fail)?;
    }
    r.running = systemctl(&["is-active", "--quiet", UNIT_NAME]).is_ok();
    if !r.running {
        warnings.push(format!(
            "{UNIT_NAME}.service is not running. See why: journalctl --user -u {UNIT_NAME} -n 30"
        ));
    }
    r.linger = linger_on();
    if r.linger == Some(false) {
        warnings.push(format!(
            "linger is off, so the daemon stops when you log out. Fix: loginctl enable-linger {}",
            user_name()
        ));
    }
    Ok(r)
}

/// Give a just-started daemon time to answer and probe its hosts, so the
/// checks that follow show real host states.
async fn wait_for_daemon(ctx: &Ctx, cfg: &Config) {
    let Ok(c) = ctx.client() else { return };
    let up = Instant::now() + Duration::from_secs(10);
    while c.health().await.is_err() {
        if Instant::now() > up {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let probed = Instant::now() + Duration::from_secs((cfg.probe_timeout_secs + 5).clamp(5, 30));
    while Instant::now() < probed {
        match c.hosts().await {
            Ok(hs)
                if hs
                    .iter()
                    .all(|h| h.colab || h.status != crate::api::HostStatus::Unknown) =>
            {
                return;
            }
            Err(_) => return,
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

pub async fn run(ctx: &Ctx, a: InitArgs) -> Result<i32, Fail> {
    let path = ctx.config_path.clone();
    let exists = path.exists();
    if exists && !a.force && !a.keep_config {
        return Err(Fail::new(
            exit::CONFIG,
            format!(
                "{} already exists.\nFix: pass --keep-config to keep it and only set up the service, or --force to replace it.",
                path.display()
            ),
        ));
    }
    let mut warnings = Vec::new();
    let mut hosts = Vec::new();
    let write = !(exists && a.keep_config);
    if write {
        let mut picked = a.host.clone();
        let interactive = a.host.is_empty()
            && !a.yes
            && !ctx.json
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal();
        if interactive {
            picked = prompt_hosts()?;
        }
        if !a.no_local {
            let name = a.local_name.clone().unwrap_or_else(local_hostname);
            if !is_safe_name(&name) {
                return Err(Fail::new(
                    exit::USAGE,
                    format!("--local-name {name:?} must use only [A-Za-z0-9_.-]"),
                ));
            }
            hosts.push(NewHost {
                name,
                ssh: None,
                os: Os::Linux,
                os_source: OsSource::Local,
            });
        }
        let mut seen: std::collections::HashSet<&str> =
            hosts.iter().map(|h| h.name.as_str()).collect();
        for h in &picked {
            if !seen.insert(&h.name) {
                return Err(Fail::new(
                    exit::USAGE,
                    format!(
                        "two hosts are called {:?}; rename one (--host NAME=ALIAS, or --local-name NAME)",
                        h.name
                    ),
                ));
            }
        }
        if !picked.is_empty() && !ctx.json {
            println!("Asking each machine for its OS over ssh...");
        }
        hosts.extend(resolve_hosts(&picked));
        for h in &hosts {
            if h.os_source == OsSource::Assumed {
                warnings.push(format!(
                    "could not reach {} over ssh to ask its OS; assumed linux. Check: ssh {}",
                    h.name,
                    h.ssh.as_deref().unwrap_or("")
                ));
            }
        }
        let text = render_config(&hosts);
        Config::parse_at(&text, &path)
            .map_err(|e| Fail::new(exit::USAGE, format!("generated config is invalid: {e:#}")))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                Fail::new(
                    exit::FAILED,
                    format!("cannot create {}: {e}", dir.display()),
                )
            })?;
        }
        crate::colab::write_private(&path, &text, 0o600)
            .map_err(|e| Fail::new(exit::FAILED, format!("{e:#}")))?;
    }
    let cfg = ctx.load_config()?.unwrap_or_default();

    let service = if a.no_service {
        None
    } else if systemd_available() {
        Some(install_service(ctx, write, &mut warnings)?)
    } else {
        let cfg_arg = if path == config::default_config_path() {
            String::new()
        } else {
            format!(" --config {}", path.display())
        };
        warnings.push(format!(
            "systemd user services are not available here, so nothing was installed. Start the daemon yourself and keep it running: lb serve{cfg_arg}  (e.g. in tmux, or under launchd on macOS)"
        ));
        None
    };
    // With --url the checks go to some other daemon: don't wait on it.
    if service.as_ref().is_some_and(|s| s.running) && ctx.url.is_none() {
        wait_for_daemon(ctx, &cfg).await;
    }
    let checks = crate::doctor::checks(ctx).await;
    let ok = checks.iter().all(|c| c.ok);

    if ctx.json {
        print_json(&serde_json::json!({
            "config": path,
            "config_written": write,
            "hosts": hosts,
            "service": service,
            "warnings": warnings,
            "doctor": { "ok": ok, "checks": checks },
        }));
        return Ok(exit::OK);
    }
    if write {
        println!("Wrote {} with {} hosts:", path.display(), hosts.len());
        for h in &hosts {
            let how = match (&h.ssh, h.os_source) {
                (None, _) => "this machine".to_string(),
                (Some(a), OsSource::Probed) => format!("ssh {a}, {} (asked it)", h.os.as_str()),
                (Some(a), OsSource::Assumed) => format!("ssh {a}, {} (assumed)", h.os.as_str()),
                (Some(a), _) => format!("ssh {a}, {}", h.os.as_str()),
            };
            println!("  {:<12} {how}", h.name);
        }
    } else {
        println!("Kept {}.", path.display());
    }
    if let Some(s) = &service {
        if s.unit_changed {
            println!(
                "Installed {} (ExecStart={})",
                s.unit.display(),
                s.exec_start
            );
        }
        if let Some(b) = &s.backup {
            println!("  the old unit is saved as {}", b.display());
        }
        if s.running {
            println!(
                "{UNIT_NAME}.service is {}.",
                if s.restarted { "restarted" } else { "running" }
            );
        }
    }
    for w in &warnings {
        println!("warning: {w}");
    }
    println!("\nChecks (lb doctor):");
    crate::doctor::print_text(&checks);
    println!(
        "\nNext: lb hosts, then lb run --here -- 'cargo test'. Edit {} to add machines or tags.",
        path.display()
    );
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, ssh: Option<&str>, os: Os, src: OsSource) -> NewHost {
        NewHost {
            name: name.into(),
            ssh: ssh.map(String::from),
            os,
            os_source: src,
        }
    }

    #[test]
    fn host_args() {
        let h = parse_host_arg("pc=my-desktop:windows").unwrap();
        assert_eq!(
            h,
            HostArg {
                name: "pc".into(),
                alias: "my-desktop".into(),
                os: Some(Os::Windows)
            }
        );
        let h = parse_host_arg("box").unwrap();
        assert_eq!(
            (h.name.as_str(), h.alias.as_str(), h.os),
            ("box", "box", None)
        );
        let h = parse_host_arg("me@build.example.com:linux").unwrap();
        assert_eq!(h.name, "me-build.example.com");
        assert_eq!(h.alias, "me@build.example.com");
        assert_eq!(h.os, Some(Os::Linux));
        // An unknown suffix stays part of the alias.
        assert_eq!(parse_host_arg("a:22").unwrap().alias, "a:22");
        for bad in ["", "x=", "x=-oProxy", "a b", "bad name=x", "=x"] {
            assert!(parse_host_arg(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_from_aliases() {
        assert_eq!(name_from("pc"), "pc");
        assert_eq!(name_from(".hidden"), "hidden");
        assert_eq!(name_from("a b/c"), "a-b-c");
        assert_eq!(name_from(""), "host");
    }

    #[test]
    fn config_round_trips() {
        let hosts = [
            host("box", None, Os::Linux, OsSource::Local),
            host("pc", Some("my-desktop"), Os::Windows, OsSource::Probed),
            host("gone", Some("asleep"), Os::Linux, OsSource::Assumed),
        ];
        let text = render_config(&hosts);
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.listen.to_string(), config::DEFAULT_LISTEN);
        let [b, p, g] = &cfg.hosts[..] else {
            panic!("three hosts: {text}")
        };
        assert!(b.is_local() && b.name == "box");
        assert_eq!((p.ssh.as_deref(), p.os), (Some("my-desktop"), Os::Windows));
        assert_eq!((g.ssh.as_deref(), g.os), (Some("asleep"), Os::Linux));
        assert!(text.contains("could not ask this machine"));
        // No hosts at all is still a valid config.
        assert!(Config::parse(&render_config(&[])).unwrap().hosts.is_empty());
        // Odd characters are quoted for TOML.
        let odd = render_config(&[host("q", Some("a\"b"), Os::Linux, OsSource::Flag)]);
        assert_eq!(
            Config::parse(&odd).unwrap().hosts[0].ssh.as_deref(),
            Some("a\"b")
        );
    }

    #[test]
    fn os_from_probe_output() {
        assert_eq!(
            classify_os("Windows_NT $env:OS; uname -s\r\n"),
            Some(Os::Windows)
        );
        assert_eq!(classify_os("%OS%\r\nWindows_NT\r\n"), Some(Os::Windows));
        assert_eq!(classify_os("%OS% :OS\nLinux\n"), Some(Os::Linux));
        assert_eq!(classify_os("%OS% :OS\nDarwin\n"), None);
        assert_eq!(classify_os(""), None);
    }

    #[test]
    fn ssh_config_aliases() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("conf.d")).unwrap();
        std::fs::write(
            d.path().join("conf.d/work.conf"),
            "Host build\n  HostName build.example.com\n",
        )
        .unwrap();
        std::fs::write(d.path().join("conf.d/skip.txt"), "Host nope\n").unwrap();
        let main = d.path().join("config");
        std::fs::write(
            &main,
            format!(
                "Include {}/conf.d/*.conf\n# Host commented\nHost pc laptop\n  User me\nhost=box\nHost *.lan !x\nMatch all\nHost pc\nHost \"quoted\"\n",
                d.path().display()
            ),
        )
        .unwrap();
        assert_eq!(
            ssh_aliases(&main),
            ["build", "pc", "laptop", "box", "quoted"]
        );
        assert!(ssh_aliases(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn picking_hosts() {
        let aliases: Vec<String> = ["pc", "laptop", "tf-server"].map(String::from).to_vec();
        let p = pick_aliases("1 3, 1 extra", &aliases).unwrap();
        let names: Vec<_> = p.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["pc", "tf-server", "extra"]);
        assert!(pick_aliases("", &aliases).unwrap().is_empty());
        assert!(pick_aliases("4", &aliases).is_err());
    }

    #[test]
    fn unit_points_at_the_binary() {
        let u = render_unit(Path::new("/opt/lb/bin/lb"), None);
        assert!(u.contains("\nExecStart=/opt/lb/bin/lb serve\n"), "{u}");
        assert!(u.starts_with("# systemd user unit"));
        assert!(!u.contains("%h/.local/bin/lb"));
        assert!(u.contains("[Install]\nWantedBy=default.target"));
        assert_eq!(u.matches("ExecStart=").count(), 1);
        let u = render_unit(
            Path::new("/home/a b/lb"),
            Some(Path::new("/etc/lb/100%.toml")),
        );
        assert!(
            u.contains("\nExecStart=\"/home/a b/lb\" serve --config \"/etc/lb/100%%.toml\"\n"),
            "{u}"
        );
        assert_eq!(systemd_quote("a$b\"c\\"), "\"a$$b\\\"c\\\\\"");
    }
}
