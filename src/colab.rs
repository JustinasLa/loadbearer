//! `lb colab`: lend Google Colab runtimes to lb as hosts.
//!
//! A runtime can't take incoming ssh, so it calls in instead. The notebook
//! cell starts sshd on the runtime and opens a reverse tunnel to this
//! machine (`ssh -R 127.0.0.1:PORT:...`); the daemon then reaches the runtime
//! at `root@127.0.0.1:PORT`. Everything is pinned with keys made here:
//!
//! - `tunnel_key`: the runtime logs in here with it. authorized_keys limits
//!   it to opening the tunnel ports and running `tunnel-guard` (which only
//!   closes a stale tunnel an earlier runtime left on the same port).
//! - `host_key`: the runtime's sshd host key, pinned in `known_hosts` under
//!   the alias `lb-colab`, so host key checking stays on.
//! - `daemon_key`: the daemon logs in to the runtime with it.
//!
//! The runtime gets the private halves through a Colab secret (`lb colab
//! secret`), never through the notebook file.

use crate::config::{COLAB_DAEMON_KEY, COLAB_HOST_KEY_ALIAS, Config, HostConfig};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const RUNTIME_PY: &str = include_str!("colab_runtime.py");
pub const FIRST_PORT: u16 = 22001;
/// Comment on the tunnel key's authorized_keys line; marks the line as ours.
pub const KEY_MARK: &str = "loadbearer-colab-tunnel";
const SECRET_NAME: &str = "LB_COLAB";

/// Where the runtimes dial in. Kept in `setup.json` in the colab dir.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Dial {
    /// Address of this machine as seen from Colab.
    pub host: String,
    pub ssh_port: u16,
    /// Login on this machine for the tunnel key.
    pub user: String,
    /// Colab host name -> tunnel port.
    pub ports: BTreeMap<String, u16>,
}

#[derive(Debug, Clone)]
pub struct SetupOpts {
    pub name: String,
    pub port: Option<u16>,
    /// `HOST[:PORT]` the runtimes reach this machine at.
    pub connect: Option<String>,
    pub user: Option<String>,
    pub authorized_keys: PathBuf,
    pub config_path: PathBuf,
}

pub struct SetupReport {
    pub dir: PathBuf,
    pub notebook: PathBuf,
    pub dial: Dial,
    pub port: u16,
    pub added_host: bool,
}

fn key_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn ensure_key(dir: &Path, name: &str, comment: &str) -> Result<()> {
    let p = key_path(dir, name);
    if p.exists() {
        return Ok(());
    }
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(&p)
        .status()
        .context("cannot run ssh-keygen")?;
    if !st.success() {
        bail!("ssh-keygen failed for {}", p.display());
    }
    Ok(())
}

fn read_pub(dir: &Path, name: &str) -> Result<String> {
    let p = key_path(dir, &format!("{name}.pub"));
    Ok(std::fs::read_to_string(&p)
        .with_context(|| format!("cannot read {}", p.display()))?
        .trim()
        .to_string())
}

/// `type base64` of a public key line (drops the comment).
fn key_body(pub_line: &str) -> String {
    pub_line
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Set a Unix file mode. Colab setup only runs on the daemon's (Linux)
/// machine; elsewhere this only lets the client build.
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Write with mode 0600 (or `mode`) through a temp file and a rename.
pub(crate) fn write_private(path: &Path, text: &str, mode: u32) -> Result<()> {
    let tmp = path.with_extension("lbtmp");
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    set_mode(&tmp, mode)?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// The forced command for the tunnel key.
pub fn guard_script(ports: &[u16]) -> String {
    let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
    format!(
        r#"#!/bin/sh
# loadbearer: the only command the Colab tunnel key may run (lb colab setup).
# "evict PORT" closes a tunnel that an earlier Colab runtime left on PORT.
set -f
set -- $SSH_ORIGINAL_COMMAND
if [ "$#" -ne 2 ] || [ "$1" != evict ]; then
  echo "loadbearer tunnel key: only 'evict PORT' is allowed" >&2; exit 1
fi
case " {ports} " in *" $2 "*) ;; *) echo "port $2 is not a colab port" >&2; exit 1 ;; esac
for p in $(ss -Htlnp "sport = :$2" 2>/dev/null | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u); do
  case "$(cat /proc/$p/comm 2>/dev/null)" in sshd*) kill "$p" ;; esac
done
exit 0
"#,
        ports = ports.join(" ")
    )
}

