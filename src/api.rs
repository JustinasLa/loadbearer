//! JSON types shared by the daemon and the CLI.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What to run. Everything but `command` is optional.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Slots the job needs (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// GPUs the job needs to itself (default 0). They show up in
    /// CUDA_VISIBLE_DEVICES and LB_GPUS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpus: Option<u32>,
    /// RAM in MiB the job needs free on its host. Only hosts with that much
    /// free (minus memory promised to jobs the last probe doesn't show yet)
    /// take it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mb: Option<u64>,
    /// With `gpus`: only GPUs with at least this much memory (MiB) in total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_mem_mb: Option<u64>,
    /// Host tags the job needs, e.g. ["windows"] or ["cargo"].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Environment variables whose values the daemon keeps only in memory:
    /// never in jobs.json, its log or its answers, which show `SECRET_MASK`.
    #[serde(default, skip_serializing_if = "Secrets::is_empty")]
    pub secrets: Secrets,
    /// Git URL to check out into the job's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Snapshot commit (uploaded with `PUT /snapshots/{id}`) to check out
    /// into the job's directory: `lb ... --here`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Directory inside the checkout to start in (relative, no `..`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Globs (relative to where the command started) of files to send back
    /// when the job ends: `lb ... --out GLOB`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out: Vec<String>,
    /// Scope of the job's persistent `LB_CACHE` dir (default: the repo, or
    /// "default" without one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    /// Kill the job after this many seconds of running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Give up if no host has taken the job after this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shards: Option<u32>,
    /// Reruns after a lost connection or a daemon restart (default: config max_retries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    /// Free-form label shared by jobs submitted together (batch/shard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Queue priority (default normal). Higher-priority jobs are tried first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
}

impl JobSpec {
    pub fn cpus(&self) -> u32 {
        self.cpus.unwrap_or(1).max(1)
    }
    pub fn gpus(&self) -> u32 {
        self.gpus.unwrap_or(0)
    }
    pub fn mem_mb(&self) -> u64 {
        self.mem_mb.unwrap_or(0)
    }
    pub fn gpu_mem_mb(&self) -> u64 {
        self.gpu_mem_mb.unwrap_or(0)
    }
    pub fn priority(&self) -> Priority {
        self.priority.unwrap_or_default()
    }
}

/// Queue priority. Ordered low < normal < high.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

impl Priority {
    pub const ALL: [Priority; 3] = [Priority::Low, Priority::Normal, Priority::High];
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
        }
    }
}

/// What a secret's value looks like once the daemon has it.
pub const SECRET_MASK: &str = "***";

/// Secret environment variables, name to value. `Debug` shows names only.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct Secrets(pub BTreeMap<String, String>);

impl Secrets {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The same names, every value replaced by `SECRET_MASK`.
    pub fn masked(&self) -> Secrets {
        Secrets(
            self.0
                .keys()
                .map(|k| (k.clone(), SECRET_MASK.to_string()))
                .collect(),
        )
    }
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|k| (k, SECRET_MASK)))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    /// Never got a real exit code: transport failures, no host, daemon restart.
    Error,
}

impl JobState {
    pub fn is_done(self) -> bool {
        !matches!(self, JobState::Queued | JobState::Running)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::TimedOut => "timed_out",
            JobState::Error => "error",
        }
    }
}

/// A job as the API returns it and as the daemon saves it in `jobs.json`.
/// A daemon must start on the `jobs.json` an older version wrote, so a field
/// added later needs `#[serde(default)]` (an `Option` is fine without it);
/// `daemon::tests::loads_jobs_json_from_0_1` checks a saved file still loads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub spec: JobSpec,
    pub state: JobState,
    /// Host of the current or last attempt.
    pub host: Option<String>,
    pub attempts: u32,
    #[serde(default)]
    pub hosts_tried: Vec<String>,
    /// GPU indices the current or last attempt held, numbered as the
    /// vendor's tool (`nvidia-smi`, `rocm-smi`) numbers them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_ids: Vec<u32>,
    /// Vendor of the GPUs in `gpu_ids` (a job's GPUs are all one vendor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_vendor: Option<GpuVendor>,
    pub exit_code: Option<i32>,
    /// Size of the `--out` files the job sent back (fetch them with
    /// `GET /jobs/{id}/out`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_bytes: Option<u64>,
    pub error: Option<String>,
    /// Machine-readable reason for `error` (e.g. "no_eligible_host", "transport").
    #[serde(default)]
    pub error_kind: Option<String>,
    /// Unix milliseconds.
    pub submitted_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
}

