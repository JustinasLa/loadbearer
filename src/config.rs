//! TOML configuration: daemon settings plus one `[[host]]` table per machine.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Default shell for Windows hosts: Git Bash, via its 8.3 path so it needs no
/// quoting from either cmd or PowerShell.
pub const WINDOWS_GIT_BASH: &str = r"C:\PROGRA~1\Git\bin\bash.exe -s";
pub const DEFAULT_LISTEN: &str = "127.0.0.1:7878";
/// Tag every host with a usable GPU gets.
pub const GPU_TAG: &str = "gpu";
/// Tag every Colab host gets.
pub const COLAB_TAG: &str = "colab";
/// The host key every Colab runtime's sshd uses, pinned in the colab dir.
pub const COLAB_HOST_KEY_ALIAS: &str = "lb-colab";
/// Commands the probe looks for when the config has no `tools` key.
pub const DEFAULT_TOOLS: &[&str] = &["cargo", "go", "python3", "node", "docker", "blender"];
/// Tags lb sets itself, so a tool can't be called this. `nvidia` and `amd`
/// mark hosts with that vendor's GPUs (see `GpuVendor::TAGGED`).
const RESERVED_TAGS: &[&str] = &["linux", "windows", GPU_TAG, COLAB_TAG, "nvidia", "amd"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Windows,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Windows => "windows",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub name: String,
    /// ssh alias (from ~/.ssh/config). Leave out for the local machine.
    #[serde(default)]
    pub ssh: Option<String>,
    #[serde(default = "default_os")]
    pub os: Os,
    /// Command that reads a bash script on stdin. Defaults per OS.
    #[serde(default)]
    pub shell: Option<String>,
    /// Job slots. Defaults to the probed core count.
    #[serde(default)]
    pub slots: Option<u32>,
    #[serde(default)]
    pub reserve_cores: u32,
    /// GPUs jobs may use. Defaults to the GPUs the probe finds (NVIDIA,
    /// then AMD); N keeps the first N; 0 keeps jobs off this host's GPUs.
    #[serde(default)]
    pub gpus: Option<u32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Subtract CPU load that isn't ours from the free capacity.
    #[serde(default = "yes")]
    pub respect_external_load: bool,
    /// Run jobs at low CPU priority (nice 10 and best-effort I/O 7 on Linux,
    /// below-normal priority class on Windows) so the machine stays usable.
    #[serde(default = "yes")]
    pub low_cpu_priority: bool,
    /// Remote working root. Defaults to `~/.loadbearer`.
    #[serde(default)]
    pub base_dir: Option<String>,
    /// Size cap in GB for the job caches (`LB_CACHE`) kept on this host;
    /// least recently used ones are removed past it.
    #[serde(default = "default_cache_max_gb")]
    pub cache_max_gb: f64,
    /// Idle worker shells kept open so a job starts without a new ssh
    /// session. 0 opens one only when a job needs it.
    #[serde(default = "default_warm_sessions")]
    pub warm_sessions: u32,
    /// Only take jobs that ask for this host by name or by one of its own
    /// tags (`--requires colab`). Defaults to on for Colab hosts.
    #[serde(default)]
    pub dedicated: Option<bool>,
    /// Only take a job when no other eligible host has room for it.
    /// Defaults to on for the machine the daemon runs on (no `ssh`), which
    /// also runs the daemon and whatever else lives there.
    #[serde(default)]
    pub fallback: Option<bool>,
    /// A Google Colab runtime that dials in over a reverse ssh tunnel (see
    /// `lb colab setup`). Leave `ssh` out.
    #[serde(default)]
    pub colab: Option<ColabHost>,
    /// Where `lb colab setup` keeps keys: set from the config.
    #[serde(skip)]
    pub colab_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColabHost {
    /// Port on this machine's loopback where the runtime's tunnel lands.
    pub port: u16,
    /// Login on the runtime (root on Colab).
    #[serde(default = "default_colab_user")]
    pub user: String,
}

/// How to reach a remote host: ssh options, then the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshDest {
    pub opts: Vec<String>,
    pub dest: String,
}

