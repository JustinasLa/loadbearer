//! `lb init` end to end, in a fake HOME. `systemctl`, `loginctl` and `ssh`
//! are stand-ins on PATH, so the real user manager and its loadbearer
//! service are never touched.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn script(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A fake HOME with an ssh config, and a bin dir of stand-ins. `systemd`
/// says whether the fake systemctl reaches a user manager.
fn setup(systemd: bool) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("home");
    let bin = d.path().join("bin");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        home.join(".ssh/config"),
        "Host winbox\n  HostName 10.0.0.2\nHost linbox asleep\n",
    )
    .unwrap();
    let log = d.path().join("systemctl.log");
    script(
        &bin,
        "systemctl",
        &format!(
            "echo \"$*\" >> '{log}'\ncase \"$*\" in\n  *show-environment*) exit {};;\n  *is-active*) [ -f '{started}' ] && exit 0; exit 3;;\n  *start*) touch '{started}';;\nesac\nexit 0\n",
            if systemd { 0 } else { 1 },
            log = log.display(),
            started = d.path().join("started").display(),
        ),
    );
    script(&bin, "loginctl", "echo no\n");
    // The OS probe: Windows answers through cmd, Linux through bash.
    script(
        &bin,
        "ssh",
        "[ \"$1\" = -V ] && exit 0\nfor a; do last=$host; host=$a; done\ncase \"$last\" in\n  winbox) echo 'Windows_NT $env:OS; uname -s';;\n  linbox) echo '%OS% :OS'; echo Linux;;\n  *) exit 255;;\nesac\n",
    );
    d
}

fn lb(d: &Path, args: &[&str]) -> (i32, String) {
    let path = format!(
        "{}:{}",
        d.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_lb"))
        // Nothing listens here, so the checks never reach a real daemon.
        .args(["--url", "http://127.0.0.1:9"])
        .args(args)
        .env("HOME", d.join("home"))
        .env("PATH", path)
        .env_remove("LB_CONFIG")
        .env_remove("LB_URL")
        .env_remove("LB_TOKEN")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn init_writes_config_installs_the_service_and_refuses_to_overwrite() {
    let d = setup(true);
    let p = d.path();
    let (code, out) = lb(
        p,
        &[
            "--json",
            "init",
            "--yes",
            "--local-name",
            "here",
            "--host",
            "pc=winbox",
            "--host",
            "linbox",
            "--host",
            "laptop=asleep",
            "--host",
            "box=other:windows",
        ],
    );
    assert_eq!(code, 0, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let os: Vec<(String, String, String)> = v["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["name"].as_str().unwrap().into(),
                h["os"].as_str().unwrap().into(),
                h["os_source"].as_str().unwrap().into(),
            )
        })
        .collect();
    let want = [
        ("here", "linux", "local"),
        ("pc", "windows", "probed"),
        ("linbox", "linux", "probed"),
        ("laptop", "linux", "assumed"),
        ("box", "windows", "flag"),
    ];
    assert_eq!(
        os,
        want.map(|(a, b, c)| (a.into(), b.into(), c.into()))
            .to_vec()
    );
    let warnings = v["warnings"].to_string();
    assert!(warnings.contains("could not reach laptop"), "{warnings}");
    assert!(warnings.contains("enable-linger"), "{warnings}");

    let home = p.join("home");
    let cfg_path = home.join(".config/loadbearer/config.toml");
    let cfg = loadbearer::config::Config::load(&cfg_path).unwrap();
    assert_eq!(cfg.hosts.len(), 5);
    let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let unit =
        std::fs::read_to_string(home.join(".config/systemd/user/loadbearer.service")).unwrap();
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_lb")).unwrap();
    assert!(
        unit.contains(&format!("\nExecStart={} serve\n", exe.display())),
        "{unit}"
    );
    let calls = std::fs::read_to_string(p.join("systemctl.log")).unwrap();
    for c in [
        "--user daemon-reload",
        "--user enable loadbearer",
        "--user start loadbearer",
    ] {
        assert!(calls.contains(c), "no `{c}` in:\n{calls}");
    }
    assert_eq!(v["service"]["running"], true);
    assert_eq!(v["doctor"]["ok"], false, "the daemon is not really there");

    // A second run keeps the config unless told otherwise.
    let before = std::fs::read_to_string(&cfg_path).unwrap();
    let (code, out) = lb(p, &["init", "--yes"]);
    assert_eq!(code, 78, "{out}");
    assert!(out.contains("--force"), "{out}");
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), before);

    // --keep-config only redoes the service: nothing changed, so no restart.
    let (code, out) = lb(p, &["init", "--keep-config"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Kept "), "{out}");
    assert!(
        !std::fs::read_to_string(p.join("systemctl.log"))
            .unwrap()
            .contains("restart")
    );
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), before);

    // --force replaces the config and restarts the running service.
    let (code, out) = lb(
        p,
        &["init", "--yes", "--force", "--no-local", "--host", "linbox"],
    );
    assert_eq!(code, 0, "{out}");
    let cfg = loadbearer::config::Config::load(&cfg_path).unwrap();
    assert_eq!(cfg.hosts.len(), 1);
    assert!(
        std::fs::read_to_string(p.join("systemctl.log"))
            .unwrap()
            .contains("--user restart loadbearer")
    );
    assert!(out.contains("Checks (lb doctor):"), "{out}");
}

#[test]
fn init_without_systemd_writes_the_config_and_says_how_to_run_the_daemon() {
    let d = setup(false);
    let p = d.path();
    let (code, out) = lb(p, &["init", "--yes", "--local-name", "mac"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("lb serve"), "{out}");
    assert!(p.join("home/.config/loadbearer/config.toml").exists());
    assert!(!p.join("home/.config/systemd").exists());
    let calls = std::fs::read_to_string(p.join("systemctl.log")).unwrap();
    assert!(!calls.contains("enable"), "{calls}");
}

#[test]
fn init_rejects_clashing_names() {
    let d = setup(true);
    let (code, out) = lb(
        d.path(),
        &[
            "init",
            "--yes",
            "--local-name",
            "pc",
            "--host",
            "pc=winbox",
            "--no-service",
        ],
    );
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("two hosts are called \"pc\""), "{out}");
    assert!(
        !d.path()
            .join("home/.config/loadbearer/config.toml")
            .exists()
    );
}