impl Job {
    pub fn duration_secs(&self) -> Option<f64> {
        let end = self.finished_at?;
        Some(end.saturating_sub(self.started_at?) as f64 / 1000.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    Unknown,
    Online,
    Offline,
}

impl HostStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            HostStatus::Unknown => "unknown",
            HostStatus::Online => "online",
            HostStatus::Offline => "offline",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub name: String,
    pub ssh: Option<String>,
    /// A Google Colab runtime that dials in when its notebook runs.
    #[serde(default)]
    pub colab: bool,
    /// Non-empty on a dedicated host: a job must require one of these tags.
    #[serde(default)]
    pub opt_in: Vec<String>,
    pub os: String,
    pub status: HostStatus,
    /// false while drained.
    pub enabled: bool,
    /// Set after a transport failure until the next good probe.
    pub suspect: bool,
    pub cores: Option<u32>,
    pub slots: Option<u32>,
    pub reserve: u32,
    /// cpus held by our running jobs.
    pub used: u32,
    pub running_jobs: u32,
    /// Busy cores that aren't ours.
    pub external: u32,
    /// Slots free for new 1-cpu jobs right now (0 unless schedulable).
    pub free: u32,
    pub busy: Option<f64>,
    /// Free RAM at the last probe (Linux MemAvailable).
    pub mem_free_mb: Option<u64>,
    /// Free and total space on the filesystem that holds the host's
    /// `base_dir`, as last probed.
    #[serde(default)]
    pub disk_free_mb: Option<u64>,
    #[serde(default)]
    pub disk_total_mb: Option<u64>,
    /// Free disk is below `min_free_disk_mb`, so no new jobs go here.
    #[serde(default)]
    pub disk_low: bool,
    /// Physical RAM; None until probed (or if the probe can't tell).
    #[serde(default)]
    pub mem_total_mb: Option<u64>,
    /// RAM promised to `--mem` jobs that the last probe doesn't show yet.
    /// A `--mem` job needs `mem_free_mb - mem_reserved_mb` free.
    #[serde(default)]
    pub mem_reserved_mb: u64,
    pub load1: Option<f64>,
    /// `/proc/pressure/cpu` `some avg10` in percent (Linux with PSI).
    #[serde(default)]
    pub cpu_pressure: Option<f64>,
    /// More runnable tasks than cores: load1 above the core count, with CPU
    /// pressure (where known) confirming it. No new jobs until it drops.
    #[serde(default)]
    pub overloaded: bool,
    /// Only gets jobs no other eligible host has room for.
    #[serde(default)]
    pub fallback: bool,
    pub uname: Option<String>,
    /// Every tag `--requires` matches: config tags, OS, host name, `gpu`,
    /// `colab` and the tools found on PATH.
    pub tags: Vec<String>,
    /// The configured tools the last good probe found on the job PATH.
    #[serde(default)]
    pub tools: Vec<String>,
    /// GPUs jobs may use, as last probed.
    #[serde(default)]
    pub gpus: Vec<GpuInfo>,
    /// GPUs free for a new job right now (0 unless schedulable).
    #[serde(default)]
    pub gpus_free: u32,
    pub last_error: Option<String>,
    pub last_probe_secs_ago: Option<u64>,
    /// Worker shells open on the host and waiting for a job.
    #[serde(default)]
    pub idle_workers: u32,
    /// How jobs reach the host: "worker" (a shell that stays open),
    /// "worker-powershell" (the same, started through PowerShell) or
    /// "per-job" (a new ssh session for every job). None until first used.
    #[serde(default)]
    pub session_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub index: u32,
    /// Older daemons only found NVIDIA GPUs.
    #[serde(default)]
    pub vendor: GpuVendor,
    pub name: String,
    pub mem_mb: u64,
    pub mem_used_mb: u64,
    pub util: u32,
    /// "free", "lb" (held by one of our jobs) or "busy" (used by other work).
    pub state: String,
}

/// Who made a GPU, which decides how the probe finds it and which variable
/// hands it to a job.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    /// Found with `nvidia-smi`; jobs get `CUDA_VISIBLE_DEVICES`.
    #[default]
    Nvidia,
    /// Found with `rocm-smi` or `amd-smi`; jobs get `ROCR_VISIBLE_DEVICES`.
    Amd,
    /// Set with `gpus = N` in the config but not seen by a probe; jobs get
    /// `CUDA_VISIBLE_DEVICES`.
    Unknown,
}