/// authorized_keys line: the tunnel key may only listen on the colab ports
/// on loopback and run the guard.
///
/// `port-forwarding` turns on local (-L) forwarding too, which would let a
/// leaked key reach anything on this machine's loopback (such as the lb
/// API). `permitopen` to privileged port 1, where nothing listens, closes
/// that: an empty or port-0 permitopen makes sshd reject the whole key.
pub fn tunnel_key_line(pub_line: &str, ports: &[u16], guard: &Path) -> String {
    let mut opts = vec![
        "restrict".to_string(),
        "port-forwarding".to_string(),
        "permitopen=\"127.0.0.1:1\"".to_string(),
    ];
    for p in ports {
        opts.push(format!("permitlisten=\"127.0.0.1:{p}\""));
    }
    opts.push(format!("command=\"{}\"", guard.display()));
    format!("{} {} {KEY_MARK}", opts.join(","), key_body(pub_line))
}

/// Replace our line in an authorized_keys file, keeping every other line.
pub fn merge_authorized_keys(existing: &str, line: &str) -> String {
    let mut out: Vec<&str> = existing
        .lines()
        .filter(|l| !l.trim_end().ends_with(KEY_MARK))
        .collect();
    out.push(line);
    out.join("\n") + "\n"
}

/// First public IPv4 address of this machine, from `hostname -I`.
fn guess_public_ip() -> Option<String> {
    let out = Command::new("hostname").arg("-I").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|a| a.parse::<std::net::Ipv4Addr>().ok())
        .find(|ip| {
            let o = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || (o[0] == 100 && (64..128).contains(&o[1])))
        })
        .map(|ip| ip.to_string())
}

fn parse_connect(s: &str) -> Result<(String, u16)> {
    let (h, p) = match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') || h.starts_with('[') => (
            h.trim_matches(['[', ']']).to_string(),
            p.parse().context("bad port in --connect")?,
        ),
        _ => (s.to_string(), 22),
    };
    let ok = !h.is_empty()
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    if !ok {
        bail!("--connect {s:?} is not a host name or address");
    }
    Ok((h, p))
}

/// This machine's ssh host keys as `host` will be seen from Colab.
fn scan_host_keys(host: &str, port: u16) -> Result<String> {
    let out = Command::new("ssh-keyscan")
        .args(["-T", "5", "-p", &port.to_string(), host])
        .output()
        .context("cannot run ssh-keyscan")?;
    let keys: String = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| format!("{l}\n"))
        .collect();
    if keys.is_empty() {
        bail!(
            "ssh-keyscan found no ssh server at {host}:{port}.\nFix: pass --connect with the address and port Colab can reach this machine's sshd at."
        );
    }
    Ok(keys)
}

