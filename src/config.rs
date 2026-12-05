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
    /// GPUs jobs may use. Defaults to the NVIDIA GPUs the probe finds; 0
    /// keeps jobs off this host's GPUs.
    #[serde(default)]
    pub gpus: Option<u32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Subtract CPU load that isn't ours from the free capacity.
    #[serde(default = "yes")]
    pub respect_external_load: bool,
    /// Remote working root. Defaults to `~/.loadbearer`.
    #[serde(default)]
    pub base_dir: Option<String>,
    /// Idle worker shells kept open so a job starts without a new ssh
    /// session. 0 opens one only when a job needs it.
    #[serde(default = "default_warm_sessions")]
    pub warm_sessions: u32,
}

impl HostConfig {
    pub fn is_local(&self) -> bool {
        self.ssh.is_none()
    }

    pub fn shell(&self) -> String {
        match (&self.shell, self.os) {
            (Some(s), _) => s.clone(),
            (None, Os::Linux) => "bash -s".to_string(),
            (None, Os::Windows) => WINDOWS_GIT_BASH.to_string(),
        }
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
    #[serde(default)]
    pub state_dir: Option<String>,
    #[serde(rename = "host", default)]
    pub hosts: Vec<HostConfig>,
}

fn yes() -> bool {
    true
}
fn default_warm_sessions() -> u32 {
    2
}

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

impl Default for Config {
    fn default() -> Self {
        toml::from_str("").expect("empty config parses")
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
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
    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text).context("invalid config TOML")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        Config::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn state_dir(&self) -> PathBuf {
        match &self.state_dir {
            Some(d) => expand_tilde(d),
            None => home_dir().join(".local/state/loadbearer"),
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
        let [contabo, pc, _laptop] = &cfg.hosts[..] else {
            panic!("three hosts");
        };
        assert_eq!((contabo.name.as_str(), pc.name.as_str()), ("contabo", "pc"));
        assert!(contabo.is_local());
        assert_eq!(contabo.reserve_cores, 1);
        assert_eq!(contabo.shell(), "bash -s");
        assert_eq!(pc.ssh.as_deref(), Some("justpc"));
        assert_eq!(pc.os, Os::Windows);
        assert_eq!(pc.shell(), WINDOWS_GIT_BASH);
        assert!(pc.all_tags().contains(&"windows".to_string()));
    }

    #[test]
    fn defaults() {
        let cfg = Config::parse("[[host]]\nname = \"a\"\n").unwrap();
        assert_eq!(cfg.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(cfg.probe_interval_secs, 10);
        assert!(cfg.token.is_none());
        let h = &cfg.hosts[0];
        assert_eq!(h.os, Os::Linux);
        assert!(h.enabled && h.respect_external_load);
        assert_eq!(h.slots, None);
        assert_eq!(h.base_dir(), "~/.loadbearer");
        assert_eq!(h.all_tags(), vec!["linux".to_string(), "a".to_string()]);
        let g = Config::parse("[[host]]\nname='g'\ngpus=1\n").unwrap();
        assert!(g.hosts[0].all_tags().contains(&"gpu".to_string()));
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
    }

    #[test]
    fn tilde_expansion() {
        let home = home_dir();
        assert_eq!(expand_tilde("~/x"), home.join("x"));
        assert_eq!(expand_tilde("/abs"), PathBuf::from("/abs"));
    }
}