impl HostConfig {
    pub fn is_local(&self) -> bool {
        self.ssh_dest().is_none()
    }

    pub fn is_dedicated(&self) -> bool {
        self.dedicated.unwrap_or(self.colab.is_some())
    }

    pub fn is_fallback(&self) -> bool {
        self.fallback.unwrap_or(self.is_local())
    }

    /// The ssh options and destination, or None for the local machine.
    pub fn ssh_dest(&self) -> Option<SshDest> {
        if let Some(c) = &self.colab {
            let dir = self.colab_dir.display();
            let opts = [
                format!("Port={}", c.port),
                format!("IdentityFile={dir}/{COLAB_DAEMON_KEY}"),
                "IdentitiesOnly=yes".to_string(),
                format!("HostKeyAlias={COLAB_HOST_KEY_ALIAS}"),
                format!("UserKnownHostsFile={dir}/known_hosts"),
                "StrictHostKeyChecking=yes".to_string(),
            ];
            return Some(SshDest {
                opts: opts
                    .into_iter()
                    .flat_map(|o| ["-o".to_string(), o])
                    .collect(),
                dest: format!("{}@127.0.0.1", c.user),
            });
        }
        self.ssh.as_ref().map(|a| SshDest {
            opts: Vec::new(),
            dest: a.clone(),
        })
    }

    /// What `lb hosts` shows as the way in.
    pub fn ssh_label(&self) -> Option<String> {
        match &self.colab {
            Some(c) => Some(format!("colab tunnel :{}", c.port)),
            None => self.ssh.clone(),
        }
    }

    /// Tags a job must name to run here when the host is dedicated: its
    /// name and its own tags (not os or gpu).
    pub fn opt_in_tags(&self) -> Vec<String> {
        let mut t = vec![self.name.clone()];
        t.extend(self.tags.iter().cloned());
        if self.colab.is_some() && !t.iter().any(|x| x == COLAB_TAG) {
            t.push(COLAB_TAG.to_string());
        }
        t
    }

    pub fn shell(&self) -> String {
        match (&self.shell, self.os) {
            (Some(s), _) => s.clone(),
            // Jobs get the notebook's CUDA and PATH settings.
            (None, _) if self.colab.is_some() => {
                ". ~/.lbcolab/env.sh 2>/dev/null; exec bash -s".to_string()
            }
            (None, Os::Linux) => "bash -s".to_string(),
            (None, Os::Windows) => WINDOWS_GIT_BASH.to_string(),
        }
    }

    /// `cache_max_gb` in KiB, as `du -k` counts.
    pub fn cache_max_kb(&self) -> u64 {
        (self.cache_max_gb.max(0.0) * 1024.0 * 1024.0) as u64
    }

    pub fn base_dir(&self) -> String {
        self.base_dir
            .clone()
            .unwrap_or_else(|| "~/.loadbearer".to_string())
    }