impl GpuVendor {
    /// Vendors that are also host tags (`--requires nvidia`).
    pub const TAGGED: [GpuVendor; 2] = [GpuVendor::Nvidia, GpuVendor::Amd];

    pub fn as_str(self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "nvidia",
            GpuVendor::Amd => "amd",
            GpuVendor::Unknown => "unknown",
        }
    }

    /// The vendor a `--requires` tag names, if any.
    pub fn from_tag(tag: &str) -> Option<GpuVendor> {
        GpuVendor::TAGGED.into_iter().find(|v| v.as_str() == tag)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    /// "bad_request", "not_found", "unauthorized", "no_eligible_host", "conflict".
    pub code: String,
}

pub const HDR_NEXT_OFFSET: &str = "x-lb-next-offset";
pub const HDR_DONE: &str = "x-lb-done";
pub const HDR_STATE: &str = "x-lb-state";
pub const HDR_HOST: &str = "x-lb-host";
pub const HDR_BASE: &str = "x-lb-base";
/// On every daemon answer: the daemon's version, so `lb` can warn when it
/// talks to a daemon from another release.
pub const HDR_VERSION: &str = "x-lb-version";
/// Longest a request may ask the daemon to wait for news.
pub const MAX_WAIT_MS: u64 = 25_000;

/// A job and how much of its log the caller already has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchItem {
    pub id: String,
    pub offset: u64,
}

/// `POST /watch`: wait until any of the jobs has new output or finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchRequest {
    pub jobs: Vec<WatchItem>,
    /// How long to wait if there is nothing new yet.
    #[serde(default)]
    pub wait_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchUpdate {
    pub id: String,
    /// New log bytes, base64.
    pub data: String,
    pub next_offset: u64,
    /// The job is finished and all of its log has been sent.
    pub done: bool,
    pub job: Job,
}

/// Only the jobs with news; empty if the wait ran out.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchResponse {
    pub updates: Vec<WatchUpdate>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_json_roundtrip_and_defaults() {
        let s: JobSpec = serde_json::from_str(r#"{"command":"make test"}"#).unwrap();
        assert_eq!(s.cpus(), 1);
        assert!(s.requires.is_empty());
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"command":"make test"}"#);
        assert!(serde_json::from_str::<JobSpec>(r#"{"command":"x","bogus":1}"#).is_err());
        assert_eq!(s.priority(), Priority::Normal);
        let s: JobSpec = serde_json::from_str(r#"{"command":"x","priority":"high"}"#).unwrap();
        assert_eq!(s.priority(), Priority::High);
        assert!(Priority::Low < Priority::Normal && Priority::Normal < Priority::High);
    }

    #[test]
    fn secrets_debug_hides_values() {
        let mut s: JobSpec =
            serde_json::from_str(r#"{"command":"x","secrets":{"TOKEN":"hunter2"}}"#).unwrap();
        assert_eq!(s.secrets.0["TOKEN"], "hunter2");
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2") && dbg.contains("TOKEN"), "{dbg}");
        s.secrets = s.secrets.masked();
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"command":"x","secrets":{"TOKEN":"***"}}"#
        );
    }

    #[test]
    fn states() {
        assert!(!JobState::Running.is_done());
        assert!(JobState::TimedOut.is_done());
        assert_eq!(
            serde_json::to_string(&JobState::TimedOut).unwrap(),
            "\"timed_out\""
        );
    }
}