fn load_dial(dir: &Path) -> Option<Dial> {
    let text = std::fs::read_to_string(dir.join("setup.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Set up (or update) Colab host `name`. Idempotent.
pub fn setup(o: &SetupOpts) -> Result<SetupReport> {
    if !cfg!(unix) {
        bail!("lb colab setup runs on the daemon's machine, which must be Linux");
    }
    if !crate::config::is_safe_name(&o.name) {
        bail!("host name {:?} must use only [A-Za-z0-9_.-]", o.name);
    }
    let cfg_text = std::fs::read_to_string(&o.config_path).unwrap_or_default();
    let cfg = Config::parse_at(&cfg_text, &o.config_path)
        .with_context(|| format!("in {}", o.config_path.display()))?;
    let dir = cfg.colab_dir_for(&o.config_path);
    std::fs::create_dir_all(&dir)?;
    set_mode(&dir, 0o700)?;
    let old = load_dial(&dir);

    // Ports: the config's colab hosts, then this one.
    let mut ports: BTreeMap<String, u16> =
        old.as_ref().map(|d| d.ports.clone()).unwrap_or_default();
    for h in &cfg.hosts {
        if let Some(c) = &h.colab {
            ports.insert(h.name.clone(), c.port);
        }
    }
    let existing: Option<&HostConfig> = cfg.hosts.iter().find(|h| h.name == o.name);
    let port = match (existing, o.port) {
        (Some(h), want) => match &h.colab {
            None => bail!(
                "host {} is already in the config and is not a colab host; pick another --name",
                o.name
            ),
            Some(c) if want.is_some_and(|w| w != c.port) => bail!(
                "host {} already uses port {}; change it in the config first",
                o.name,
                c.port
            ),
            Some(c) => c.port,
        },
        (None, Some(p)) => p,
        (None, None) => match ports.get(&o.name) {
            Some(p) => *p,
            None => (FIRST_PORT..u16::MAX)
                .find(|p| !ports.values().any(|q| q == p))
                .expect("a free port"),
        },
    };
    if port < 1024 {
        bail!("--port must be 1024 or above");
    }
    if let Some((other, _)) = ports.iter().find(|(n, p)| **p == port && **n != o.name) {
        bail!("port {port} is already used by colab host {other}");
    }
    ports.insert(o.name.clone(), port);

    let (host, ssh_port) = match (&o.connect, &old) {
        (Some(c), _) => parse_connect(c)?,
        (None, Some(d)) => (d.host.clone(), d.ssh_port),
        (None, None) => match guess_public_ip() {
            Some(ip) => (ip, 22),
            None => bail!(
                "cannot tell this machine's public address.\nFix: pass --connect HOST[:PORT] (where Colab can reach this machine's sshd)."
            ),
        },
    };
    let user = match (&o.user, &old) {
        (Some(u), _) => u.clone(),
        (None, Some(d)) => d.user.clone(),
        (None, None) => std::env::var("USER").context("USER is not set; pass --user")?,
    };
    if !crate::config::is_safe_name(&user) {
        bail!("--user {user:?} is not valid");
    }
    let dial = Dial {
        host,
        ssh_port,
        user,
        ports,
    };

    ensure_key(&dir, COLAB_DAEMON_KEY, "loadbearer-daemon")?;
    ensure_key(&dir, "host_key", COLAB_HOST_KEY_ALIAS)?;
    ensure_key(&dir, "tunnel_key", KEY_MARK)?;
    // Check the machine's sshd before touching authorized_keys.
    scan_host_keys(&dial.host, dial.ssh_port)?;

    let all_ports: Vec<u16> = dial.ports.values().copied().collect();
    let guard = dir.join("tunnel-guard");
    write_private(&guard, &guard_script(&all_ports), 0o700)?;
    write_private(
        &dir.join("known_hosts"),
        &format!(
            "{COLAB_HOST_KEY_ALIAS} {}\n",
            key_body(&read_pub(&dir, "host_key")?)
        ),
        0o600,
    )?;

    let ak = &o.authorized_keys;
    if let Some(parent) = ak.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
        set_mode(parent, 0o700)?;
    }
    let before = std::fs::read_to_string(ak).unwrap_or_default();
    let line = tunnel_key_line(&read_pub(&dir, "tunnel_key")?, &all_ports, &guard);
    write_private(ak, &merge_authorized_keys(&before, &line), 0o600)?;

    write_private(
        &dir.join("setup.json"),
        &serde_json::to_string_pretty(&dial)?,
        0o600,
    )?;
    let notebook = dir.join("loadbearer-colab.ipynb");
    write_private(&notebook, &notebook_json(&o.name), 0o644)?;

    let added_host = existing.is_none();
    if added_host {
        let mut text = cfg_text;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text += &format!(
            "\n# Google Colab runtime (added by `lb colab setup`): online while its notebook\n# cell runs; takes only jobs with --requires {name}.\n[[host]]\nname = \"{name}\"\ncolab = {{ port = {port} }}\n",
            name = o.name
        );
        Config::parse_at(&text, &o.config_path).context("the new config would not parse")?;
        if let Some(parent) = o.config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_private(&o.config_path, &text, 0o600)?;
    }
    Ok(SetupReport {
        dir,
        notebook,
        dial,
        port,
        added_host,
    })
}

#[derive(Serialize)]
struct Bundle<'a> {
    v: u32,
    #[serde(flatten)]
    dial: &'a Dial,
    tunnel_key: String,
    host_key: String,
    authorized_key: String,
    known_hosts: String,
}

/// The value of the LB_COLAB Colab secret: base64 JSON with the keys the
/// runtime needs. It holds private keys: paste it only into Colab Secrets.
pub fn secret(config_path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(config_path).unwrap_or_default();
    let cfg = Config::parse_at(&text, config_path)?;
    let dir = cfg.colab_dir_for(config_path);
    let Some(dial) = load_dial(&dir) else {
        bail!("Colab is not set up yet.\nFix: lb colab setup");
    };
    let read =
        |n: &str| std::fs::read_to_string(dir.join(n)).with_context(|| format!("cannot read {n}"));
    let b = Bundle {
        v: 1,
        dial: &dial,
        tunnel_key: read("tunnel_key")?,
        host_key: read("host_key")?,
        authorized_key: read_pub(&dir, COLAB_DAEMON_KEY)?,
        known_hosts: scan_host_keys(&dial.host, dial.ssh_port)?,
    };
    Ok(base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&b)?))
}