    /// Configured tags plus the OS name and the host name, which always count
    /// as tags (so `requires = ["pc"]` pins a job to the host called pc), and
    /// `gpu` when `gpus` is set above 0. (The daemon adds `gpu` for GPUs it
    /// finds too.)
    pub fn all_tags(&self) -> Vec<String> {
        let mut tags = self.tags.clone();
        let mut auto = vec![self.os.as_str().to_string(), self.name.clone()];
        if self.gpus.unwrap_or(0) > 0 {
            auto.push(GPU_TAG.to_string());
        }
        if self.colab.is_some() {
            auto.push(COLAB_TAG.to_string());
        }
        for t in auto {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        tags
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Bearer token. Required when `listen` is not a loopback address.
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default = "default_probe_interval")]
    pub probe_interval_secs: u64,
    #[serde(default = "default_probe_timeout")]
    pub probe_timeout_secs: u64,
    /// Consecutive probe failures before an online host is marked offline.
    #[serde(default = "default_offline_after")]
    pub offline_after: u32,
    /// How many times a job is requeued after a transport failure.
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// How long a job whose host dropped its connection mid-run waits for
    /// the host to come back, to be picked up there, before it runs again
    /// elsewhere (0: run it again right away).
    #[serde(default = "default_reconnect_secs")]
    pub reconnect_secs: u64,
    /// After a daemon restart, how long a running job waits for its host to
    /// be reachable again, to be picked up there, before it runs again
    /// elsewhere (0: at once).
    #[serde(default = "default_unreachable_grace")]
    pub unreachable_grace_secs: u64,
    #[serde(default)]
    pub state_dir: Option<String>,
    /// Largest log a job may write on the daemon, in MB (0: no cap). Past
    /// it the log keeps the job's first and last output.
    #[serde(default = "default_max_log_mb")]
    pub max_log_mb: u64,
    /// How long finished jobs (with their logs and `--out` files) are
    /// kept, in hours.
    #[serde(default = "default_history_hours")]
    pub history_hours: u64,
    /// A host with less free space than this (MB) on its `base_dir`
    /// filesystem gets no new jobs.
    #[serde(default = "default_min_free_disk_mb")]
    pub min_free_disk_mb: u64,
    /// Workers delete a host's `--repo` mirrors that no job has used for
    /// this many days (0: keep them all).
    #[serde(default = "default_prune_mirrors_days")]
    pub prune_mirrors_days: u32,
    /// Size cap, in GB, for the `--here` snapshots kept on the daemon and
    /// for those cached on each host; least recently used ones go first.
    #[serde(default = "default_snapshot_max_gb")]
    pub snapshot_max_gb: f64,
    /// Keys and files for Colab hosts. Defaults to `colab/` next to the config.
    #[serde(default)]
    pub colab_dir: Option<String>,
    /// Commands the probe looks for on each host's job PATH; each one found
    /// becomes a tag on that host. Defaults to [`DEFAULT_TOOLS`].
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(rename = "host", default)]
    pub hosts: Vec<HostConfig>,
}

fn yes() -> bool {
    true
}
fn default_warm_sessions() -> u32 {
    2
}
fn default_cache_max_gb() -> f64 {
    20.0
}
fn default_colab_user() -> String {
    "root".to_string()
}

/// Key the daemon logs in to Colab runtimes with, in the colab dir.
pub const COLAB_DAEMON_KEY: &str = "daemon_key";

fn default_os() -> Os {
    Os::Linux
}
fn default_listen() -> SocketAddr {
    DEFAULT_LISTEN.parse().expect("valid default")
}
fn default_probe_interval() -> u64 {
    10
}
fn default_probe_timeout() -> u64 {
    20
}
fn default_offline_after() -> u32 {
    3
}
fn default_max_retries() -> u32 {
    2
}
fn default_reconnect_secs() -> u64 {
    600
}
fn default_unreachable_grace() -> u64 {
    1800
}
fn default_max_log_mb() -> u64 {
    100
}
fn default_history_hours() -> u64 {
    24
}
fn default_min_free_disk_mb() -> u64 {
    1024
}
fn default_prune_mirrors_days() -> u32 {
    14
}
fn default_snapshot_max_gb() -> f64 {
    5.0
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str("").expect("empty config parses")
    }
}

pub fn home_dir() -> PathBuf {
    // Windows cmd and PowerShell set USERPROFILE, not HOME (Git Bash sets both).
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand a leading `~/` to $HOME.
pub fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        home_dir()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(p)
    }
}

pub fn default_config_path() -> PathBuf {
    home_dir().join(".config/loadbearer/config.toml")
}

/// Names and tags end up in shell scripts and file paths, so keep them tame.
pub fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !s.starts_with('.')
}

impl Config {
    /// `snapshot_max_gb` in KiB, as `du -k` counts.
    pub fn snapshot_max_kb(&self) -> u64 {
        (self.snapshot_max_gb.max(0.0) * 1024.0 * 1024.0) as u64
    }