/// A Colab notebook with one form cell that lends the runtime to lb.
pub fn notebook_json(host: &str) -> String {
    let code = RUNTIME_PY.replacen(
        "HOST = \"colab\"",
        &format!("HOST = {}", serde_json::to_string(host).expect("string")),
        1,
    );
    let lines = |s: &str| -> Vec<String> { s.split_inclusive('\n').map(String::from).collect() };
    let intro = format!(
        "# loadbearer: lend this runtime to `lb`\n\n\
         1. **Runtime → Change runtime type**: pick a GPU (for renders) or a CPU runtime.\n\
         2. **Secrets** (key icon on the left): add `{SECRET_NAME}` with the output of `lb colab secret` on your box, and switch on notebook access.\n\
         3. Run the cell below and keep this tab open. Jobs with `--requires {host}` run here; the runtime is released after the idle time you set.\n"
    );
    let nb = serde_json::json!({
        "nbformat": 4,
        "nbformat_minor": 0,
        "metadata": {
            "colab": { "provenance": [], "name": "loadbearer-colab.ipynb" },
            "kernelspec": { "name": "python3", "display_name": "Python 3" },
            "accelerator": "GPU"
        },
        "cells": [
            { "cell_type": "markdown", "metadata": {}, "source": lines(&intro) },
            {
                "cell_type": "code",
                "metadata": { "cellView": "form" },
                "execution_count": null,
                "outputs": [],
                "source": lines(&code)
            }
        ]
    });
    serde_json::to_string_pretty(&nb).expect("json") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_key_is_restricted_to_its_ports_and_the_guard() {
        let l = tunnel_key_line(
            "ssh-ed25519 AAAAkey old-comment",
            &[22001, 22002],
            Path::new("/c/tunnel-guard"),
        );
        assert_eq!(
            l,
            "restrict,port-forwarding,permitopen=\"127.0.0.1:1\",permitlisten=\"127.0.0.1:22001\",permitlisten=\"127.0.0.1:22002\",command=\"/c/tunnel-guard\" ssh-ed25519 AAAAkey loadbearer-colab-tunnel"
        );
    }

    #[test]
    fn authorized_keys_merge_keeps_other_keys() {
        let before = "ssh-ed25519 AAAA me@pc\nrestrict ssh-ed25519 OLD loadbearer-colab-tunnel\n";
        let after =
            merge_authorized_keys(before, "restrict ssh-ed25519 NEW loadbearer-colab-tunnel");
        assert_eq!(
            after,
            "ssh-ed25519 AAAA me@pc\nrestrict ssh-ed25519 NEW loadbearer-colab-tunnel\n"
        );
        assert_eq!(merge_authorized_keys("", "x"), "x\n");
    }

    #[test]
    fn guard_only_evicts_known_ports() {
        let g = guard_script(&[22001]);
        let run = |cmd: &str| {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&g)
                .env("SSH_ORIGINAL_COMMAND", cmd)
                .output()
                .unwrap()
                .status
                .code()
        };
        assert_eq!(run("evict 22001"), Some(0));
        assert_eq!(run("evict 22"), Some(1));
        assert_eq!(run("evict *"), Some(1));
        assert_eq!(run("bash -i"), Some(1));
        assert_eq!(run(""), Some(1));
    }

    #[test]
    fn connect_parsing() {
        assert_eq!(parse_connect("1.2.3.4").unwrap(), ("1.2.3.4".into(), 22));
        assert_eq!(
            parse_connect("box.example:2222").unwrap(),
            ("box.example".into(), 2222)
        );
        assert_eq!(
            parse_connect("[2001:db8::1]:22").unwrap(),
            ("2001:db8::1".into(), 22)
        );
        assert!(parse_connect("a b").is_err());
        assert!(parse_connect("-oProxyCommand=x").is_err());
    }

    #[test]
    fn notebook_has_the_cell_with_the_host_name() {
        let nb: serde_json::Value = serde_json::from_str(&notebook_json("colab2")).unwrap();
        let code: String = nb["cells"][1]["source"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect();
        assert!(code.starts_with("#@title loadbearer"));
        assert!(code.contains("HOST = \"colab2\"  #@param"));
        assert!(code.trim_end().ends_with("lb_colab()"));
        assert!(!code.contains("BEGIN OPENSSH PRIVATE KEY"));
    }
}