    pub fn parse(text: &str) -> Result<Config> {
        Config::parse_at(text, &default_config_path())
    }

    /// Parse a config that lives at `path` (relative paths depend on it).
    pub fn parse_at(text: &str, path: &Path) -> Result<Config> {
        let mut cfg: Config = toml::from_str(text).context("invalid config TOML")?;
        cfg.validate()?;
        let dir = cfg.colab_dir_for(path);
        for h in &mut cfg.hosts {
            h.colab_dir = dir.clone();
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        Config::parse_at(&text, path).with_context(|| format!("in {}", path.display()))
    }

    /// Where Colab keys live for a config file at `path` (always absolute:
    /// the path ends up in authorized_keys and ssh options).
    pub fn colab_dir_for(&self, path: &Path) -> PathBuf {
        let dir = match &self.colab_dir {
            Some(d) => expand_tilde(d),
            None => path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("colab"),
        };
        std::path::absolute(&dir).unwrap_or(dir)
    }

    pub fn state_dir(&self) -> PathBuf {
        match &self.state_dir {
            Some(d) => expand_tilde(d),
            None => home_dir().join(".local/state/loadbearer"),
        }
    }

    /// Names a tool can't have: tags lb sets itself, and host names.
    fn reserved_tag(&self, t: &str) -> bool {
        RESERVED_TAGS.contains(&t) || self.hosts.iter().any(|h| h.name == t)
    }

    /// The commands the probe looks for. A default tool that clashes with a
    /// host name is left out (an explicit one is a config error).
    pub fn probe_tools(&self) -> Vec<String> {
        match &self.tools {
            Some(t) => t.clone(),
            None => DEFAULT_TOOLS
                .iter()
                .filter(|t| !self.reserved_tag(t))
                .map(|t| t.to_string())
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !self.listen.ip().is_loopback() && self.token.as_deref().unwrap_or("").is_empty() {
            bail!(
                "listen = {} is not a loopback address, so `token` is required",
                self.listen
            );
        }
        if self.probe_interval_secs == 0 {
            bail!("probe_interval_secs must be at least 1");
        }
        if !(self.snapshot_max_gb >= 0.0 && self.snapshot_max_gb.is_finite()) {
            bail!("snapshot_max_gb must be 0 or more");
        }
        if self.history_hours == 0 {
            bail!("history_hours must be at least 1");
        }
        for t in self.tools.iter().flatten() {
            if !is_safe_name(t) {
                bail!("tool {t:?} must use only [A-Za-z0-9_.-]");
            }
            if self.reserved_tag(t) {
                bail!(
                    "tool {t:?} clashes with a tag lb sets itself (an OS, gpu, nvidia, amd, colab or a host name); remove it from `tools`"
                );
            }
        }
        let mut seen = std::collections::HashSet::new();
        for h in &self.hosts {
            if !is_safe_name(&h.name) {
                bail!(
                    "host name {:?} must use only letters, digits, '-', '_' or '.'",
                    h.name
                );
            }
            if !seen.insert(h.name.clone()) {
                bail!("duplicate host name {:?}", h.name);
            }
            for t in &h.tags {
                if !is_safe_name(t) {
                    bail!("host {}: tag {:?} must use only [A-Za-z0-9_.-]", h.name, t);
                }
            }
            if let Some(s) = &h.ssh
                && (s.is_empty() || s.starts_with('-') || s.contains(char::is_whitespace))
            {
                bail!("host {}: ssh alias {:?} is not valid", h.name, s);
            }
            if let Some(c) = &h.colab {
                if h.ssh.is_some() {
                    bail!("host {}: a colab host has no `ssh`", h.name);
                }
                if h.os != Os::Linux {
                    bail!("host {}: colab hosts run Linux", h.name);
                }
                if c.port < 1024 {
                    bail!("host {}: colab port must be 1024 or above", h.name);
                }
                if !is_safe_name(&c.user) {
                    bail!("host {}: colab user {:?} is not valid", h.name, c.user);
                }
                let dup = self
                    .hosts
                    .iter()
                    .filter(|o| o.colab.as_ref().is_some_and(|oc| oc.port == c.port))
                    .count();
                if dup > 1 {
                    bail!("colab port {} is used by two hosts", c.port);
                }
            }
            if !(h.cache_max_gb >= 0.0 && h.cache_max_gb.is_finite()) {
                bail!("host {}: cache_max_gb must be 0 or more", h.name);
            }
            if h.slots == Some(0) {
                bail!("host {}: slots must be at least 1", h.name);
            }
            if let Some(slots) = h.slots
                && h.reserve_cores >= slots
            {
                bail!("host {}: reserve_cores must be below slots", h.name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let cfg = Config::parse(include_str!("../examples/config.toml")).unwrap();
        let [server, desktop, _laptop] = &cfg.hosts[..] else {
            panic!("three hosts");
        };
        assert_eq!(
            (server.name.as_str(), desktop.name.as_str()),
            ("server", "desktop")
        );
        assert!(server.is_local() && server.is_fallback());
        assert!(!desktop.is_fallback());
        assert_eq!(server.reserve_cores, 1);
        assert_eq!(server.shell(), "bash -s");
        assert_eq!(desktop.ssh.as_deref(), Some("my-desktop"));
        assert_eq!(desktop.os, Os::Windows);
        assert_eq!(desktop.shell(), WINDOWS_GIT_BASH);
        assert!(desktop.all_tags().contains(&"windows".to_string()));
    }

    #[test]
    fn defaults() {
        let cfg = Config::parse("[[host]]\nname = \"a\"\n").unwrap();
        assert_eq!(cfg.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(cfg.probe_interval_secs, 10);
        assert_eq!(cfg.reconnect_secs, 600);
        assert_eq!(cfg.unreachable_grace_secs, 1800);
        assert_eq!(cfg.history_hours, 24);
        assert!(Config::parse("history_hours = 0\n[[host]]\nname = \"a\"\n").is_err());
        assert!(cfg.token.is_none());
        let h = &cfg.hosts[0];
        assert_eq!(h.os, Os::Linux);
        assert!(h.enabled && h.respect_external_load && h.low_cpu_priority);
        let off = Config::parse("[[host]]\nname='a'\nlow_cpu_priority=false\n").unwrap();
        assert!(!off.hosts[0].low_cpu_priority);
        assert_eq!(h.slots, None);
        assert_eq!(h.base_dir(), "~/.loadbearer");
        assert_eq!(h.cache_max_kb(), 20 * 1024 * 1024);
        let c = Config::parse(
            "[[host]]\nname='a'\ncache_max_gb=5\n[[host]]\nname='b'\ncache_max_gb=0.5\n",
        )
        .unwrap();
        assert_eq!(c.hosts[0].cache_max_kb(), 5 * 1024 * 1024);
        assert_eq!(c.hosts[1].cache_max_kb(), 512 * 1024);
        assert_eq!(c.snapshot_max_kb(), 5 * 1024 * 1024);
        let c = Config::parse("snapshot_max_gb=0.5\n").unwrap();
        assert_eq!(c.snapshot_max_kb(), 512 * 1024);
        assert!(Config::parse("snapshot_max_gb=-1\n").is_err());
        assert_eq!(h.all_tags(), vec!["linux".to_string(), "a".to_string()]);
        let g = Config::parse("[[host]]\nname='g'\ngpus=1\n").unwrap();
        assert!(g.hosts[0].all_tags().contains(&"gpu".to_string()));
    }

    #[test]
    fn colab_hosts() {
        let cfg = Config::parse_at(
            "[[host]]\nname='colab'\ncolab={port=22001}\n",
            Path::new("/cfg/lb/config.toml"),
        )
        .unwrap();
        let h = &cfg.hosts[0];
        assert!(!h.is_local() && h.is_dedicated());
        assert!(h.all_tags().contains(&"colab".to_string()));
        assert_eq!(h.opt_in_tags(), vec!["colab".to_string()]);
        let d = h.ssh_dest().unwrap();
        assert_eq!(d.dest, "root@127.0.0.1");
        assert!(d.opts.contains(&"Port=22001".to_string()));
        assert!(
            d.opts
                .contains(&"UserKnownHostsFile=/cfg/lb/colab/known_hosts".to_string())
        );
        assert!(d.opts.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(h.shell().ends_with("exec bash -s"));
        assert!(!h.is_fallback());
        let plain = Config::parse("[[host]]\nname='pc'\nssh='my-desktop'\n").unwrap();
        assert!(!plain.hosts[0].is_dedicated());
        let f = Config::parse(
            "[[host]]\nname='a'\nfallback=false\n[[host]]\nname='b'\nssh='b'\nfallback=true\n",
        )
        .unwrap();
        assert!(!f.hosts[0].is_fallback() && f.hosts[1].is_fallback());
        assert_eq!(plain.hosts[0].ssh_dest().unwrap().dest, "my-desktop");
        for bad in [
            "[[host]]\nname='c'\nssh='x'\ncolab={port=22001}\n",
            "[[host]]\nname='c'\ncolab={port=22}\n",
            "[[host]]\nname='c'\nos='windows'\ncolab={port=22001}\n",
            "[[host]]\nname='a'\ncolab={port=22001}\n[[host]]\nname='b'\ncolab={port=22001}\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn non_loopback_needs_token() {
        assert!(Config::parse("listen = \"0.0.0.0:7878\"").is_err());
        assert!(Config::parse("listen = \"0.0.0.0:7878\"\ntoken = \"s3cret\"").is_ok());
    }

    #[test]
    fn rejects_bad_hosts() {
        let dup = "[[host]]\nname='a'\n[[host]]\nname='a'\n";
        assert!(Config::parse(dup).is_err());
        assert!(Config::parse("[[host]]\nname='a b'\n").is_err());
        assert!(Config::parse("[[host]]\nname='a'\nssh='-oProxy=x'\n").is_err());
        assert!(Config::parse("[[host]]\nname='a'\nslots=2\nreserve_cores=2\n").is_err());
        assert!(Config::parse("[[host]]\nname='a'\nbogus=1\n").is_err());
        assert!(Config::parse("[[host]]\nname='a'\ntags=['x;y']\n").is_err());
        assert!(Config::parse("[[host]]\nname='a'\ncache_max_gb=-1\n").is_err());
    }

    #[test]
    fn tools() {
        let d = Config::parse("[[host]]\nname='a'\n").unwrap();
        assert_eq!(d.probe_tools(), DEFAULT_TOOLS);
        let none = Config::parse("tools = []\n").unwrap();
        assert!(none.probe_tools().is_empty());
        let own = Config::parse("tools = ['cargo', 'ffmpeg']\n").unwrap();
        assert_eq!(own.probe_tools(), ["cargo", "ffmpeg"]);
        // A default tool named like a host is left out; an explicit one fails.
        let clash = Config::parse("[[host]]\nname='docker'\n").unwrap();
        assert!(!clash.probe_tools().contains(&"docker".to_string()));
        assert!(clash.probe_tools().contains(&"cargo".to_string()));
        for bad in [
            "tools = ['docker']\n[[host]]\nname='docker'\n",
            "tools = ['linux']\n",
            "tools = ['gpu']\n",
            "tools = ['amd']\n",
            "tools = ['colab']\n",
            "tools = ['a;b']\n",
            "tools = ['']\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tilde_expansion() {
        let home = home_dir();
        assert_eq!(expand_tilde("~/x"), home.join("x"));
        assert_eq!(expand_tilde("/abs"), PathBuf::from("/abs"));
    }
}
