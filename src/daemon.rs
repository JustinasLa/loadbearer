//! The coordinator: host state, probe loop, dispatcher and job runner.

use crate::api::{
    FREE_RESTART_RERUNS, GpuInfo, GpuVendor, HostInfo, HostStatus, Job, JobSpec, JobState,
    Priority, RecoverState, RecoveredJob, Recovery, SECRET_MASK, WaitingJob, now_ms,
};
use crate::config::{Config, GPU_TAG, HostConfig, is_safe_name};
use crate::joblog::JobLog;
use crate::probe::{self, ProbeResult};
use crate::scheduler::{self, Demand, GpuView, HostView};
use crate::script::{self, JobLine, Marker, WorkerScript};
use crate::secretstore::{self, Keeping, NoStore, SecretStore, Secrets};
use crate::transport::{self, JOBS_PER_MUX, Launch, Mux, last_line};
use crate::worker::{Ev, Session};
use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

/// Most finished jobs kept, however recent (`history_hours` is the usual
/// limit): a day of a sweep that runs 2,000 jobs an hour. About 1 KB each
/// in `history.jsonl`, which only grows by the jobs that finish.
const KEEP_FINISHED: usize = 50_000;
/// Most bytes the logs and `--out` files of finished jobs take together;
/// past it the oldest of those jobs are forgotten.
const KEEP_FINISHED_BYTES: u64 = 10 << 30;
/// Finished jobs, one JSON line each, appended as they finish (jobs.json
/// holds the others).
const HISTORY: &str = "history.jsonl";
/// How long to wait for a job to exit after asking the host to kill it.
const KILL_GRACE: Duration = Duration::from_secs(30);
const MAX_LOG_CHUNK: usize = 256 * 1024;
/// Concurrent probe/cancel sessions per host.
const CTL_SESSIONS: usize = 6;
/// A GPU at or above this utilization, with no job of ours on it, is
/// treated as busy with other work (a game, another render).
const GPU_BUSY_UTIL: u32 = 50;
/// A `--mem` job's memory stays promised on top of the probed free memory
/// until a probe that began this long after the job started: by then the
/// job has had time to allocate it and the probe shows it as used.
const MEM_SETTLE: Duration = Duration::from_secs(10);
/// How long a new worker may take to start its shell and report ready.
const WORKER_READY: Duration = Duration::from_secs(30);
/// How long a worker may take to answer the ping that checks its stdin.
const WORKER_PONG: Duration = Duration::from_secs(6);
/// Pause before that ping, so the worker is already waiting on an empty stdin
/// (the case that fails under a PowerShell default shell).
const PING_SETTLE: Duration = Duration::from_millis(300);
/// An idle worker deletes the work dirs of its finished jobs after this long.
const GC_AFTER_IDLE: Duration = Duration::from_millis(200);
/// Uploaded snapshots no queued or running job needs are deleted after this long.
const SNAPSHOT_TTL: Duration = Duration::from_secs(24 * 3600);
/// Snapshots used this recently stay even over `snapshot_max_gb`: the client
/// that just found or uploaded one is about to submit jobs that need it.
const SNAPSHOT_GRACE: Duration = Duration::from_secs(600);
/// Snapshots that expired are freed from `store.git` (a repack) at most this
/// often; going over `snapshot_max_gb` repacks at the next sweep.
const SNAPSHOT_GC_EVERY: Duration = Duration::from_secs(1800);
/// `--out` files nobody fetched are deleted after this long.
const OUT_TTL: Duration = Duration::from_secs(24 * 3600);
/// Idle workers beyond a host's `warm_sessions` close after this long.
const IDLE_TTL: Duration = Duration::from_secs(60);
/// How long a retiring worker gets to delete its dirs before it is killed.
const WORKER_EXIT: Duration = Duration::from_secs(10);
/// Of a stop's grace, what is kept back after letting jobs in setup finish
/// it: time to let go of the ones that didn't and save the state.
const SETUP_MARGIN: Duration = Duration::from_secs(5);

/// How jobs reach a host's shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Long-lived workers that take one line per job.
    Stream(Launch),
    /// The shell can't read from a stdin that stays open: one session per
    /// job, with the script and the job written at once.
    Oneshot,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Stream(Launch::Plain) => "worker",
            Mode::Stream(Launch::Pump) => "worker-powershell",
            Mode::Oneshot => "per-job",
        }
    }
}

/// A worker waiting for a job. Dropping it closes the worker.
/// Room that waiting jobs of one priority hold back on a host.
#[derive(Clone, Copy, Default)]
struct Claim {
    cpus: u32,
    /// Whole GPUs waiting jobs need: held back from lower-priority jobs, and
    /// from shared jobs of the same priority (so a stream of shared jobs
    /// can't keep every GPU partly busy forever).
    gpus: u32,
    /// One GPU per waiting shared job: held back from lower-priority jobs.
    shared_gpus: u32,
    mem_mb: u64,
}

/// A GPU on a host: indices are per vendor, so a box with an NVIDIA and an
/// AMD card has two GPU 0s.
type GpuKey = (GpuVendor, u32);

/// A running job's share of a GPU (`--gpus 0.5`, or `--gpu-mem` alone).
struct GpuShare {
    job: String,
    key: GpuKey,
    /// Thousandths of the GPU.
    milli: u32,
    /// GPU memory it was promised.
    mem_mb: u64,
    since: Instant,
}

/// Memory a running `--mem` job was promised on a host.
struct MemHold {
    job: String,
    mb: u64,
    since: Instant,
}

struct IdleWorker {
    id: u64,
    tx: mpsc::Sender<Assignment>,
}

/// One attempt at a job, handed to a worker.
struct Assignment {
    job_id: String,
    line: String,
    /// The line for a shell that needs all of its input at once: the
    /// snapshot (if any) is sent with it instead of on request.
    push_line: String,
    /// The job's `--here` snapshot commit id.
    snapshot: Option<String>,
    log: JobLog,
    stop_rx: watch::Receiver<Option<Stop>>,
    timeout_secs: Option<u64>,
    /// When the attempt times out (it may have started under an earlier daemon).
    timeout_at: Option<Instant>,
    /// Bytes of the command's output the daemon already has from this
    /// attempt (non-zero when picking up a job an earlier daemon started).
    offset: u64,
    reply: oneshot::Sender<Outcome>,
}

/// Why the daemon is shutting down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutdown {
    /// It comes back soon (`systemctl restart`, a reboot): running jobs
    /// keep running and the next daemon picks them up.
    Restart,
    /// A real stop (`systemctl stop`, Ctrl-C): running jobs are killed and
    /// queued again, as if the daemon had never started them.
    Stop,
}

/// Why the daemon picks a running attempt up again.
enum Reattach {
    /// The daemon restarted while the job ran.
    Restart,
    /// The connection the attempt ran on dropped; this is how it ended.
    Dropped(Outcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Cancel,
    Timeout,
    /// The daemon is shutting down: stop following the attempt and leave
    /// the job running on its host for the next daemon to pick up.
    Detach,
}

/// What the daemon must remember about a running attempt to pick it up
/// again after a restart. Saved in `attempts.json`.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct AttemptRt {
    /// Bytes of the command's output received so far.
    offset: u64,
    /// When the attempt started (unix ms), for its `--timeout`.
    since: u64,
    /// A planned stop caught it before its command started: running it
    /// again doesn't use a retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_setup: bool,
    /// While the command runs: how many bytes of the job's log are not its
    /// output. Everything after them is, so after a crash the log's length
    /// minus this is exactly how much output the daemon got, however old
    /// `offset` is. Saved whenever it changes (when the command starts, and
    /// around an `[lb]` line), never per output line. `None` when the log
    /// stops being only output: after the command, or once the log is full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_other: Option<u64>,
    /// Since when (unix ms) its host couldn't be reached to pick it up after
    /// a restart (0: it could, or nobody tried yet). Kept across restarts so
    /// `unreachable_grace_secs` counts from the first failure.
    #[serde(default, skip_serializing_if = "is_zero")]
    unreachable_since: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Error returned to API callers.
#[derive(Debug, Clone)]
pub struct ApiErr {
    pub status: u16,
    pub code: &'static str,
    pub msg: String,
}

impl ApiErr {
    fn new(status: u16, code: &'static str, msg: impl Into<String>) -> Self {
        ApiErr {
            status,
            code,
            msg: msg.into(),
        }
    }
    fn bad(msg: impl Into<String>) -> Self {
        Self::new(400, "bad_request", msg)
    }
    fn not_found(what: &str, name: &str) -> Self {
        Self::new(404, "not_found", format!("{what} {name} not found"))
    }
}

struct HostRt {
    cfg: HostConfig,
    tags: Vec<String>,
    /// Dedicated hosts: the tags a job must require to run here.
    opt_in: Option<Vec<String>>,
    status: HostStatus,
    enabled: bool,
    suspect: bool,
    probe: Option<ProbeResult>,
    probed_at: Option<Instant>,
    /// Our cpus while the last probe ran, used to work out external load.
    used_at_probe: u32,
    failures: u32,
    last_error: Option<String>,
    used: u32,
    running: u32,
    /// GPUs our running jobs hold.
    gpus_held: Vec<GpuKey>,
    /// GPUs we held, or shared, while the last probe ran: their load is ours.
    gpus_held_at_probe: Vec<GpuKey>,
    /// Shares of GPUs our running shared jobs hold.
    gpu_shares: Vec<GpuShare>,
    /// Memory promised to our running `--mem` jobs.
    mem_holds: Vec<MemHold>,
    /// When the last good probe began.
    probe_began: Option<Instant>,
    mux: Vec<u32>,
    /// One lock per ssh pool so only one connection sets up its master.
    mux_locks: Vec<Arc<tokio::sync::Mutex<()>>>,
    /// When each job ssh pool's control master was last confirmed alive.
    mux_warmed: Vec<Option<Instant>>,
    ctl_lock: Arc<tokio::sync::Mutex<()>>,
    /// When the control ssh master was last confirmed alive.
    ctl_warmed: Option<Instant>,
    /// Caps concurrent probe/cancel sessions (sshd MaxSessions is 10).
    ctl_sem: Arc<tokio::sync::Semaphore>,
    probing: bool,
    /// None until the first worker has found out what the host's shell can do.
    mode: Option<Mode>,
    /// Only one worker at a time finds that out.
    detect_lock: Arc<tokio::sync::Mutex<()>>,
    /// `min_free_disk_mb` from the config.
    min_disk_mb: u64,
    idle: Vec<IdleWorker>,
    /// Warm workers that are starting and not idle yet.
    warming: u32,
}

impl HostRt {
    /// The daemon lost its connection to a job here: check the host again
    /// before it gets more work, and drop sessions that may be dead too.
    fn lost(&mut self, msg: &str) {
        self.suspect = true;
        self.idle.clear();
        self.clear_warmed();
        self.last_error = Some(msg.to_string());
    }

    /// Give back the room a job's attempt held here.
    fn release(&mut self, job: &Job) {
        let id = job.id.as_str();
        self.used = self.used.saturating_sub(job.spec.cpus());
        self.running = self.running.saturating_sub(1);
        if job.spec.gpu_share_milli().is_some() {
            self.gpu_shares.retain(|s| s.job != id);
        } else {
            let vendor = job.gpu_vendor.unwrap_or_default();
            self.gpus_held
                .retain(|k| k.0 != vendor || !job.gpu_ids.contains(&k.1));
        }
        self.mem_holds.retain(|m| m.job != id);
    }

    fn new(cfg: HostConfig, min_disk_mb: u64) -> HostRt {
        HostRt {
            tags: cfg.all_tags(),
            opt_in: cfg.is_dedicated().then(|| cfg.opt_in_tags()),
            status: HostStatus::Unknown,
            enabled: cfg.enabled,
            suspect: false,
            probe: None,
            probed_at: None,
            used_at_probe: 0,
            failures: 0,
            last_error: None,
            used: 0,
            running: 0,
            gpus_held: Vec::new(),
            gpus_held_at_probe: Vec::new(),
            gpu_shares: Vec::new(),
            mem_holds: Vec::new(),
            probe_began: None,
            mux: Vec::new(),
            mux_locks: Vec::new(),
            mux_warmed: Vec::new(),
            ctl_lock: Arc::new(tokio::sync::Mutex::new(())),
            ctl_warmed: None,
            ctl_sem: Arc::new(tokio::sync::Semaphore::new(CTL_SESSIONS)),
            probing: false,
            mode: None,
            detect_lock: Arc::new(tokio::sync::Mutex::new(())),
            idle: Vec::new(),
            warming: 0,
            min_disk_mb,
            cfg,
        }
    }

    fn slots(&self) -> Option<u32> {
        self.cfg.slots.or(self.probe.as_ref().map(|p| p.cores))
    }

    /// More runnable tasks than cores (see [`scheduler::overloaded`]).
    /// Ignored, like other outside load, with `respect_external_load = false`.
    fn overloaded(&self) -> bool {
        self.cfg.respect_external_load
            && self
                .probe
                .as_ref()
                .is_some_and(|p| scheduler::overloaded(p.cores, p.load1, p.cpu_pressure))
    }

    fn external(&self) -> u32 {
        match (&self.probe, self.cfg.respect_external_load) {
            (Some(p), true) => scheduler::external_cores(p.busy, self.used_at_probe),
            _ => 0,
        }
    }

    /// GPUs jobs may use: the probed ones, NVIDIA first (only the first
    /// `gpus` if that is set), or `0..gpus` of unknown vendor when the probe
    /// finds none.
    fn gpu_ids(&self) -> Vec<GpuKey> {
        let probed: Vec<GpuKey> = self
            .probe
            .as_ref()
            .map(|p| p.gpus.iter().map(|g| (g.vendor, g.index)).collect())
            .unwrap_or_default();
        match self.cfg.gpus {
            Some(n) if probed.is_empty() => (0..n).map(|i| (GpuVendor::Unknown, i)).collect(),
            Some(n) => probed.into_iter().take(n as usize).collect(),
            None => probed,
        }
    }

    fn probed_gpu(&self, key: GpuKey) -> Option<&probe::Gpu> {
        self.probe
            .as_ref()?
            .gpus
            .iter()
            .find(|g| (g.vendor, g.index) == key)
    }

    /// A GPU none of our jobs held at the last probe, but that was busy then.
    fn gpu_busy_elsewhere(&self, key: GpuKey) -> bool {
        self.cfg.respect_external_load
            && !self.gpus_held_at_probe.contains(&key)
            && self
                .probed_gpu(key)
                .is_some_and(|g| g.util >= GPU_BUSY_UTIL)
    }

    /// Total memory of a GPU, 0 if unknown.
    fn gpu_mem(&self, key: GpuKey) -> u64 {
        self.probed_gpu(key).map_or(0, |g| g.mem_mb)
    }

    /// GPUs our jobs use, whole or shared.
    fn gpus_in_use(&self) -> Vec<GpuKey> {
        let mut keys = self.gpus_held.clone();
        keys.extend(self.gpu_shares.iter().map(|s| s.key));
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// What our shared jobs hold on a GPU: (jobs, thousandths, promised
    /// memory, memory promised to jobs the last probe can't show yet).
    fn gpu_share_load(&self, key: GpuKey) -> (u32, u32, u64, u64) {
        let mut load = (0, 0, 0, 0);
        for s in self.gpu_shares.iter().filter(|s| s.key == key) {
            load.0 += 1;
            load.1 += s.milli;
            load.2 += s.mem_mb;
            if self.probe_began.is_none_or(|b| b < s.since + MEM_SETTLE) {
                load.3 += s.mem_mb;
            }
        }
        load
    }

    fn gpu_view(&self, key: GpuKey) -> GpuView {
        let mem_mb = self.gpu_mem(key);
        let used = self.probed_gpu(key).map_or(0, |g| g.mem_used_mb);
        let (jobs, milli, promised, unsettled) = self.gpu_share_load(key);
        let open = !self.gpus_held.contains(&key) && !self.gpu_busy_elsewhere(key);
        GpuView {
            vendor: key.0,
            mem_mb,
            free: open && jobs == 0,
            open,
            share_used: milli,
            mem_room_mb: scheduler::gpu_mem_room(mem_mb, used, unsettled, promised),
        }
    }

    /// Memory promised to `--mem` jobs that the last probe can't be trusted
    /// to show yet (see [`scheduler::mem_free_for_jobs`]).
    fn mem_unsettled(&self) -> u64 {
        self.mem_holds
            .iter()
            .filter(|m| self.probe_began.is_none_or(|b| b < m.since + MEM_SETTLE))
            .map(|m| m.mb)
            .sum()
    }

    /// Config tags, plus `gpu` and each vendor's tag (`nvidia`, `amd`) once
    /// a usable GPU has been found, and the tools the last good probe found
    /// on PATH.
    fn refresh_tags(&mut self) {
        let mut tags = self.cfg.all_tags();
        let mut add = |t: &str| {
            if !tags.iter().any(|x| x == t) {
                tags.push(t.to_string());
            }
        };
        let gpus = self.gpu_ids();
        if !gpus.is_empty() {
            add(GPU_TAG);
        }
        for v in GpuVendor::TAGGED {
            if gpus.iter().any(|g| g.0 == v) {
                add(v.as_str());
            }
        }
        for t in self.tools() {
            add(t);
        }
        self.tags = tags;
    }

    /// Tools the last good probe found (none before the first one).
    fn tools(&self) -> &[String] {
        self.probe.as_ref().map_or(&[], |p| &p.tools)
    }

    fn schedulable(&self) -> bool {
        self.status == HostStatus::Online
            && self.enabled
            && !self.suspect
            && self.slots().is_some()
            && !self.disk_low()
    }

    /// The last probe found less free disk than `min_free_disk_mb`.
    fn disk_low(&self) -> bool {
        self.probe
            .as_ref()
            .and_then(|p| p.disk_free_mb)
            .is_some_and(|f| f < self.min_disk_mb)
    }

    fn view(&self) -> HostView<'_> {
        HostView {
            name: &self.cfg.name,
            schedulable: self.schedulable(),
            probed: self.probe.is_some(),
            slots: self.slots().unwrap_or(0),
            reserve: self.cfg.reserve_cores,
            used: self.used,
            external: self.external(),
            tags: &self.tags,
            gpus: self
                .gpu_ids()
                .into_iter()
                .map(|k| self.gpu_view(k))
                .collect(),
            mem_total_mb: self.probe.as_ref().map_or(0, |p| p.mem_total_mb),
            mem_free_mb: scheduler::mem_free_for_jobs(
                self.probe.as_ref().map_or(0, |p| p.mem_free_mb),
                self.mem_unsettled(),
            ),
            opt_in: self.opt_in.as_deref(),
            overloaded: self.overloaded(),
            fallback: self.cfg.is_fallback(),
        }
    }

    fn acquire_mux(&mut self) -> usize {
        if let Some(i) = self.mux.iter().position(|n| *n < JOBS_PER_MUX) {
            self.mux[i] += 1;
            i
        } else {
            self.mux.push(1);
            self.mux_locks.push(Arc::new(tokio::sync::Mutex::new(())));
            self.mux_warmed.push(None);
            self.mux.len() - 1
        }
    }

    fn clear_warmed(&mut self) {
        self.ctl_warmed = None;
        self.mux_warmed.fill(None);
    }

    fn release_mux(&mut self, i: usize) {
        if let Some(n) = self.mux.get_mut(i) {
            *n = n.saturating_sub(1);
        }
    }

    fn gpu_infos(&self) -> Vec<GpuInfo> {
        self.gpu_ids()
            .into_iter()
            .map(|k| {
                let g = self.probed_gpu(k);
                let v = self.gpu_view(k);
                let (shared_jobs, _, _, _) = self.gpu_share_load(k);
                let state = if self.gpus_held.contains(&k) {
                    "lb"
                } else if self.gpu_busy_elsewhere(k) {
                    "busy"
                } else if shared_jobs > 0 {
                    "shared"
                } else {
                    "free"
                };
                GpuInfo {
                    index: k.1,
                    vendor: k.0,
                    name: g.map(|g| g.name.clone()).unwrap_or_else(|| "GPU".into()),
                    mem_mb: g.map_or(0, |g| g.mem_mb),
                    mem_used_mb: g.map_or(0, |g| g.mem_used_mb),
                    util: g.map_or(0, |g| g.util),
                    state: state.into(),
                    shared_jobs,
                    share_used: v.share_used as f64 / scheduler::WHOLE_GPU as f64,
                    mem_room_mb: (v.mem_mb > 0).then_some(v.mem_room_mb),
                }
            })
            .collect()
    }

    fn info(&self) -> HostInfo {
        let view = self.view();
        HostInfo {
            name: self.cfg.name.clone(),
            ssh: self.cfg.ssh_label(),
            colab: self.cfg.colab.is_some(),
            opt_in: self.opt_in.clone().unwrap_or_default(),
            os: self.cfg.os.as_str().to_string(),
            status: self.status,
            enabled: self.enabled,
            suspect: self.suspect,
            cores: self.probe.as_ref().map(|p| p.cores),
            slots: self.slots(),
            reserve: self.cfg.reserve_cores,
            used: self.used,
            running_jobs: self.running,
            external: view.external,
            free: if view.schedulable { view.free() } else { 0 },
            busy: self.probe.as_ref().map(|p| (p.busy * 10.0).round() / 10.0),
            mem_free_mb: self.probe.as_ref().map(|p| p.mem_free_mb),
            disk_free_mb: self.probe.as_ref().and_then(|p| p.disk_free_mb),
            disk_total_mb: self.probe.as_ref().and_then(|p| p.disk_total_mb),
            disk_low: self.disk_low(),
            mem_total_mb: self
                .probe
                .as_ref()
                .map(|p| p.mem_total_mb)
                .filter(|m| *m > 0),
            mem_reserved_mb: self.mem_unsettled(),
            load1: self.probe.as_ref().and_then(|p| p.load1),
            cpu_pressure: self.probe.as_ref().and_then(|p| p.cpu_pressure),
            overloaded: view.overloaded,
            fallback: view.fallback,
            uname: self.probe.as_ref().map(|p| p.uname.clone()),
            tags: self.tags.clone(),
            tools: self.tools().to_vec(),
            gpus: self.gpu_infos(),
            gpus_free: if view.schedulable {
                view.gpus_free()
            } else {
                0
            },
            last_error: self.last_error.clone(),
            last_probe_secs_ago: self.probed_at.map(|t| t.elapsed().as_secs()),
            idle_workers: self.idle.len() as u32,
            session_mode: self.mode.map(|m| m.as_str().to_string()),
            waiting_jobs: Vec::new(),
            left_behind: Vec::new(),
        }
    }
}

/// Queue ordering key: higher priority first, then older first, then in
/// submission order (which breaks ties within a batch).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct QueueKey {
    priority: std::cmp::Reverse<Priority>,
    submitted_at: u64,
    seq: u64,
    id: String,
}

struct Inner {
    hosts: Vec<HostRt>,
    jobs: HashMap<String, Job>,
    order: Vec<String>,
    /// Monotonic submission sequence per job id (for O(log N) queue ordering).
    submit_seq: HashMap<String, u64>,
    next_seq: u64,
    /// Queued jobs in the order they are tried: O(log N) insert/remove.
    queue: BTreeSet<QueueKey>,
    stops: HashMap<String, watch::Sender<Option<Stop>>>,
    /// Per-job notification channels for active jobs so waiting clients only
    /// wake for their own job instead of every log write across the daemon.
    job_events: HashMap<String, watch::Sender<u64>>,
    dirty: bool,
    /// Log sizes of jobs this daemon has written to, so waiting readers
    /// don't have to stat files.
    log_len: HashMap<String, u64>,
    /// When queue timeouts were last checked (unix ms).
    expiry_checked: u64,
    /// `--secret` values of unfinished jobs, by job id. Only ever in memory:
    /// the jobs themselves hold `SECRET_MASK`.
    secrets: Secrets,
    /// `secrets` changed since `secret_store` was last written.
    secrets_dirty: bool,
    /// Jobs that were running when the last daemon stopped: `recover`
    /// picks each one up on its host again, or runs it again.
    interrupted: Vec<String>,
    /// What became of each job in `interrupted` (`GET /recovery`).
    recovery: HashMap<String, RecoverState>,
    /// (job, host) pairs where what is left of an attempt the daemon lost
    /// touch with still has to be killed. The job doesn't go back to that
    /// host until it is, so two copies never run there. Saved in
    /// left_behind.json, so a restart doesn't forget them.
    cleanups: BTreeSet<(String, usize)>,
    /// Running attempts, by job id (saved in `attempts.json`).
    attempts: HashMap<String, AttemptRt>,
    /// `attempts` changed since it was last saved.
    attempts_dirty: bool,
    /// Counts serializations of `attempts`, so an older one is never saved
    /// over a newer one.
    attempts_seq: u64,
    /// Most recent snapshot commit per `--here` scope (for incremental deltas).
    last_snapshots: HashMap<String, String>,
    /// Shutting down: start nothing new.
    stopping: bool,
    /// Shutting down for a real stop: running jobs are killed, not left
    /// for the next daemon.
    stop_jobs: bool,
    /// While shutting down for a restart: until when a job still in its
    /// setup (clone, snapshot) may finish it, so its command starts and is
    /// left running for the next daemon instead of running again from the
    /// start.
    setup_deadline: Option<Instant>,
    /// Shut down: jobs.json has its final state and is not written again.
    stopped: bool,
    /// Finished jobs already in history.jsonl.
    in_history: std::collections::HashSet<String>,
    /// Lines in history.jsonl of jobs no longer kept.
    history_dead: usize,
    /// history.jsonl is written whole at the next save.
    history_rewrite: bool,
    /// Finished jobs to forget at the next save, over `KEEP_FINISHED_BYTES`.
    evict: std::collections::HashSet<String>,
    /// When finished jobs were last checked for expiry (unix ms).
    history_checked: u64,
    /// Hosts drained with `lb drain`, saved in drained.json so they stay
    /// drained across restarts until `lb enable`.
    drained: BTreeSet<String>,
}

impl Inner {
    fn job(&self, id: &str) -> Result<&Job, ApiErr> {
        self.jobs
            .get(id)
            .ok_or_else(|| ApiErr::not_found("job", id))
    }

    fn queue_key(&self, id: &str) -> Option<QueueKey> {
        let j = self.jobs.get(id)?;
        let seq = self.submit_seq.get(id).copied().unwrap_or(u64::MAX);
        Some(QueueKey {
            priority: std::cmp::Reverse(j.spec.priority()),
            submitted_at: j.submitted_at,
            seq,
            id: id.to_string(),
        })
    }

    /// Put a job into the queue at its place in O(log N).
    fn enqueue(&mut self, id: String) {
        if let Some(key) = self.queue_key(&id) {
            self.queue.insert(key);
        }
    }

    /// Remove a job from the queue in O(log N).
    fn dequeue(&mut self, id: &str) {
        if let Some(key) = self.queue_key(id) {
            self.queue.remove(&key);
        }
    }

    /// Notify clients waiting on a specific job. Drops the channel once done.
    fn notify_job(&mut self, id: &str) {
        let done = self.jobs.get(id).is_some_and(|j| j.state.is_done());
        if done {
            if let Some(tx) = self.job_events.remove(id) {
                tx.send_modify(|v| *v = v.wrapping_add(1));
            }
        } else if let Some(tx) = self.job_events.get(id) {
            tx.send_modify(|v| *v = v.wrapping_add(1));
        }
    }

    /// Every job, oldest first.
    fn all_jobs(&self) -> Vec<Job> {
        self.order
            .iter()
            .filter_map(|id| self.jobs.get(id).cloned())
            .collect()
    }

    /// Finished jobs to forget at `now`: those that finished more than
    /// `keep_ms` ago, the oldest past `KEEP_FINISHED`, and those in `evict`.
    fn expired(&mut self, now: u64, keep_ms: u64) -> Vec<String> {
        let evict = std::mem::take(&mut self.evict);
        let finished: Vec<(&String, &Job)> = self
            .order
            .iter()
            .filter_map(|id| Some((id, self.jobs.get(id)?)))
            .filter(|(_, j)| j.state.is_done())
            .collect();
        let excess = finished.len().saturating_sub(KEEP_FINISHED);
        finished
            .into_iter()
            .enumerate()
            .filter(|(i, (id, j))| {
                let ended = j.finished_at.unwrap_or(j.submitted_at);
                *i < excess || now.saturating_sub(ended) > keep_ms || evict.contains(*id)
            })
            .map(|(_, (id, _))| id.clone())
            .collect()
    }
}

type DiskCache = Option<(Instant, Option<(u64, u64)>)>;

/// When `store.git` was last repacked, and whether snapshots were dropped
/// from it since (their objects stay until the next repack).
#[derive(Debug, Default, Clone, Copy)]
struct SnapshotGc {
    pending: bool,
    last: Option<Instant>,
}

struct SpawnAttempt {
    id: String,
    hi: usize,
    worker: Option<IdleWorker>,
    stop_rx: watch::Receiver<Option<Stop>>,
}

pub struct Daemon {
    pub cfg: Config,
    pub state_dir: PathBuf,
    /// Commands the probe looks for; each one found is a tag on that host.
    tools: Vec<String>,
    inner: Mutex<Inner>,
    wake: Notify,
    seq: AtomicU64,
    /// Bumped whenever any job's state or log changes; `/watch` and `shutdown` wait on it.
    events: watch::Sender<u64>,
    /// Cached `df` result for `state_dir` so `/health` doesn't fork on every call.
    disk_cache: Mutex<DiskCache>,
    /// Serializes writes into the shared snapshot bare git store.
    snapshot_lock: tokio::sync::Mutex<SnapshotGc>,
    /// Where `--secret` values outlive the daemon (systemd's fd store), or
    /// why they can't.
    secret_store: Keeping,
    /// The `secrets_lost` error of a job whose values weren't kept.
    secrets_lost: String,
    /// When this daemon started (unix ms).
    pub started_ms: u64,
    /// Held while writing `attempts.json`; holds the `attempts_seq` of the
    /// copy on disk. Taken after `inner`, never before it.
    attempts_io: Mutex<u64>,
    /// Held through a save of jobs.json and history.jsonl, so a rewrite of
    /// history.jsonl never drops lines appended meanwhile. Taken before
    /// `inner`.
    history_io: Mutex<()>,
}

#[derive(Default)]
struct Outcome {
    exit: Option<i32>,
    stop: Option<Stop>,
    transport_code: Option<i32>,
    stderr: String,
    /// The worker confirmed it took the job.
    started: bool,
    /// Size of the `--out` archive the attempt sent back.
    out_bytes: Option<u64>,
    /// The command started (the worker said `LB-RUN`): from then on the job
    /// can be picked up again after a restart.
    ran: bool,
    /// An attach found nothing of the job on the host.
    gone: bool,
}

impl Outcome {
    /// An attempt that never reached the host.
    fn failed(stderr: String) -> Outcome {
        Outcome {
            stderr,
            ..Default::default()
        }
    }
}

/// One read of a job's log.
pub struct LogRead {
    pub data: Vec<u8>,
    pub next: u64,
    /// The job is finished and this read reached the end of its log.
    pub done: bool,
    pub state: JobState,
    pub host: Option<String>,
}

enum Detect {
    Stream(Launch, Box<Session>),
    Oneshot,
    /// The host can't be reached at all, so nothing was learned.
    Unreachable(Outcome),
}

impl Daemon {
    pub fn new(cfg: Config) -> Result<Arc<Daemon>> {
        Daemon::with_secret_store(cfg, Err(NoStore::outside_systemd()))
    }

    /// A daemon that keeps `--secret` values in `store` (and takes back the
    /// ones it holds), so they outlive it.
    pub fn with_secret_store(cfg: Config, store: Keeping) -> Result<Arc<Daemon>> {
        cfg.validate()?;
        let state_dir = cfg.state_dir();
        for d in ["logs", "mux", "snapshots", "out"] {
            std::fs::create_dir_all(state_dir.join(d))
                .with_context(|| format!("cannot create {}", state_dir.join(d).display()))?;
        }
        make_state_private(&state_dir);
        // Tails of jobs a previous daemon was running: those jobs are over.
        if let Ok(rd) = std::fs::read_dir(state_dir.join("logs")) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "tail") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        // Read before anything is dispatched, so a drained host gets nothing.
        let drained = load_drained(&state_dir, &cfg);
        let cleanups = load_cleanups(&state_dir, &cfg);
        let hosts = cfg
            .hosts
            .iter()
            .cloned()
            .map(|h| {
                let mut h = HostRt::new(h, cfg.min_free_disk_mb);
                if drained.contains(&h.cfg.name) {
                    info!("{0} stays drained (`lb enable {0}` to undo)", h.cfg.name);
                    h.enabled = false;
                }
                h
            })
            .collect();
        let mut inner = Inner {
            hosts,
            jobs: HashMap::new(),
            order: Vec::new(),
            submit_seq: HashMap::new(),
            next_seq: 0,
            queue: BTreeSet::new(),
            stops: HashMap::new(),
            job_events: HashMap::new(),
            dirty: false,
            log_len: HashMap::new(),
            expiry_checked: 0,
            secrets: HashMap::new(),
            secrets_dirty: false,
            interrupted: Vec::new(),
            recovery: HashMap::new(),
            cleanups,
            attempts: HashMap::new(),
            attempts_dirty: false,
            attempts_seq: 0,
            last_snapshots: HashMap::new(),
            stopping: false,
            stop_jobs: false,
            setup_deadline: None,
            stopped: false,
            drained,
            in_history: Default::default(),
            history_dead: 0,
            history_rewrite: false,
            evict: Default::default(),
            history_checked: 0,
        };
        let kept = store.as_ref().map(SecretStore::load).unwrap_or_default();
        let secrets_lost = format!(
            "the daemon restarted before this job finished and its --secret values were not kept: {}; submit it again",
            secretstore::lost_reason(&store)
        );
        load_jobs(&state_dir, &mut inner, kept, &secrets_lost);
        load_attempts(&state_dir, &mut inner);
        Ok(Arc::new(Daemon {
            tools: cfg.probe_tools(),
            cfg,
            state_dir,
            inner: Mutex::new(inner),
            wake: Notify::new(),
            seq: AtomicU64::new(0),
            events: watch::channel(0).0,
            disk_cache: Mutex::new(None),
            snapshot_lock: tokio::sync::Mutex::new(SnapshotGc::default()),
            secret_store: store,
            started_ms: now_ms(),
            attempts_io: Mutex::new(0),
            history_io: Mutex::new(()),
            secrets_lost,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `--secret` values outlive this daemon: see
    /// `secretstore::describe`.
    pub fn secret_store_status(&self) -> (&'static str, String) {
        secretstore::describe(&self.secret_store)
    }

    fn mux_dir(&self) -> PathBuf {
        self.state_dir.join("mux")
    }

    pub fn log_path(&self, id: &str) -> PathBuf {
        self.state_dir.join("logs").join(format!("{id}.log"))
    }

    fn open_log(&self, id: &str) -> std::io::Result<std::fs::File> {
        private_file()
            .create(true)
            .append(true)
            .open(self.log_path(id))
    }

    /// Start the probe loop, dispatcher and persister, and recover the jobs
    /// the last daemon left running.
    pub fn start(self: &Arc<Self>) {
        let interrupted = {
            let mut inner = self.lock();
            let ids = inner.interrupted.clone();
            for id in &ids {
                inner.recovery.insert(id.clone(), RecoverState::Pending);
            }
            ids
        };
        for id in interrupted {
            let d = self.clone();
            tokio::spawn(async move { d.recover(id).await });
        }
        let cleanups = self.lock().cleanups.clone();
        for key in cleanups {
            self.spawn_cleanup(key);
        }
        let d = self.clone();
        tokio::spawn(async move { d.probe_loop().await });
        let d = self.clone();
        tokio::spawn(async move { d.dispatch_loop().await });
        let d = self.clone();
        tokio::spawn(async move {
            let mut swept = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                d.persist();
                if swept.elapsed() > Duration::from_secs(600) {
                    swept = Instant::now();
                    let ds = d.clone();
                    tokio::spawn(async move {
                        let max = ds.cfg.snapshot_max_kb() * 1024;
                        ds.sweep_snapshots(SNAPSHOT_TTL, max).await
                    });
                    d.sweep_out(OUT_TTL);
                    // Two stats per finished job: off the runtime's threads.
                    let d = d.clone();
                    tokio::task::spawn_blocking(move || d.sweep_history_bytes(KEEP_FINISHED_BYTES));
                }
            }
        });
    }

    // ---------- API ----------

    pub fn submit(&self, spec: JobSpec) -> Result<Job, ApiErr> {
        Ok(self.submit_many(vec![spec])?.remove(0))
    }

    /// Queue several jobs, or none of them if one is invalid.
    pub fn submit_many(&self, specs: Vec<JobSpec>) -> Result<Vec<Job>, ApiErr> {
        if specs.is_empty() {
            return Err(ApiErr::bad("no jobs given"));
        }
        let mut inner = self.lock();
        {
            // Hosts not probed yet might still fit, so assume they could:
            // any number of GPUs of any vendor, and every tool the probe
            // looks for.
            let unprobed_tags: Vec<Vec<String>> = inner
                .hosts
                .iter()
                .map(|h| {
                    let mut t = h.tags.clone();
                    if h.probe.is_none() {
                        t.extend(self.tools.iter().cloned());
                        t.push(GPU_TAG.to_string());
                        t.extend(GpuVendor::TAGGED.map(|v| v.as_str().to_string()));
                    }
                    t
                })
                .collect();
            let views: Vec<HostView> = inner
                .hosts
                .iter()
                .zip(&unprobed_tags)
                .map(|(h, tags)| {
                    let mut v = h.view();
                    if h.slots().is_none() {
                        v.slots = u32::MAX / 2;
                    }
                    if h.probe.is_none() {
                        v.tags = tags;
                    }
                    v
                })
                .collect();
            for spec in &specs {
                validate_spec(spec)?;
                if let Some(id) = &spec.snapshot
                    && !self.snapshot_exists(id)?
                {
                    return Err(ApiErr::bad(format!(
                        "snapshot {id} is not on the daemon; upload it first (PUT /snapshots/{id})"
                    )));
                }
                let demand = Demand::of(spec, &[]);
                if !scheduler::placeable(&views, &demand) {
                    return Err(ApiErr::new(
                        422,
                        "no_eligible_host",
                        format!(
                            "{}, so the job could never start; see `lb hosts` for hosts, tags and memory{}",
                            scheduler::unplaceable_reason(&views, &demand),
                            if views.iter().any(|v| v.opt_in.is_some()) {
                                " (dedicated hosts such as Colab only take jobs that --requires them)"
                            } else {
                                ""
                            }
                        ),
                    ));
                }
            }
        }
        let now = now_ms();
        let mut jobs = Vec::with_capacity(specs.len());
        for mut spec in specs {
            let id = self.new_id(&inner);
            if !spec.secrets.is_empty() {
                let masked = spec.secrets.masked();
                let values = std::mem::replace(&mut spec.secrets, masked);
                inner.secrets.insert(id.clone(), values.0);
                inner.secrets_dirty = true;
            }
            let job = Job {
                id: id.clone(),
                spec,
                state: JobState::Queued,
                host: None,
                attempts: 0,
                restart_reruns: 0,
                hosts_tried: Vec::new(),
                gpu_ids: Vec::new(),
                gpu_vendor: None,
                exit_code: None,
                out_bytes: None,
                error: None,
                error_kind: None,
                submitted_at: now,
                started_at: None,
                finished_at: None,
                reconnecting_since: None,
                reconnecting_until: None,
            };
            let seq = inner.next_seq;
            inner.next_seq += 1;
            inner.submit_seq.insert(id.clone(), seq);
            inner.jobs.insert(id.clone(), job.clone());
            inner.order.push(id.clone());
            inner.enqueue(id);
            jobs.push(job);
        }
        inner.dirty = true;
        drop(inner);
        self.wake.notify_one();
        Ok(jobs)
    }

    /// Where an uploaded snapshot's full pack is cached.
    pub fn snapshot_path(&self, id: &str) -> Result<PathBuf, ApiErr> {
        if !crate::snapshot::is_commit_id(id) {
            return Err(ApiErr::bad(format!("{id:?} is not a snapshot id")));
        }
        Ok(self.state_dir.join("snapshots").join(format!("{id}.pack")))
    }

    fn snapshot_store_dir(&self) -> PathBuf {
        self.state_dir.join("snapshots").join("store.git")
    }

    fn snapshot_ref_path(&self, id: &str) -> PathBuf {
        self.snapshot_store_dir().join("refs").join("lb").join(id)
    }

    fn snapshot_exists(&self, id: &str) -> Result<bool, ApiErr> {
        let pack = self.snapshot_path(id)?;
        Ok(self.snapshot_ref_path(id).exists() || pack.exists())
    }

    fn ensure_snapshot_store(&self) -> std::io::Result<PathBuf> {
        let store = self.snapshot_store_dir();
        if !store.join("HEAD").exists() {
            std::fs::create_dir_all(store.join("objects/pack"))?;
            std::fs::create_dir_all(store.join("refs/lb"))?;
            std::fs::write(store.join("HEAD"), "ref: refs/heads/lb\n")?;
            std::fs::write(
                store.join("config"),
                "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
            )?;
        }
        Ok(store)
    }

    /// Is the snapshot here? Marks it as recently used if so.
    pub fn has_snapshot(&self, id: &str, scope: Option<&str>) -> Result<bool, ApiErr> {
        let pack = self.snapshot_path(id)?;
        let ref_path = self.snapshot_ref_path(id);
        let touch = |p: &Path| {
            if let Ok(f) = std::fs::File::options().append(true).open(p) {
                let _ = f.set_modified(std::time::SystemTime::now());
                true
            } else {
                false
            }
        };
        let found = touch(&ref_path) || touch(&pack);
        if found
            && let Some(sc) = scope.filter(|s| is_safe_name(s))
            && ref_path.exists()
        {
            self.lock()
                .last_snapshots
                .insert(sc.to_string(), id.to_string());
        }
        Ok(found)
    }

    /// Most recent snapshot stored for `scope`, if it is still in `store.git`.
    pub fn last_snapshot_for(&self, scope: &str) -> Option<String> {
        let id = self.lock().last_snapshots.get(scope).cloned()?;
        self.snapshot_ref_path(&id).exists().then_some(id)
    }

    /// Index an uploaded snapshot pack (full or delta against `base`) into the
    /// daemon's shared bare git store, so future uploads and worker transfers
    /// can send only changed objects.
    pub async fn store_snapshot(
        &self,
        id: &str,
        tmp_pack: &Path,
        base: Option<&str>,
        scope: Option<&str>,
    ) -> Result<(), ApiErr> {
        let full_pack = self.snapshot_path(id)?;
        if let Some(b) = base
            && !crate::snapshot::is_commit_id(b)
        {
            return Err(ApiErr::bad(format!("{b:?} is not a base snapshot id")));
        }
        let _guard = self.snapshot_lock.lock().await;
        if let Some(b) = base
            && !self.snapshot_ref_path(b).exists()
        {
            return Err(ApiErr::new(
                409,
                "missing_base",
                format!("base snapshot {b} is not in the daemon store"),
            ));
        }
        let store = self.ensure_snapshot_store().map_err(|e| ApiErr {
            status: 500,
            code: "io",
            msg: format!("cannot create snapshot store: {e}"),
        })?;
        let tmp = tmp_pack.to_path_buf();
        let store_bg = store.clone();
        let id_bg = id.to_string();
        let indexed = tokio::task::spawn_blocking(move || -> Result<(), String> {
            use std::process::{Command, Stdio};
            let f = std::fs::File::open(&tmp).map_err(|e| format!("cannot read pack: {e}"))?;
            let out = Command::new("git")
                .arg("-C")
                .arg(&store_bg)
                .args(["index-pack", "--stdin"])
                .stdin(Stdio::from(f))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("cannot run git index-pack: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "bad snapshot pack: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let check = Command::new("git")
                .arg("-C")
                .arg(&store_bg)
                .args(["cat-file", "-e", &format!("{id_bg}^{{commit}}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("cannot verify snapshot commit: {e}"))?;
            if !check.success() {
                return Err(format!("snapshot pack does not contain commit {id_bg}"));
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiErr {
            status: 500,
            code: "io",
            msg: format!("indexing snapshot failed: {e}"),
        })?;
        if let Err(msg) = indexed {
            return Err(ApiErr::bad(msg));
        }
        let ref_path = self.snapshot_ref_path(id);
        std::fs::write(&ref_path, format!("{id}\n")).map_err(|e| ApiErr {
            status: 500,
            code: "io",
            msg: format!("cannot store snapshot ref: {e}"),
        })?;
        if base.is_none() {
            // Keep standalone packs for zero-fork streaming to fresh hosts.
            let _ = std::fs::rename(tmp_pack, &full_pack);
        } else {
            let _ = std::fs::remove_file(tmp_pack);
        }
        if let Some(sc) = scope.filter(|s| is_safe_name(s)) {
            self.lock()
                .last_snapshots
                .insert(sc.to_string(), id.to_string());
        }
        Ok(())
    }

    /// Where a job's `--out` files are kept until the CLI fetches them.
    fn out_path(&self, id: &str) -> PathBuf {
        self.state_dir.join("out").join(format!("{id}.tar"))
    }

    /// The job's `--out` archive, if it has one that wasn't fetched yet.
    pub fn out_file(&self, id: &str) -> Result<PathBuf, ApiErr> {
        self.lock().job(id)?;
        let p = self.out_path(id);
        if p.exists() {
            Ok(p)
        } else {
            Err(ApiErr::new(
                404,
                "not_found",
                format!(
                    "job {id} has no --out files here (none matched, already fetched, or older than a day)"
                ),
            ))
        }
    }

    /// Forget a job's `--out` archive (the CLI has it now).
    pub fn delete_out(&self, id: &str) -> Result<(), ApiErr> {
        let p = self.out_file(id)?;
        let _ = std::fs::remove_file(p);
        Ok(())
    }

    /// Delete `--out` archives older than `ttl`.
    pub fn sweep_out(&self, ttl: Duration) {
        let Ok(entries) = std::fs::read_dir(self.state_dir.join("out")) else {
            return;
        };
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > ttl);
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Delete snapshots no queued or running job needs: those unused for
    /// `ttl`, then, while the snapshots take more than `max_bytes`, the least
    /// recently used ones (down to 80% of it, so the next sweeps have room).
    /// Snapshots dropped from `store.git` are freed by a repack, which runs
    /// at once after going over the cap and otherwise at most every
    /// `SNAPSHOT_GC_EVERY`. Uploads wait for the sweep.
    pub async fn sweep_snapshots(self: &Arc<Self>, ttl: Duration, max_bytes: u64) {
        let mut gc = self.snapshot_lock.lock().await;
        let d = self.clone();
        let was = *gc;
        let swept =
            tokio::task::spawn_blocking(move || d.sweep_snapshots_now(ttl, max_bytes, was)).await;
        if let Ok(now) = swept {
            *gc = now;
        }
    }

    fn sweep_snapshots_now(&self, ttl: Duration, max_bytes: u64, mut gc: SnapshotGc) -> SnapshotGc {
        let dir = self.state_dir.join("snapshots");
        let store = self.snapshot_store_dir();
        let refs = store.join("refs/lb");
        let wanted: std::collections::HashSet<String> = self
            .lock()
            .jobs
            .values()
            .filter(|j| !j.state.is_done())
            .filter_map(|j| j.spec.snapshot.clone())
            .collect();
        let idle = |m: &std::fs::Metadata| {
            m.modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .unwrap_or_default()
        };
        // A plain `git gc` (older daemons) moved the refs into packed-refs,
        // where nothing looks for them, so their objects stayed for good.
        if std::fs::remove_file(store.join("packed-refs")).is_ok() {
            gc.pending = true;
        }
        // Per snapshot nothing needs: how long since it was last used, the
        // size of its full pack (if kept), and whether store.git has it.
        #[derive(Default)]
        struct Unused {
            idle: Option<Duration>,
            pack: Option<u64>,
            in_store: bool,
        }
        let mut unused: HashMap<String, Unused> = HashMap::new();
        let mut packs: u64 = 0;
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.split('.').next().unwrap_or("");
            if !wanted.contains(id) && idle(&m) > ttl {
                let _ = std::fs::remove_file(e.path());
                continue;
            }
            packs += m.len();
            if !wanted.contains(id) && name == format!("{id}.pack") {
                let u = unused.entry(id.to_string()).or_default();
                u.idle = Some(u.idle.map_or(idle(&m), |i| i.min(idle(&m))));
                u.pack = Some(m.len());
            }
        }
        let mut in_store = 0u64;
        for e in std::fs::read_dir(&refs).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            let id = e.file_name().to_string_lossy().into_owned();
            if !wanted.contains(&id) && idle(&m) > ttl {
                if std::fs::remove_file(e.path()).is_ok() {
                    gc.pending = true;
                }
                continue;
            }
            in_store += 1;
            if !wanted.contains(&id) {
                let u = unused.entry(id).or_default();
                u.idle = Some(u.idle.map_or(idle(&m), |i| i.min(idle(&m))));
                u.in_store = true;
            }
        }
        let mut total = packs + dir_bytes(&store);
        if total > max_bytes && gc.pending {
            // What expired may be enough once it is really gone.
            gc = gc_snapshot_store(&store);
            total = packs + dir_bytes(&store);
        }
        let over = total > max_bytes;
        if over {
            // store.git shares objects between snapshots: count each one as
            // an equal part of it, until a repack shows what was freed.
            let share = dir_bytes(&store) / in_store.max(1);
            let goal = max_bytes / 5 * 4;
            let mut order: Vec<_> = unused
                .into_iter()
                .filter(|(_, u)| u.idle.is_some_and(|i| i >= SNAPSHOT_GRACE))
                .collect();
            order.sort_by_key(|(_, u)| std::cmp::Reverse(u.idle));
            for (id, u) in order {
                if total <= goal {
                    break;
                }
                if let Some(n) = u.pack
                    && std::fs::remove_file(dir.join(format!("{id}.pack"))).is_ok()
                {
                    total = total.saturating_sub(n);
                }
                if u.in_store && std::fs::remove_file(refs.join(&id)).is_ok() {
                    total = total.saturating_sub(share);
                    gc.pending = true;
                }
            }
            if total > max_bytes {
                warn!(
                    "--here snapshots take about {} MB, over snapshot_max_gb, and the rest are in use or were used in the last {} minutes",
                    total >> 20,
                    SNAPSHOT_GRACE.as_secs() / 60
                );
            }
        }
        if gc.pending && (over || gc.last.is_none_or(|t| t.elapsed() >= SNAPSHOT_GC_EVERY)) {
            gc = gc_snapshot_store(&store);
        }
        gc
    }

    fn new_id(&self, inner: &Inner) -> String {
        loop {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(now_ms());
            h.write_u64(self.seq.fetch_add(1, Ordering::Relaxed));
            let id = format!("{:08x}", h.finish() as u32);
            if !inner.jobs.contains_key(&id) && !self.log_path(&id).exists() {
                return id;
            }
        }
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.lock().all_jobs()
    }

    /// The last `n` jobs submitted, oldest first.
    pub fn last_jobs(&self, n: usize) -> Vec<Job> {
        let inner = self.lock();
        let from = inner.order.len().saturating_sub(n);
        inner.order[from..]
            .iter()
            .filter_map(|id| inner.jobs.get(id).cloned())
            .collect()
    }

    pub fn job(&self, id: &str) -> Result<Job, ApiErr> {
        self.lock().job(id).cloned()
    }

    pub fn cancel(&self, id: &str) -> Result<Job, ApiErr> {
        let mut inner = self.lock();
        let job = inner.job(id)?.clone();
        match job.state {
            JobState::Queued => {
                inner.dequeue(id);
                self.note_locked(&mut inner, id, "[lb] cancelled while queued\n");
                let j = inner.jobs.get_mut(id).expect("present");
                j.state = JobState::Cancelled;
                j.finished_at = Some(now_ms());
                let j = j.clone();
                inner.dirty = true;
                inner.notify_job(id);
                drop(inner);
                self.bump();
                Ok(j)
            }
            JobState::Running => {
                if let Some(tx) = inner.stops.get(id) {
                    let _ = tx.send(Some(Stop::Cancel));
                }
                Ok(job)
            }
            _ => Ok(job),
        }
    }

    pub fn hosts(&self) -> Vec<HostInfo> {
        let inner = self.lock();
        let mut infos: Vec<HostInfo> = inner.hosts.iter().map(|h| h.info()).collect();
        // Only running attempts can be reconnecting.
        for id in inner.attempts.keys() {
            let Some(job) = inner.jobs.get(id) else {
                continue;
            };
            if job.reconnecting_since.is_some()
                && let Some(host) = &job.host
                && let Some(info) = infos.iter_mut().find(|i| &i.name == host)
            {
                info.waiting_jobs.push(WaitingJob {
                    id: id.clone(),
                    until: job.reconnecting_until,
                });
            }
        }
        for (id, hi) in &inner.cleanups {
            infos[*hi].left_behind.push(id.clone());
        }
        for info in &mut infos {
            info.waiting_jobs
                .sort_by(|a, b| (a.until, &a.id).cmp(&(b.until, &b.id)));
        }
        infos
    }

    pub fn set_enabled(self: &Arc<Self>, name: &str, enabled: bool) -> Result<HostInfo, ApiErr> {
        let mut inner = self.lock();
        let hi = inner
            .hosts
            .iter()
            .position(|h| h.cfg.name == name)
            .ok_or_else(|| ApiErr::not_found("host", name))?;
        let h = &mut inner.hosts[hi];
        h.enabled = enabled;
        if !enabled {
            h.idle.clear();
        }
        let info = h.info();
        if enabled {
            inner.drained.remove(name);
        } else {
            inner.drained.insert(name.to_string());
        }
        // Written under the lock so two quick drain/enable calls land in order.
        if let Err(e) = save_drained(&self.state_dir, &inner.drained) {
            warn!("cannot save drained.json, {name} is not remembered across a restart: {e}");
        }
        drop(inner);
        if enabled {
            self.refill(hi);
        }
        self.wake.notify_one();
        Ok(info)
    }

    /// Free and total MB on `state_dir`'s filesystem, cached for 5 seconds so
    /// `/health` doesn't fork `df` on every call.
    pub async fn state_disk(&self) -> Option<(u64, u64)> {
        {
            let cache = self.disk_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, val)) = *cache
                && at.elapsed() < Duration::from_secs(5)
            {
                return val;
            }
        }
        let val = probe::local_disk(&self.state_dir).await;
        *self.disk_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), val));
        val
    }

    /// Does `id` have new log bytes past `offset`, has it finished, or has its
    /// state moved away from `state`? Single lock, no file read.
    pub fn log_ready(&self, id: &str, offset: u64, state: Option<&str>) -> Result<bool, ApiErr> {
        let mut inner = self.lock();
        let j = inner.job(id)?;
        let j_state = j.state;
        if j_state.is_done() || state.is_some_and(|s| s != j_state.as_str()) {
            return Ok(true);
        }
        let len = match inner.log_len.get(id).copied() {
            Some(l) => l,
            None => {
                let l = std::fs::metadata(self.log_path(id))
                    .map(|m| m.len())
                    .unwrap_or(0);
                inner.log_len.insert(id.to_string(), l);
                l
            }
        };
        Ok(len > offset)
    }

    /// Up to `MAX_LOG_CHUNK` log bytes from `offset`.
    pub fn read_log(&self, id: &str, offset: u64) -> Result<LogRead, ApiErr> {
        let (state, host, known) = {
            let inner = self.lock();
            let j = inner.job(id)?;
            (j.state, j.host.clone(), inner.log_len.get(id).copied())
        };
        self.read_log_file(id, offset, state, host, known)
    }

    /// Read a job's log chunk and its current `Job` snapshot under one lock.
    pub fn read_log_and_job(&self, id: &str, offset: u64) -> Result<(LogRead, Job), ApiErr> {
        let (job, known) = {
            let inner = self.lock();
            let j = inner.job(id)?.clone();
            let known = inner.log_len.get(id).copied();
            (j, known)
        };
        let read = self.read_log_file(id, offset, job.state, job.host.clone(), known)?;
        Ok((read, job))
    }

    fn read_log_file(
        &self,
        id: &str,
        offset: u64,
        state: JobState,
        host: Option<String>,
        known: Option<u64>,
    ) -> Result<LogRead, ApiErr> {
        let path = self.log_path(id);
        let len = known.unwrap_or_else(|| std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
        let mut data = Vec::new();
        if offset < len
            && let Ok(mut f) = std::fs::File::open(&path)
        {
            let _ = f.seek(SeekFrom::Start(offset));
            let _ = f.take(MAX_LOG_CHUNK as u64).read_to_end(&mut data);
        }
        let next = offset + data.len() as u64;
        Ok(LogRead {
            data,
            next,
            done: state.is_done() && next >= len,
            state,
            host,
        })
    }

    /// Which of these (job, offset) pairs have something new: more log, or
    /// a finished job. Cheap, so many waiting readers can ask after every change.
    pub fn changed(&self, items: &[(&str, u64)]) -> Result<Vec<usize>, ApiErr> {
        let mut inner = self.lock();
        let mut out = Vec::new();
        for (i, (id, offset)) in items.iter().enumerate() {
            let done = inner.job(id)?.state.is_done();
            let len = match inner.log_len.get(*id).copied() {
                Some(l) => l,
                None => {
                    let l = std::fs::metadata(self.log_path(id))
                        .map(|m| m.len())
                        .unwrap_or(0);
                    inner.log_len.insert((*id).to_string(), l);
                    l
                }
            };
            if len > *offset || done {
                out.push(i);
            }
        }
        Ok(out)
    }

    /// A receiver that changes whenever any job's state or log does.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.events.subscribe()
    }

    /// A receiver that only changes for this one job.
    pub fn subscribe_job(&self, id: &str) -> Result<watch::Receiver<u64>, ApiErr> {
        let mut inner = self.lock();
        if inner.job(id)?.state.is_done() {
            return Ok(watch::channel(0).1);
        }
        Ok(inner
            .job_events
            .entry(id.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe())
    }

    fn bump(&self) {
        self.events.send_modify(|v| *v = v.wrapping_add(1));
    }

    // ---------- probing ----------

    async fn probe_loop(self: Arc<Self>) {
        let interval = Duration::from_secs(self.cfg.probe_interval_secs);
        loop {
            let n = self.lock().hosts.len();
            for i in 0..n {
                let d = self.clone();
                tokio::spawn(async move { d.probe_host(i).await });
            }
            tokio::time::sleep(interval).await;
        }
    }

    async fn probe_host(self: Arc<Self>, idx: usize) {
        let began = Instant::now();
        let (cfg, used_before, gpus_before) = {
            let mut inner = self.lock();
            let h = &mut inner.hosts[idx];
            if h.probing {
                return;
            }
            h.probing = true;
            (h.cfg.clone(), h.used, h.gpus_in_use())
        };
        let timeout = Duration::from_secs(self.cfg.probe_timeout_secs);
        let res = self
            .ctl_script(
                idx,
                &probe::probe_script(cfg.os, &cfg.base_dir(), &self.tools),
                timeout,
            )
            .await
            .and_then(|out| {
                probe::parse_probe(&out.stdout).map_err(|e| {
                    let err = out.stderr.trim();
                    if err.is_empty() {
                        e
                    } else {
                        anyhow::anyhow!("{}", last_line(err))
                    }
                })
            });
        let mut inner = self.lock();
        let offline_after = self.cfg.offline_after.max(1);
        let h = &mut inner.hosts[idx];
        h.probing = false;
        match res {
            Ok(p) => {
                if h.status != HostStatus::Online {
                    info!(host = %cfg.name, cores = p.cores, "host online");
                    // It may have come back different: check its shell again.
                    h.mode = None;
                }
                h.status = HostStatus::Online;
                h.failures = 0;
                h.suspect = false;
                h.last_error = None;
                h.used_at_probe = used_before.max(h.used);
                let mut held = gpus_before;
                held.extend(h.gpus_in_use());
                held.sort_unstable();
                held.dedup();
                h.gpus_held_at_probe = held;
                h.probe = Some(p);
                h.probe_began = Some(began);
                h.refresh_tags();
                h.probed_at = Some(Instant::now());
            }
            Err(e) => {
                h.failures += 1;
                // Idle workers there may be dead too; new ones start when it answers.
                h.idle.clear();
                h.clear_warmed();
                h.last_error = Some(format!("probe failed: {e:#}"));
                if h.status == HostStatus::Unknown
                    || (h.status == HostStatus::Online && h.failures >= offline_after)
                {
                    warn!(host = %cfg.name, error = %e, "host offline");
                    h.status = HostStatus::Offline;
                }
            }
        }
        drop(inner);
        self.refill(idx);
        self.wake.notify_one();
    }

    // ---------- dispatching ----------

    async fn dispatch_loop(self: Arc<Self>) {
        loop {
            self.dispatch_once();
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    fn dispatch_once(self: &Arc<Self>) {
        let mut to_spawn: Vec<SpawnAttempt> = Vec::new();
        let mut changed = false;
        {
            let mut guard = self.lock();
            let inner = &mut *guard;
            if inner.queue.is_empty() || inner.stopping {
                return;
            }
            let now = now_ms();
            // Queue timeouts only need a look about once a second.
            let check_expiry = now.saturating_sub(inner.expiry_checked) >= 1000;
            if check_expiry {
                inner.expiry_checked = now;
            }
            let gpu_ids_per_host: Vec<Vec<GpuKey>> =
                inner.hosts.iter().map(|h| h.gpu_ids()).collect();
            let mut base_views: Vec<HostView> = inner.hosts.iter().map(|h| h.view()).collect();
            let mut room = base_views.iter().any(|v| v.schedulable && v.free() > 0);
            if !room && !check_expiry {
                return;
            }
            // The queue is in priority order (see `QueueKey`) and a job that
            // doesn't fit yet doesn't stop the jobs behind it. Without a guard
            // that lets a wide job (say --cpus 8) wait forever: each slot that
            // frees goes to a small job further back. So a job that has to wait
            // claims its cpus, GPUs and memory on every host it could ever run
            // on, and jobs of *lower* priority only start in the room left after
            // those claims. Jobs of the same priority still fill gaps around it,
            // as before, and nothing running is ever stopped.
            // claims[host][priority] = what waiting jobs hold back there.
            let mut claims = vec![[Claim::default(); Priority::ALL.len()]; inner.hosts.len()];
            let mut prio_claimed = [false; Priority::ALL.len()];
            // Some job of this priority waits for whole GPUs.
            let mut prio_gpu_claimed = [false; Priority::ALL.len()];
            let mut scratch_views: Vec<HostView> = Vec::new();
            let mut picks: Vec<(usize, String, Vec<GpuKey>)> = Vec::new();
            let mut changed_ids: Vec<String> = Vec::new();
            let mut queue = std::mem::take(&mut inner.queue);
            let mut waiting = BTreeSet::new();
            while let Some(key) = queue.pop_first() {
                if !room && !check_expiry {
                    // Every host is full: the rest of the queue waits too.
                    waiting.insert(key);
                    if waiting.len() < queue.len() {
                        queue.extend(waiting);
                        waiting = queue;
                    } else {
                        waiting.extend(queue);
                    }
                    break;
                }
                let Some(job) = inner.jobs.get_mut(&key.id) else {
                    continue;
                };
                let prio = job.spec.priority() as usize;
                let demand = Demand::of(&job.spec, &job.hosts_tried);
                // The GPUs it would get, chosen on the same views it was
                // placed with, so it never lands on a GPU held back.
                let mut chosen_gpus = Vec::new();
                let picked = if room {
                    let has_higher = prio_claimed[prio + 1..].iter().any(|&b| b);
                    // A shared job also stays off GPUs that jobs of its own
                    // priority wait for whole.
                    let drain = demand.gpu_share.is_some() && prio_gpu_claimed[prio];
                    // Hosts where an earlier attempt of it may still run.
                    let blocked: Vec<usize> = inner
                        .cleanups
                        .range((key.id.clone(), 0)..=(key.id.clone(), usize::MAX))
                        .map(|(_, hi)| *hi)
                        .collect();
                    let views = if has_higher || drain || !blocked.is_empty() {
                        scratch_views.clear();
                        scratch_views.extend(base_views.iter().cloned());
                        for &b in &blocked {
                            scratch_views[b].schedulable = false;
                        }
                        for (v, c) in scratch_views.iter_mut().zip(&claims) {
                            for c in &c[prio + 1..] {
                                v.hold_back(c.cpus, c.gpus + c.shared_gpus, c.mem_mb);
                            }
                            if drain {
                                v.hold_back_gpus(c[prio].gpus);
                            }
                        }
                        &scratch_views
                    } else {
                        &base_views
                    };
                    scheduler::pick(views, &demand).and_then(|hi| {
                        chosen_gpus = scheduler::choose_gpus(&views[hi].gpus, &demand)?;
                        Some(hi)
                    })
                } else {
                    None
                };
                let Some(hi) = picked else {
                    if check_expiry
                        && let Some(t) = job.spec.queue_timeout_secs
                        && now.saturating_sub(job.submitted_at) > t * 1000
                    {
                        job.state = JobState::Error;
                        job.error_kind = Some("no_eligible_host".into());
                        job.error =
                            Some("no eligible host had room before the queue timeout".into());
                        job.finished_at = Some(now);
                        journal_error(job);
                        changed_ids.push(key.id);
                    } else {
                        let mut any_claim = false;
                        for (v, c) in base_views.iter().zip(claims.iter_mut()) {
                            if v.could_fit(&demand) {
                                let c = &mut c[prio];
                                c.cpus = c.cpus.saturating_add(demand.cpus);
                                c.gpus = c.gpus.saturating_add(demand.gpus);
                                if demand.gpu_share.is_some() {
                                    c.shared_gpus += 1;
                                }
                                c.mem_mb = c.mem_mb.saturating_add(demand.mem_mb);
                                any_claim = true;
                            }
                        }
                        if any_claim {
                            prio_claimed[prio] = true;
                            prio_gpu_claimed[prio] |= demand.gpus > 0;
                        }
                        waiting.insert(key);
                    }
                    continue;
                };
                let cpus = job.spec.cpus();
                let mem_mb = job.spec.mem_mb();
                let v = &mut base_views[hi];
                v.used += cpus;
                v.mem_free_mb = v.mem_free_mb.saturating_sub(mem_mb);
                scheduler::apply_gpus(&mut v.gpus, &chosen_gpus, &demand);
                let gpus: Vec<GpuKey> = chosen_gpus
                    .iter()
                    .map(|&i| gpu_ids_per_host[hi][i])
                    .collect();
                let host_name = v.name.to_string();
                job.gpu_ids = gpus.iter().map(|g| g.1).collect();
                job.gpu_vendor = gpus.first().map(|g| g.0);
                job.state = JobState::Running;
                job.host = Some(host_name.clone());
                job.attempts += 1;
                job.hosts_tried.push(host_name);
                if job.started_at.is_none() {
                    job.started_at = Some(now);
                }
                changed_ids.push(key.id.clone());
                picks.push((hi, key.id, gpus));
                room = base_views.iter().any(|v| v.schedulable && v.free() > 0);
            }
            drop(scratch_views);
            drop(base_views);
            inner.queue = waiting;
            let now_inst = Instant::now();
            for (hi, id, gpus) in picks {
                let (cpus, mem_mb, share, gpu_mem_mb) = {
                    let j = &inner.jobs[&id];
                    let s = &j.spec;
                    (s.cpus(), s.mem_mb(), s.gpu_share_milli(), s.gpu_mem_mb())
                };
                let host = &mut inner.hosts[hi];
                host.used += cpus;
                host.running += 1;
                match (share, gpus.first()) {
                    (Some(milli), Some(&key)) => host.gpu_shares.push(GpuShare {
                        job: id.clone(),
                        key,
                        milli,
                        mem_mb: gpu_mem_mb,
                        since: now_inst,
                    }),
                    _ => host.gpus_held.extend(&gpus),
                }
                if mem_mb > 0 {
                    host.mem_holds.push(MemHold {
                        job: id.clone(),
                        mb: mem_mb,
                        since: now_inst,
                    });
                }
                let worker = host.idle.pop();
                let (tx, rx) = watch::channel(None);
                inner.stops.insert(id.clone(), tx);
                to_spawn.push(SpawnAttempt {
                    id,
                    hi,
                    worker,
                    stop_rx: rx,
                });
            }
            if !changed_ids.is_empty() {
                changed = true;
                inner.dirty = true;
                for id in &changed_ids {
                    inner.notify_job(id);
                }
            }
        }
        if changed {
            self.bump();
        }
        for s in to_spawn {
            let d = self.clone();
            tokio::spawn(async move { d.run_attempt(s.id, s.hi, s.worker, s.stop_rx).await });
        }
    }

    // ---------- running ----------

    /// Append to a job's log. Callers hold the lock, so a reader never sees a
    /// finished job before the last line about it.
    fn note_locked(&self, inner: &mut Inner, id: &str, text: &str) {
        // While a command runs, its log holds `log_other` bytes besides its
        // output, and the copy on disk must be right whenever a crash comes:
        // first save where the output is now, with no count; then write the
        // line; then save the new count.
        let other = inner.attempts.get(id).and_then(|rt| rt.log_other);
        let file = self.open_log(id);
        if let (Some(other), Ok(f)) = (other, &file) {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            let rt = inner.attempts.get_mut(id).expect("checked");
            rt.offset = rt.offset.max(len.saturating_sub(other));
            rt.log_other = None;
            self.save_attempts_locked(inner);
        }
        let wrote = file.and_then(|mut f| f.write_all(text.as_bytes()));
        if wrote.is_ok() {
            Self::grow(inner, &self.log_path(id), id, text.len());
            if let (Some(other), Some(rt)) = (other, inner.attempts.get_mut(id)) {
                rt.log_other = Some(other + text.len() as u64);
                self.save_attempts_locked(inner);
            }
        }
    }

    fn note(&self, id: &str, text: &str) {
        {
            let mut inner = self.lock();
            self.note_locked(&mut inner, id, text);
            inner.notify_job(id);
        }
        self.bump();
    }

    /// Something happened to a job that matters after its log is pruned (a
    /// lost connection, a requeue, a failed cancel): note `reason` in its
    /// log as an `[lb]` line and say the same in the daemon's journal.
    fn event_locked(&self, inner: &mut Inner, id: &str, host: &str, lvl: Lvl, reason: &str) {
        let attempt = inner.jobs.get(id).map_or(0, |j| j.attempts);
        journal(lvl, id, host, attempt, reason);
        self.note_locked(inner, id, &format!("[lb] {reason}\n"));
    }

    fn event(&self, id: &str, host: &str, lvl: Lvl, reason: &str) {
        {
            let mut inner = self.lock();
            self.event_locked(&mut inner, id, host, lvl, reason);
            inner.notify_job(id);
        }
        self.bump();
    }

    fn grow(inner: &mut Inner, path: &Path, id: &str, n: usize) {
        match inner.log_len.get_mut(id) {
            Some(len) => *len += n as u64,
            None => {
                // First write since this daemon started: the file may be older.
                let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(n as u64);
                inner.log_len.insert(id.to_string(), len);
            }
        }
    }

    /// The attempt's command started (or a picked-up one goes on), with
    /// `offset` bytes of its output already in the log: from here on, all
    /// the log gets is the command's output (unless it is full, `!exact`),
    /// so save how much of it isn't (`AttemptRt::log_other`) before any more
    /// comes.
    fn output_starts(&self, id: &str, offset: u64, exact: bool) {
        let mut inner = self.lock();
        // `[lb]` lines go into the file under the lock, so its size is
        // settled here.
        let len = exact
            .then(|| std::fs::metadata(self.log_path(id)).ok())
            .flatten();
        let Some(rt) = inner.attempts.get_mut(id) else {
            return;
        };
        rt.offset = offset;
        rt.log_other = len.and_then(|m| m.len().checked_sub(offset));
        self.save_attempts_locked(&mut inner);
    }

    /// The log stops being only the command's output, which has reached
    /// `offset` bytes: save that exact offset instead.
    fn output_ends(&self, id: &str, offset: u64) {
        let mut inner = self.lock();
        let Some(rt) = inner.attempts.get_mut(id) else {
            return;
        };
        let had = rt.log_other.take().is_some();
        rt.offset = offset;
        if had {
            self.save_attempts_locked(&mut inner);
        }
    }

    /// A worker wrote `n` bytes to the job's log, and the attempt has had
    /// `offset` bytes of its command's output so far.
    fn log_grew(&self, id: &str, n: usize, offset: Option<u64>) {
        {
            let mut inner = self.lock();
            if let Some(off) = offset
                && let Some(rt) = inner.attempts.get_mut(id)
            {
                rt.offset = off;
                inner.attempts_dirty = true;
            }
            if n == 0 {
                return;
            }
            Self::grow(&mut inner, &self.log_path(id), id, n);
            inner.notify_job(id);
        }
        self.bump();
    }

    async fn run_attempt(
        self: Arc<Self>,
        id: String,
        hi: usize,
        mut worker: Option<IdleWorker>,
        stop_rx: watch::Receiver<Option<Stop>>,
    ) {
        let (host, job) = {
            let inner = self.lock();
            (
                inner.hosts[hi].cfg.clone(),
                inner.jobs.get(&id).cloned().expect("job exists"),
            )
        };
        if job.attempts > 1 {
            let reason = format!("attempt {} on host {}", job.attempts, host.name);
            self.event(&id, &host.name, Lvl::Info, &reason);
        }
        let mut env = Vec::new();
        if !job.gpu_ids.is_empty() {
            env.extend(gpu_env(job.gpu_vendor.unwrap_or_default(), &job.gpu_ids));
            if let Some(milli) = job.spec.gpu_share_milli() {
                env.extend(shared_gpu_env(milli, job.spec.gpu_mem_mb()));
            }
        }
        env.extend(job.spec.env.clone());
        // Jobs whose secrets were lost in a restart fail on load, so they're here.
        env.extend(self.lock().secrets.get(&id).cloned().unwrap_or_default());
        let mut jl = JobLine {
            job_id: &id,
            command: &job.spec.command,
            env: &env,
            shard: job.spec.shard.unwrap_or(0),
            shards: job.spec.shards.unwrap_or(1),
            cpus: job.spec.cpus(),
            repo: job.spec.repo.as_deref(),
            rev: job.spec.rev.as_deref(),
            cache_key: job.spec.cache_key.as_deref(),
            snapshot: job.spec.snapshot.as_deref(),
            push: false,
            cwd: job.spec.cwd.as_deref(),
            out: &job.spec.out,
            out_max: crate::outfiles::MAX_OUT,
            out_cap: self.out_cap(),
        };
        let line = script::job_line(&jl);
        jl.push = jl.snapshot.is_some();
        let push_line = script::job_line(&jl);
        let snapshot = job.spec.snapshot.clone();
        // A file from an earlier attempt is stale.
        let _ = std::fs::remove_file(self.out_path(&id));
        let timeout_at = job
            .spec
            .timeout_secs
            .map(|s| Instant::now() + Duration::from_secs(s));
        {
            let mut inner = self.lock();
            let rt = AttemptRt {
                offset: 0,
                since: now_ms(),
                in_setup: false,
                log_other: None,
                unreachable_since: 0,
            };
            inner.attempts.insert(id.clone(), rt);
            inner.attempts_dirty = true;
        }
        let outcome = loop {
            let log = match JobLog::open(&self.log_path(&id), self.cfg.max_log_mb * 1024 * 1024) {
                Ok(f) => f,
                Err(e) => break Outcome::failed(format!("cannot open log: {e}")),
            };
            let (reply, result) = oneshot::channel();
            let mut a = Assignment {
                job_id: id.clone(),
                line: line.clone(),
                push_line: push_line.clone(),
                snapshot: snapshot.clone(),
                log,
                stop_rx: stop_rx.clone(),
                timeout_secs: job.spec.timeout_secs,
                timeout_at,
                offset: 0,
                reply,
            };
            let reused = worker.is_some();
            if let Some(w) = worker.take() {
                match w.tx.try_send(a) {
                    Ok(()) => {}
                    // It closed just now: use a new one.
                    Err(e) => {
                        a = e.into_inner();
                        self.spawn_worker(hi, Some(a));
                    }
                }
            } else {
                self.spawn_worker(hi, Some(a));
            }
            let o = result.await.unwrap_or_default();
            if reused && o.exit.is_none() && !o.started && o.stop.is_none() {
                // The idle worker was already dead (its connection dropped
                // while it waited). Make sure nothing of the job runs there,
                // then try once more on a new worker.
                debug!(host = %host.name, job = %id, "idle worker was gone; retrying");
                let cancel = script::cancel_script(host.os, &host.base_dir(), &id, false);
                let _ = self.ctl_script(hi, &cancel, Duration::from_secs(30)).await;
                continue;
            }
            break o;
        };
        // The command started and the connection dropped: it most likely
        // still runs there, so pick it up again rather than run it twice.
        let dropped = outcome.ran && outcome.exit.is_none() && outcome.stop.is_none();
        if dropped && self.cfg.reconnect_secs > 0 && !self.lock().stopping {
            self.reconnect(&id, hi, stop_rx, outcome).await;
        } else {
            self.finish_attempt(&id, hi, outcome);
        }
    }

    /// Most bytes of a job's output kept on its host for a restarted daemon
    /// to read back: as much as its log keeps.
    fn out_cap(&self) -> u64 {
        self.cfg.max_log_mb.saturating_mul(1024 * 1024)
    }

    /// Start a worker on a host: for one job (`first`), or warm with none.
    fn spawn_worker(self: &Arc<Self>, hi: usize, first: Option<Assignment>) {
        let mux = self.lock().hosts[hi].acquire_mux();
        let d = self.clone();
        tokio::spawn(async move { d.worker_main(hi, mux, first).await });
    }

    /// Bring a host's idle workers up to its `warm_sessions`.
    fn refill(self: &Arc<Self>, hi: usize) {
        let mut inner = self.lock();
        if inner.stopping {
            return;
        }
        let h = &mut inner.hosts[hi];
        if !h.schedulable() || h.mode == Some(Mode::Oneshot) {
            return;
        }
        // Until the first worker has shown what the shell can do, start one.
        let want = match h.mode {
            Some(_) => h.cfg.warm_sessions,
            None => h.cfg.warm_sessions.min(1),
        };
        let mut start = Vec::new();
        while (h.idle.len() as u32) + h.warming < want {
            h.warming += 1;
            start.push(h.acquire_mux());
        }
        drop(inner);
        for mux in start {
            let d = self.clone();
            tokio::spawn(async move { d.worker_main(hi, mux, None).await });
        }
    }

    /// Take a worker off its host's idle list. False if it isn't there:
    /// a job claimed it, or the host dropped its idle workers.
    fn unlist(&self, hi: usize, wid: u64) -> bool {
        let mut inner = self.lock();
        let idle = &mut inner.hosts[hi].idle;
        let before = idle.len();
        idle.retain(|w| w.id != wid);
        idle.len() != before
    }

    async fn worker_main(self: Arc<Self>, hi: usize, mux: usize, first: Option<Assignment>) {
        let wid = self.seq.fetch_add(1, Ordering::Relaxed);
        // A warm worker counts as "warming" until it is idle for the first time.
        let mut warming = first.is_none();
        self.worker_life(hi, wid, mux, first, &mut warming).await;
        let mut inner = self.lock();
        let h = &mut inner.hosts[hi];
        h.idle.retain(|w| w.id != wid);
        h.release_mux(mux);
        if warming {
            h.warming = h.warming.saturating_sub(1);
        }
    }

    async fn worker_life(
        self: &Arc<Self>,
        hi: usize,
        wid: u64,
        mux: usize,
        mut next: Option<Assignment>,
        warming: &mut bool,
    ) {
        let (cfg, detect_lock) = {
            let inner = self.lock();
            let h = &inner.hosts[hi];
            (h.cfg.clone(), h.detect_lock.clone())
        };
        if let Err(e) = self.warm(hi, Mux::Job(mux)).await {
            // The session's own connection attempt will fail and be reported.
            debug!(host = %cfg.name, "ssh master: {e:#}");
        }
        // Each session's markers carry a nonce of its own, so a job's output
        // can't pass for them (see `script`).
        let nonce = script::new_nonce();
        let prelude = script::worker_script(&WorkerScript {
            host: &cfg.name,
            os: cfg.os,
            base_dir: &cfg.base_dir(),
            wid: &format!("w{:x}-{wid}", now_ms()),
            low_cpu_priority: cfg.low_cpu_priority,
            cache_max_kb: cfg.cache_max_kb(),
            snapshot_max_kb: self.cfg.snapshot_max_kb(),
            prune_mirrors_days: self.cfg.prune_mirrors_days,
            nonce: &nonce,
        });
        let spawn = |launch: Launch| {
            Session::spawn(
                transport::command(&cfg, &self.mux_dir(), Mux::Job(mux), launch),
                &nonce,
            )
        };

        // Find out (once per host) how its shell takes job lines.
        let mut sess: Option<Session> = None;
        let mut ready = false;
        let mode = {
            let _one = detect_lock.lock().await;
            let known = self.lock().hosts[hi].mode;
            match known {
                Some(m) => m,
                None => {
                    let found = match self.detect(&cfg, mux, &prelude, &nonce).await {
                        Detect::Stream(launch, s) => {
                            sess = Some(*s);
                            ready = true;
                            Mode::Stream(launch)
                        }
                        Detect::Oneshot => Mode::Oneshot,
                        Detect::Unreachable(o) => {
                            if let Some(a) = next.take() {
                                let _ = a.reply.send(o);
                            }
                            return;
                        }
                    };
                    info!(host = %cfg.name, mode = found.as_str(), "session mode");
                    self.lock().hosts[hi].mode = Some(found);
                    found
                }
            }
        };

        let launch = match mode {
            Mode::Stream(launch) => launch,
            Mode::Oneshot => {
                // Script and job in one write, then EOF, as the shell needs.
                let Some(a) = next.take() else { return };
                let Ok(mut s) = spawn(Launch::Plain) else {
                    return;
                };
                let text = format!("{prelude}{}", a.push_line);
                let mut sent = s.send(&text).await.is_ok();
                if sent && let Some(snap_id) = &a.snapshot {
                    sent = self.send_snapshot(&mut s, snap_id, None).await.is_ok();
                }
                if sent {
                    // Read once the job has ended: its files go then.
                    let _ = s.send(&script::gc_line()).await;
                }
                s.close_stdin();
                let (outcome, reply, _) = self.run_job(hi, &mut s, a, sent).await;
                let _ = reply.send(outcome);
                let _ =
                    tokio::time::timeout(WORKER_EXIT, async { while s.next().await != Ev::Eof {} })
                        .await;
                return;
            }
        };
        let mut sess = match sess {
            Some(s) => s,
            None => {
                let mut s = match spawn(launch) {
                    Ok(s) => s,
                    Err(e) => {
                        if let Some(a) = next.take() {
                            let failed = Outcome::failed(format!("cannot start transport: {e}"));
                            let _ = a.reply.send(failed);
                        }
                        return;
                    }
                };
                if s.send(&prelude).await.is_err() && next.is_none() {
                    return;
                }
                s
            }
        };
        if next.is_none() && !ready && sess.wait_marker(WORKER_READY).await != Some(Marker::Ready) {
            return;
        }

        // Jobs left dirs behind that an idle worker should delete.
        let mut dirty = false;
        'life: loop {
            let mut report = None;
            if let Some(a) = next.take() {
                let sent = sess.send(&a.line).await.is_ok();
                let (outcome, reply, reusable) = self.run_job(hi, &mut sess, a, sent).await;
                if !reusable {
                    let _ = reply.send(outcome);
                    // The job may still run or need its files: leave them.
                    dirty = false;
                    break;
                }
                dirty = true;
                report = Some((reply, outcome));
            }
            // Go on the idle list before reporting the job: its slot is free
            // the moment it is reported, and the next job should find this
            // worker instead of starting a new one. (The shell reads lines in
            // order, so it may still be tidying up when the next one arrives.)
            let (tx, mut rx) = mpsc::channel::<Assignment>(1);
            let listed = {
                let mut inner = self.lock();
                let h = &mut inner.hosts[hi];
                if *warming {
                    *warming = false;
                    h.warming = h.warming.saturating_sub(1);
                }
                let ok = h.schedulable();
                if ok {
                    h.idle.push(IdleWorker { id: wid, tx });
                }
                ok
            };
            if let Some((reply, outcome)) = report {
                let _ = reply.send(outcome);
            }
            if !listed {
                break;
            }
            let mut idle_until = Instant::now() + IDLE_TTL;
            loop {
                tokio::select! {
                    a = rx.recv() => match a {
                        Some(a) => { next = Some(a); break; }
                        None => break 'life,
                    },
                    ev = sess.next() => if ev == Ev::Eof { break 'life },
                    _ = tokio::time::sleep(GC_AFTER_IDLE), if dirty => {
                        // Stays listed: a job that arrives meanwhile just
                        // waits for the delete, which beats a new session.
                        if sess.send(&script::gc_line()).await.is_err() {
                            break 'life;
                        }
                        dirty = false;
                    }
                    _ = tokio::time::sleep_until(idle_until.into()) => {
                        let surplus = {
                            let inner = self.lock();
                            let h = &inner.hosts[hi];
                            h.idle.len() as u32 > h.cfg.warm_sessions || !h.schedulable()
                        };
                        if !surplus {
                            idle_until = Instant::now() + IDLE_TTL;
                        } else if self.unlist(hi, wid) {
                            break 'life;
                        } else {
                            // Claimed in the meantime: the job comes first.
                            match rx.recv().await {
                                Some(a) => { next = Some(a); break; }
                                None => break 'life,
                            }
                        }
                    }
                }
            }
        }
        // Let the worker delete its dirs and exit by itself. It keeps the
        // last job's files until it hears from us again (a daemon that
        // restarted may still need them), so say it's done with them.
        if dirty {
            let _ = sess.send(&script::gc_line()).await;
        }
        sess.close_stdin();
        let _ = tokio::time::timeout(WORKER_EXIT, async { while sess.next().await != Ev::Eof {} })
            .await;
    }

    /// Try the ways of starting a streaming worker in turn. A worker passes
    /// if it reports ready and then answers a line sent a moment later.
    /// `prelude` is the worker script, made with `nonce`.
    async fn detect(&self, cfg: &HostConfig, mux: usize, prelude: &str, nonce: &str) -> Detect {
        let mut ways = vec![Launch::Plain];
        if cfg.os == crate::config::Os::Windows
            && !cfg.is_local()
            && transport::pump_command(&cfg.shell()).is_some()
        {
            ways.push(Launch::Pump);
        }
        for launch in ways {
            let cmd = transport::command(cfg, &self.mux_dir(), Mux::Job(mux), launch);
            let mut s = match Session::spawn(cmd, nonce) {
                Ok(s) => s,
                Err(e) => {
                    let failed = Outcome::failed(format!("cannot start transport: {e}"));
                    return Detect::Unreachable(failed);
                }
            };
            let ping = format!("{:x}", now_ms());
            let passed = s.send(prelude).await.is_ok()
                && s.wait_marker(WORKER_READY).await == Some(Marker::Ready)
                && {
                    tokio::time::sleep(PING_SETTLE).await;
                    s.send(&script::ping_line(&ping)).await.is_ok()
                }
                && s.wait_marker(WORKER_PONG).await == Some(Marker::Pong(ping));
            if passed {
                return Detect::Stream(launch, Box::new(s));
            }
            // ssh exits with 255 when the connection itself failed.
            let code = s.exit_code().await;
            if code == Some(255) {
                return Detect::Unreachable(Outcome {
                    transport_code: code,
                    stderr: s.stderr(),
                    ..Default::default()
                });
            }
            debug!(host = %cfg.name, ?launch, ?code, "worker check failed");
        }
        Detect::Oneshot
    }

    /// Run one job on a worker that has been sent its line (`sent`) and copy
    /// its output to the log. Returns the outcome, where to report it, and
    /// whether the worker can take another job afterwards.
    async fn run_job(
        self: &Arc<Self>,
        hi: usize,
        sess: &mut Session,
        a: Assignment,
        sent: bool,
    ) -> (Outcome, oneshot::Sender<Outcome>, bool) {
        let Assignment {
            job_id: id,
            snapshot,
            mut log,
            mut stop_rx,
            timeout_secs,
            timeout_at,
            mut offset,
            reply,
            ..
        } = a;
        let far = Instant::now() + Duration::from_secs(10 * 365 * 86400);
        let mut exit: Option<i32> = None;
        let mut started = false;
        // Between LB-RUN and LB-RAN all output is the command's.
        let mut ran = false;
        let mut in_cmd = false;
        // The log is full: output goes to its tail file now.
        let mut tailing = false;
        // The log's last byte is a newline (or it has none from us yet).
        let mut at_bol = true;
        let mut gone = false;
        let mut stop: Option<Stop> = None;
        let mut kill_at: Option<Instant> = None;
        // The daemon is stopping and lets the job finish its setup until then.
        let mut setup_until: Option<Instant> = None;
        let mut watching = true;
        let mut out: Option<OutRecv> = None;
        let mut out_bytes = None;
        loop {
            if !sent {
                break; // without its line the worker has nothing to run
            }
            tokio::select! {
                ev = sess.next() => match ev {
                    Ev::Out(bytes) => {
                        if let Some(b) = bytes.last() {
                            at_bol = *b == b'\n';
                        }
                        let n = log.write(&bytes).unwrap_or(0);
                        if in_cmd {
                            offset += bytes.len() as u64;
                        }
                        self.log_grew(&id, n, in_cmd.then_some(offset));
                        if in_cmd && log.tailing() && !tailing {
                            tailing = true;
                            self.output_ends(&id, offset);
                        }
                    }
                    Ev::Marker(Marker::Start) => {
                        started = true;
                        self.reconnected(&id);
                    }
                    Ev::Marker(Marker::Run) => {
                        ran = true;
                        in_cmd = true;
                        self.mark_recovery(&id, RecoverState::PickedUp);
                        tailing = log.tailing();
                        self.output_starts(&id, offset, !tailing);
                        if setup_until.is_some() && stop.is_none() {
                            // Its setup is done and its command runs on
                            // without us, like every other running job.
                            stop = Some(Stop::Detach);
                            break;
                        }
                    }
                    Ev::Marker(Marker::Ran) => {
                        in_cmd = false;
                        self.output_ends(&id, offset);
                    }
                    Ev::Marker(Marker::Gone) => gone = true,
                    Ev::Marker(Marker::Skip(skipped)) if in_cmd => {
                        // Counted as received, so the next daemon to pick the
                        // job up asks for what follows the gap.
                        offset += skipped;
                        let note = format!(
                            "{}[lb] … {skipped} bytes of output dropped here: while no daemon followed the job, {} kept only its newest {} MB …\n",
                            if at_bol { "" } else { "\n" },
                            self.lock().hosts[hi].cfg.name,
                            self.cfg.max_log_mb,
                        );
                        at_bol = true;
                        let n = log.gap(skipped, note.as_bytes()).unwrap_or(0);
                        self.log_grew(&id, n, Some(offset));
                        // The log no longer holds every byte counted: a
                        // crash resumes from the saved offset instead.
                        self.output_ends(&id, offset);
                    }
                    Ev::Marker(Marker::Need(want)) => {
                        // Only the job's own snapshot; anything else gets
                        // "none", which fails the job's setup.
                        let sent = match snapshot.as_deref() {
                            Some(s) if s == want => self.send_snapshot(sess, s, None).await,
                            _ => sess.send("0\n").await,
                        };
                        if let Err(e) = sent {
                            debug!(job = %id, "sending snapshot failed: {e}");
                            break;
                        }
                    }
                    Ev::Marker(Marker::NeedDelta(want, have)) => {
                        let sent = match snapshot.as_deref() {
                            Some(s) if s == want => self.send_snapshot(sess, s, Some(&have)).await,
                            _ => sess.send("0\n").await,
                        };
                        if let Err(e) = sent {
                            debug!(job = %id, "sending snapshot delta failed: {e}");
                            break;
                        }
                    }
                    Ev::Marker(Marker::Exit(code)) => {
                        exit = Some(code);
                        break;
                    }
                    Ev::Marker(Marker::OutBegin) => {
                        out = Some(OutRecv::new(self.out_path(&id), false));
                    }
                    Ev::Marker(Marker::OutBeginGz) => {
                        out = Some(OutRecv::new(self.out_path(&id), true));
                    }
                    Ev::Marker(Marker::Data(line)) => {
                        if let Some(o) = out.as_mut() {
                            o.add(&line);
                        }
                    }
                    Ev::Marker(Marker::OutEnd(rc)) => {
                        if let Some(o) = out.take() {
                            match o.finish(rc) {
                                Ok(n) => {
                                    out_bytes = Some(n);
                                    self.note(&id, &format!("[lb] --out: {n} bytes ready to fetch\n"));
                                }
                                Err(e) => self.note(&id, &format!("[lb] --out: {e}\n")),
                            }
                        }
                    }
                    Ev::Marker(Marker::BadLine) | Ev::Eof => break,
                    Ev::Marker(_) => {}
                },
                ch = stop_rx.changed(), if watching && stop.is_none() => {
                    match ch {
                        Ok(()) => {
                            let s = *stop_rx.borrow();
                            if let Some(s) = s {
                                if s == Stop::Detach && !ran {
                                    // Still in setup (clone, snapshot): let
                                    // it finish while the daemon may wait,
                                    // so the command starts and runs on.
                                    let now = Instant::now();
                                    let until = self.lock().setup_deadline.filter(|t| *t > now);
                                    if let Some(until) = until {
                                        setup_until = Some(until);
                                        let secs = (until - now).as_secs_f64().ceil();
                                        let note = format!(
                                            "[lb] the daemon is stopping; letting the job's setup finish first (up to {secs}s)\n"
                                        );
                                        self.note(&id, &note);
                                        continue;
                                    }
                                    stop = Some(s);
                                    self.let_go_setup(hi, sess);
                                    break;
                                }
                                stop = Some(s);
                                if s == Stop::Detach {
                                    // The command runs on without us.
                                    break;
                                }
                                self.note(&id, "[lb] cancel requested\n");
                                self.remote_cancel(hi, &id, true);
                                kill_at = Some(Instant::now() + KILL_GRACE);
                            }
                        }
                        Err(_) => watching = false,
                    }
                }
                _ = tokio::time::sleep_until(timeout_at.unwrap_or(far).into()), if timeout_at.is_some() && stop.is_none() => {
                    stop = Some(Stop::Timeout);
                    let host = self.lock().hosts[hi].cfg.name.clone();
                    let reason = format!("timed out after {}s", timeout_secs.unwrap_or(0));
                    self.event(&id, &host, Lvl::Warn, &reason);
                    self.remote_cancel(hi, &id, true);
                    kill_at = Some(Instant::now() + KILL_GRACE);
                }
                _ = tokio::time::sleep_until(kill_at.unwrap_or(far).into()), if kill_at.is_some() => {
                    sess.kill();
                    kill_at = None;
                }
                _ = tokio::time::sleep_until(setup_until.unwrap_or(far).into()), if setup_until.is_some() && stop.is_none() => {
                    // Its setup takes too long: leave it, and the next
                    // daemon runs the job again.
                    stop = Some(Stop::Detach);
                    self.let_go_setup(hi, sess);
                    break;
                }
            }
        }
        if let Ok(n) = log.finish()
            && n > 0
        {
            self.log_grew(&id, n, None);
        }
        let _ = log.flush();
        let (transport_code, stderr) = match (exit, stop) {
            (Some(_), _) | (None, Some(Stop::Detach)) => (None, String::new()),
            (None, _) => (sess.exit_code().await, sess.stderr()),
        };
        if let Some(o) = out {
            // The attempt ended in the middle of sending them.
            let _ = o.finish(-1);
        }
        let reusable = exit.is_some() && stop.is_none();
        let outcome = Outcome {
            exit,
            stop,
            transport_code,
            stderr,
            started,
            out_bytes,
            ran,
            gone,
        };
        (outcome, reply, reusable)
    }

    /// Leave a worker whose job is still in setup when the daemon stops. A
    /// local shell is not killed: its next write fails, so it frees the
    /// locks it holds and exits before the command starts, and a clone it
    /// is in the middle of finishes into the host's cache for the rerun.
    /// Over ssh, killing the client is what closes the session there.
    fn let_go_setup(&self, hi: usize, sess: &mut Session) {
        let remote = self.lock().hosts[hi].cfg.ssh_dest().is_some();
        sess.let_go(remote);
    }

    /// Stream a snapshot pack to a worker. If `base` is given and present in
    /// the daemon's shared store, packs only the changed objects (`commit ^base^{tree}`).
    async fn send_snapshot(
        &self,
        sess: &mut Session,
        commit: &str,
        base: Option<&str>,
    ) -> std::io::Result<()> {
        let store = self.snapshot_store_dir();
        if let Some(b) = base
            && b != commit
            && crate::snapshot::is_commit_id(b)
            && self.snapshot_ref_path(b).exists()
            && self.snapshot_ref_path(commit).exists()
        {
            let store_bg = store.clone();
            let c_bg = commit.to_string();
            let b_bg = b.to_string();
            if let Ok(Ok(pack)) = tokio::task::spawn_blocking(move || {
                crate::snapshot::pack(&store_bg, &c_bg, Some(&b_bg))
            })
            .await
            {
                return send_bytes(sess, &pack).await;
            }
        }
        if let Ok(path) = self.snapshot_path(commit)
            && path.exists()
        {
            return send_data(sess, &path).await;
        }
        if self.snapshot_ref_path(commit).exists() {
            let store_bg = store;
            let c_bg = commit.to_string();
            if let Ok(Ok(pack)) =
                tokio::task::spawn_blocking(move || crate::snapshot::pack(&store_bg, &c_bg, None))
                    .await
            {
                return send_bytes(sess, &pack).await;
            }
        }
        sess.send("0\n").await
    }

    /// Bring up the ssh control master for a pool, one connection at a time.
    /// Skips spawning `ssh -O check` if this pool was confirmed alive within
    /// the last 10 seconds, avoiding serialized subprocess storms during bursts.
    async fn warm(&self, hi: usize, mux: Mux) -> Result<()> {
        const WARM_TTL: Duration = Duration::from_secs(10);
        let (cfg, lock, fresh) = {
            let inner = self.lock();
            let h = &inner.hosts[hi];
            let (lock, warmed) = match mux {
                Mux::Control => (h.ctl_lock.clone(), h.ctl_warmed),
                Mux::Job(n) => (h.mux_locks[n].clone(), h.mux_warmed[n]),
            };
            let fresh = !h.suspect && warmed.is_some_and(|t| t.elapsed() < WARM_TTL);
            (h.cfg.clone(), lock, fresh)
        };
        if cfg.is_local() || fresh {
            return Ok(());
        }
        let _guard = lock.lock().await;
        // Re-check after acquiring the lock: another worker in the same burst
        // may have just verified or started this control master.
        {
            let inner = self.lock();
            let h = &inner.hosts[hi];
            let warmed = match mux {
                Mux::Control => h.ctl_warmed,
                Mux::Job(n) => h.mux_warmed[n],
            };
            if !h.suspect && warmed.is_some_and(|t| t.elapsed() < WARM_TTL) {
                return Ok(());
            }
        }
        let res = transport::ensure_master(&cfg, &self.mux_dir(), mux).await;
        let mut inner = self.lock();
        let h = &mut inner.hosts[hi];
        let now = res.is_ok().then(Instant::now);
        match mux {
            Mux::Control => h.ctl_warmed = now,
            Mux::Job(n) => {
                if let Some(slot) = h.mux_warmed.get_mut(n) {
                    *slot = now;
                }
            }
        }
        res
    }

    /// Run a short script (probe, cancel) over the host's control connection.
    async fn ctl_script(
        &self,
        hi: usize,
        script: &str,
        timeout: Duration,
    ) -> Result<transport::ScriptOutput> {
        let (cfg, sem) = {
            let inner = self.lock();
            (inner.hosts[hi].cfg.clone(), inner.hosts[hi].ctl_sem.clone())
        };
        let _permit = sem.acquire_owned().await?;
        self.warm(hi, Mux::Control).await?;
        transport::run_script(&cfg, &self.mux_dir(), script, timeout).await
    }

    /// Ask the host to kill the job's process tree (best effort, in the
    /// background). `keep_flag` also stops a job that hasn't started yet.
    fn remote_cancel(self: &Arc<Self>, hi: usize, id: &str, keep_flag: bool) {
        let host = self.lock().hosts[hi].cfg.clone();
        let script = script::cancel_script(host.os, &host.base_dir(), id, keep_flag);
        let id = id.to_string();
        let d = self.clone();
        tokio::spawn(async move {
            let res = d.ctl_script(hi, &script, Duration::from_secs(30)).await;
            match res {
                Ok(o) => d.note(&id, &format!("[lb] {} on {}\n", o.stdout.trim(), host.name)),
                Err(e) => {
                    let reason = format!("cancel on {} failed: {e:#}", host.name);
                    d.event(&id, &host.name, Lvl::Warn, &reason);
                }
            }
        });
    }

    fn finish_attempt(self: &Arc<Self>, id: &str, hi: usize, o: Outcome) {
        let now = now_ms();
        let mut reprobe = false;
        {
            let mut guard = self.lock();
            let inner = &mut *guard;
            inner.stops.remove(id);
            inner.interrupted.retain(|i| i != id);
            let retries_default = self.cfg.max_retries;
            let Some(job) = inner.jobs.get_mut(id) else {
                return;
            };
            let host = &mut inner.hosts[hi];
            host.release(job);
            job.reconnecting_since = None;
            job.reconnecting_until = None;
            if inner.stopping && o.exit.is_none() {
                // The attempt may still be running there. The job stays
                // `running` in jobs.json (and its output offset in
                // attempts.json), so the next daemon picks it up there, or
                // stops what is left of it before it runs the job again.
                if !o.ran
                    && let Some(rt) = inner.attempts.get_mut(id)
                {
                    rt.in_setup = true;
                    inner.attempts_dirty = true;
                }
                let note = if o.ran && inner.stop_jobs {
                    format!(
                        "[lb] the daemon is stopping; stopping the job on {}\n",
                        host.cfg.name
                    )
                } else if o.ran {
                    format!(
                        "[lb] the daemon is stopping; the job keeps running on {} and the daemon picks it up again when it is back\n",
                        host.cfg.name
                    )
                } else {
                    format!(
                        "[lb] the daemon stopped before the job's command started on {}; it runs again when the daemon is back\n",
                        host.cfg.name
                    )
                };
                self.note_locked(inner, id, &note);
                inner.notify_job(id);
                drop(guard);
                self.bump();
                return;
            }
            inner.attempts.remove(id);
            inner.attempts_dirty = true;
            let job = inner.jobs.get_mut(id).expect("present");
            let host = &mut inner.hosts[hi];
            job.exit_code = o.exit;
            job.out_bytes = o.out_bytes;
            let mut notes = String::new();
            let mut requeue = false;
            let state = match (o.stop, o.exit) {
                (Some(Stop::Cancel), _) => JobState::Cancelled,
                (Some(Stop::Timeout), _) => JobState::TimedOut,
                (_, Some(0)) => JobState::Succeeded,
                (_, Some(code)) => {
                    if code == script::SETUP_FAILED && !o.ran {
                        let why = format!(
                            "setup failed on {} (exit {code}; the job's log says why)",
                            host.cfg.name
                        );
                        journal(Lvl::Warn, id, &host.cfg.name, job.attempts, &why);
                    }
                    JobState::Failed
                }
                (None | Some(Stop::Detach), None) => {
                    let msg = if o.gone {
                        // Reconnected, but the job is gone (the host rebooted).
                        format!(
                            "lost connection to {}, and nothing of attempt {} is left there",
                            host.cfg.name, job.attempts
                        )
                    } else {
                        let msg = lost_msg(&host.cfg.name, &o);
                        host.lost(&msg);
                        reprobe = true;
                        msg
                    };
                    journal(Lvl::Warn, id, &host.cfg.name, job.attempts, &msg);
                    notes += &format!("[lb] {msg}\n");
                    if may_retry(job, retries_default) {
                        let requeued = "requeued on another host";
                        journal(Lvl::Warn, id, &host.cfg.name, job.attempts, requeued);
                        notes += &format!("[lb] {requeued}\n");
                        requeue = true;
                        JobState::Queued
                    } else {
                        job.error_kind = Some("transport".into());
                        job.error = Some(msg);
                        JobState::Error
                    }
                }
            };
            // The log gets its last lines before the job shows as finished.
            if !notes.is_empty() {
                self.note_locked(inner, id, &notes);
            }
            let job = inner.jobs.get_mut(id).expect("present");
            job.state = state;
            if state.is_done() {
                job.finished_at = Some(now);
            }
            if state == JobState::Error {
                journal_error(job);
            }
            if requeue {
                inner.enqueue(id.to_string());
            }
            inner.dirty = true;
            inner.notify_job(id);
        }
        self.bump();
        if o.exit.is_none() {
            // No exit marker: the job may still be running there, or a cancel
            // flag may be waiting for a job that never arrived. Clean up both,
            // once the host answers if it doesn't now.
            self.cleanup_later(hi, id);
        }
        if reprobe {
            let d = self.clone();
            tokio::spawn(async move { d.probe_host(hi).await });
        }
        self.wake.notify_one();
    }

    // ---------- persistence ----------

    fn persist(&self) {
        let _io = self.history_io.lock().unwrap_or_else(|e| e.into_inner());
        self.persist_attempts();
        let keep_ms = self.cfg.history_hours.saturating_mul(3_600_000);
        let (mut jobs, done, rewrite, dropped, secrets) = {
            let mut inner = self.lock();
            if !inner.dirty || inner.stopped {
                return;
            }
            inner.dirty = false;
            // At most once a minute (a scan of every finished job), or at
            // once when `sweep_history_bytes` picked some.
            let now = now_ms();
            let dropped =
                if now.saturating_sub(inner.history_checked) >= 60_000 || !inner.evict.is_empty() {
                    inner.history_checked = now;
                    inner.expired(now, keep_ms)
                } else {
                    Vec::new()
                };
            for id in &dropped {
                inner.jobs.remove(id);
                inner.log_len.remove(id);
                inner.submit_seq.remove(id);
                inner.job_events.remove(id);
                if inner.in_history.remove(id) {
                    inner.history_dead += 1;
                }
            }
            let Inner {
                jobs,
                order,
                secrets,
                secrets_dirty,
                ..
            } = &mut *inner;
            if !dropped.is_empty() {
                order.retain(|id| jobs.contains_key(id));
            }
            let had = secrets.len();
            secrets.retain(|id, _| jobs.get(id).is_some_and(|j| !j.state.is_done()));
            *secrets_dirty |= secrets.len() != had;
            let secrets = match (&self.secret_store, *secrets_dirty) {
                (Ok(_), true) => Some(secrets.clone()),
                _ => None,
            };
            inner.secrets_dirty = false;
            // A finished job is appended to history.jsonl once; the file is
            // written whole only once half its lines are of jobs it no
            // longer keeps (and at the first save, which tidies it up).
            let rewrite =
                inner.history_rewrite || inner.history_dead >= inner.in_history.len().max(1000);
            if rewrite {
                inner.in_history.clear();
                inner.history_dead = 0;
                inner.history_rewrite = false;
            }
            let (mut active, mut done) = (Vec::new(), Vec::new());
            let Inner {
                jobs,
                order,
                in_history,
                ..
            } = &mut *inner;
            for id in order.iter() {
                let j = &jobs[id];
                if !j.state.is_done() {
                    active.push(j.clone());
                } else if !in_history.contains(id) {
                    in_history.insert(id.clone());
                    done.push(j.clone());
                }
            }
            (active, done, rewrite, dropped, secrets)
        };
        // Before jobs.json: a job saved there has its values kept.
        if let (Ok(store), Some(secrets)) = (&self.secret_store, secrets)
            && let Err(e) = store.save(&secrets)
        {
            warn!("cannot keep --secret values for a restart: {e}");
        }
        for id in dropped {
            let _ = std::fs::remove_file(self.log_path(&id));
            let _ = std::fs::remove_file(self.out_path(&id));
        }
        if !self.save_history(&done, rewrite) {
            // They stay in jobs.json until history.jsonl takes them.
            let mut inner = self.lock();
            for j in &done {
                inner.in_history.remove(&j.id);
            }
            inner.history_rewrite = true;
            inner.dirty = true;
            drop(inner);
            jobs.extend(done);
        }
        let tmp = self.state_dir.join("jobs.json.tmp");
        match serde_json::to_vec(&jobs) {
            Ok(bytes) => {
                if write_private(&tmp, &bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, self.state_dir.join("jobs.json"));
                }
            }
            Err(e) => warn!("cannot serialize jobs: {e}"),
        }
    }

    /// Add finished jobs to history.jsonl, or write it with just `jobs`
    /// when `whole`. False if that failed: the file must then be written
    /// whole, since an append may have left half a line.
    fn save_history(&self, jobs: &[Job], whole: bool) -> bool {
        if jobs.is_empty() && !whole {
            return true;
        }
        let path = self.state_dir.join(HISTORY);
        let mut bytes = Vec::new();
        for j in jobs {
            if let Err(e) = serde_json::to_writer(&mut bytes, j) {
                warn!("cannot serialize job {}: {e}", j.id);
                return false;
            }
            bytes.push(b'\n');
        }
        let res = if whole {
            let tmp = self.state_dir.join(format!("{HISTORY}.tmp"));
            write_private(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &path))
        } else {
            private_file()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(&bytes))
        };
        if let Err(e) = &res {
            warn!("cannot save finished jobs in {}: {e}", path.display());
        }
        res.is_ok()
    }

    /// Forget the oldest finished jobs once their logs and `--out` files
    /// take more than `budget` bytes together.
    pub fn sweep_history_bytes(&self, budget: u64) {
        let done: Vec<String> = {
            let inner = self.lock();
            inner
                .order
                .iter()
                .rev()
                .filter(|id| inner.jobs.get(*id).is_some_and(|j| j.state.is_done()))
                .cloned()
                .collect()
        };
        let len = |p: PathBuf| std::fs::metadata(p).map_or(0, |m| m.len());
        let mut total = 0u64;
        let over: Vec<String> = done
            .into_iter()
            .filter(|id| {
                total += len(self.log_path(id)) + len(self.out_path(id));
                total > budget
            })
            .collect();
        if !over.is_empty() {
            let mut inner = self.lock();
            inner.evict.extend(over);
            inner.dirty = true;
        }
    }

    /// Save the running attempts' output offsets (`attempts.json`), so a
    /// daemon that starts after this one picks each job's output up where
    /// this one left it.
    fn persist_attempts(&self) {
        let (seq, bytes) = {
            let mut inner = self.lock();
            if !inner.attempts_dirty || inner.stopped {
                return;
            }
            match Self::serialize_attempts(&mut inner) {
                Some(s) => s,
                None => return,
            }
        };
        self.write_attempts(seq, &bytes);
    }

    /// Save `attempts.json` now, before the caller goes on (rare: when a
    /// command starts or ends, and around an `[lb]` line while it runs).
    fn save_attempts_locked(&self, inner: &mut Inner) {
        if inner.stopped {
            return;
        }
        if let Some((seq, bytes)) = Self::serialize_attempts(inner) {
            self.write_attempts(seq, &bytes);
        }
    }

    fn serialize_attempts(inner: &mut Inner) -> Option<(u64, Vec<u8>)> {
        inner.attempts_dirty = false;
        inner.attempts_seq += 1;
        match serde_json::to_vec(&inner.attempts) {
            Ok(b) => Some((inner.attempts_seq, b)),
            Err(e) => {
                warn!("cannot serialize attempts: {e}");
                None
            }
        }
    }

    fn write_attempts(&self, seq: u64, bytes: &[u8]) {
        let mut saved = self.attempts_io.lock().unwrap_or_else(|e| e.into_inner());
        if *saved > seq {
            return; // a newer copy is already there
        }
        *saved = seq;
        let tmp = self.state_dir.join("attempts.json.tmp");
        if write_private(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, self.state_dir.join("attempts.json"));
        }
    }

    /// Flush job state to disk now (used on shutdown and in tests).
    pub fn flush(&self) {
        {
            let mut inner = self.lock();
            inner.dirty = true;
            inner.attempts_dirty = true;
        }
        self.persist();
    }

    // ---------- restarts ----------

    /// What became of the jobs the last daemon left running.
    pub fn recovery(&self) -> Recovery {
        let inner = self.lock();
        let mut jobs: Vec<RecoveredJob> = inner
            .recovery
            .iter()
            .map(|(id, state)| RecoveredJob {
                id: id.clone(),
                host: inner.jobs.get(id).and_then(|j| j.host.clone()),
                state: *state,
            })
            .collect();
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        Recovery {
            started_ms: self.started_ms,
            jobs,
        }
    }

    /// Note how picking up a job from the last daemon went. Only a job still
    /// waiting to be picked up changes: once found or run again, it stays so.
    fn mark_recovery(&self, id: &str, state: RecoverState) {
        let mut inner = self.lock();
        if let Some(s) = inner.recovery.get_mut(id)
            && matches!(s, RecoverState::Pending | RecoverState::Unreachable)
        {
            *s = state;
        }
    }

    /// Stop for a restart: start nothing new, stop following the running
    /// jobs (they keep running on their hosts), save jobs.json and
    /// attempts.json and stop writing them. The next daemon picks the jobs
    /// up where this one left them. A job still in its setup (cloning,
    /// receiving its snapshot) gets until `SETUP_MARGIN` before the end of
    /// `grace` to finish it and start its command; past that it is left
    /// there and runs again, without using a retry.
    pub async fn shutdown(self: &Arc<Self>, grace: Duration) {
        self.shutdown_as(Shutdown::Restart, grace).await;
    }

    /// `shutdown`, for a restart or for a real stop (see [`Shutdown`]).
    pub async fn shutdown_as(self: &Arc<Self>, how: Shutdown, grace: Duration) {
        let mut events = self.subscribe();
        let running: Vec<String> = {
            let mut inner = self.lock();
            inner.stopping = true;
            inner.stop_jobs = how == Shutdown::Stop;
            // A real stop would kill the job right after its setup.
            inner.setup_deadline = (how == Shutdown::Restart)
                .then(|| Instant::now() + grace.saturating_sub(SETUP_MARGIN));
            for h in &mut inner.hosts {
                // Idle workers delete their dirs and exit.
                h.idle.clear();
            }
            for tx in inner.stops.values() {
                let _ = tx.send(Some(Stop::Detach));
            }
            inner.stops.keys().cloned().collect()
        };
        if !running.is_empty() && how == Shutdown::Restart {
            info!(
                jobs = running.len(),
                "leaving the running jobs running for the next daemon"
            );
        }
        let deadline = Instant::now() + grace;
        loop {
            let left = {
                let inner = self.lock();
                running
                    .iter()
                    .filter(|id| inner.stops.contains_key(*id))
                    .count()
            };
            if left == 0 {
                break;
            }
            let changed = tokio::time::timeout_at(deadline.into(), events.changed()).await;
            if !matches!(changed, Ok(Ok(()))) {
                warn!(jobs = left, "jobs not yet let go of at exit");
                break;
            }
        }
        if how == Shutdown::Stop {
            self.stop_left_running(running, deadline).await;
        }
        self.flush();
        self.lock().stopped = true;
    }

    /// For a real stop: kill each job that `shutdown` left running on its
    /// host and queue it again, without using a retry. A job whose host
    /// doesn't confirm the kill before `deadline` stays `running`, so the
    /// next daemon picks it up as after a restart.
    async fn stop_left_running(self: &Arc<Self>, ids: Vec<String>, deadline: Instant) {
        let targets: Vec<(String, usize)> = {
            let inner = self.lock();
            ids.into_iter()
                .filter_map(|id| {
                    let job = inner.jobs.get(&id)?;
                    if job.state != JobState::Running {
                        return None;
                    }
                    let host = job.host.as_deref()?;
                    let hi = inner.hosts.iter().position(|h| h.cfg.name == host)?;
                    Some((id, hi))
                })
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        info!(jobs = targets.len(), "stopping the running jobs");
        // Each host gets at least a few seconds: the kill itself waits up to
        // 5 s for the job to end.
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(8));
        let mut set = tokio::task::JoinSet::new();
        for (id, hi) in targets {
            let d = self.clone();
            set.spawn(async move {
                let host = d.lock().hosts[hi].cfg.clone();
                let script = script::cancel_script(host.os, &host.base_dir(), &id, false);
                let res = tokio::time::timeout(left, d.ctl_script(hi, &script, left)).await;
                match res {
                    Ok(Ok(o)) if o.stdout.contains("lb-cancel ") => {
                        d.note(&id, &format!("[lb] {} on {}\n", o.stdout.trim(), host.name));
                        d.requeue_stopped(&id);
                    }
                    res => {
                        let why = match res {
                            Ok(Ok(o)) => last_line(o.stderr.trim()).to_string(),
                            Ok(Err(e)) => format!("{e:#}"),
                            Err(_) => "timed out".into(),
                        };
                        let reason = format!(
                            "cannot stop the job on {} ({why}); it keeps running there and the daemon picks it up when it is back",
                            host.name
                        );
                        d.event(&id, &host.name, Lvl::Warn, &reason);
                    }
                }
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// A job a real stop killed: queue it again. The stop was planned, so
    /// the attempt doesn't count against its retries. Its `--secret` values
    /// don't outlive a stop, so a job with any fails instead.
    fn requeue_stopped(&self, id: &str) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        inner.attempts.remove(id);
        inner.attempts_dirty = true;
        let Some(job) = inner.jobs.get_mut(id) else {
            return;
        };
        if job.state != JobState::Running {
            return;
        }
        job.attempts = job.attempts.saturating_sub(1);
        job.exit_code = None;
        let note = if job.spec.secrets.is_empty() {
            job.state = JobState::Queued;
            inner.enqueue(id.to_string());
            "[lb] the daemon was stopped; the job is queued again and runs when the daemon is back\n"
                .to_string()
        } else {
            let why = "the daemon was stopped while the job ran, and --secret values don't outlive a stop (only a restart); submit it again";
            job.state = JobState::Error;
            job.error_kind = Some("secrets_lost".into());
            job.error = Some(why.into());
            job.finished_at = Some(now_ms());
            journal_error(job);
            format!("[lb] {why}\n")
        };
        self.note_locked(inner, id, &note);
        inner.dirty = true;
        inner.notify_job(id);
        drop(guard);
        self.bump();
    }

    /// A job that was running when the last daemon stopped: pick it up on
    /// its host (follow the rest of its output and get its exit code). If
    /// nothing of it is left there, kill what may remain and run it again
    /// (without using a retry, up to `FREE_RESTART_RERUNS` times). While the host can't be reached
    /// the job waits for it, since it may still be running there.
    async fn recover(self: Arc<Self>, id: String) {
        let (hi, host_name, stop_rx) = {
            let mut inner = self.lock();
            let Some(job) = inner.jobs.get(&id) else {
                return;
            };
            let host_name = job.host.clone().unwrap_or_default();
            let attempt = job.attempts;
            let hi = inner.hosts.iter().position(|h| h.cfg.name == host_name);
            let reason = format!(
                "the daemon restarted during attempt {attempt} on {host_name}; picking the job up there"
            );
            self.event_locked(&mut inner, &id, &host_name, Lvl::Info, &reason);
            inner.notify_job(&id);
            let rx = inner.stops.get(&id).map(|tx| tx.subscribe());
            (hi, host_name, rx)
        };
        self.bump();
        let (Some(hi), Some(stop_rx)) = (hi, stop_rx) else {
            let reason = format!(
                "host {host_name:?} is no longer configured; cannot pick the job up or stop it there"
            );
            self.event(&id, &host_name, Lvl::Warn, &reason);
            self.rerun_after_restart(&id, None, false).await;
            return;
        };
        self.reattach(&id, hi, stop_rx, Reattach::Restart).await;
    }

    /// The connection a running attempt was followed on dropped (a Wi-Fi
    /// blip, a laptop that slept, a worker that died): the job most likely
    /// still runs on its host. Mark the host suspect and pick the job up
    /// there again, for up to `reconnect_secs`.
    async fn reconnect(
        self: &Arc<Self>,
        id: &str,
        hi: usize,
        stop_rx: watch::Receiver<Option<Stop>>,
        o: Outcome,
    ) {
        {
            let mut guard = self.lock();
            let inner = &mut *guard;
            let msg = lost_msg(&inner.hosts[hi].cfg.name, &o);
            inner.hosts[hi].lost(&msg);
            if let Some(job) = inner.jobs.get_mut(id) {
                job.reconnecting_since = Some(now_ms());
                inner.dirty = true;
            }
            let reason = format!(
                "{msg}; the job may still be running there: reconnecting for up to {}s (`lb cancel {id}` gives up on it)",
                self.cfg.reconnect_secs
            );
            let host = inner.hosts[hi].cfg.name.clone();
            self.event_locked(inner, id, &host, Lvl::Warn, &reason);
            inner.notify_job(id);
        }
        self.bump();
        let d = self.clone();
        tokio::spawn(async move { d.probe_host(hi).await });
        self.reattach(id, hi, stop_rx, Reattach::Dropped(o)).await;
    }

    /// Follow a running attempt on host `hi` again through the worker's
    /// `attach` op, until it ends. While the host can't be reached, try
    /// again with backoff (up to every `probe_interval_secs`); `lb cancel`
    /// and `--timeout` still end the job meanwhile. After a dropped
    /// connection, give up once the host has been unreachable for
    /// `reconnect_secs` and run the job again (a lost connection).
    async fn reattach(
        self: &Arc<Self>,
        id: &str,
        hi: usize,
        mut stop_rx: watch::Receiver<Option<Stop>>,
        why: Reattach,
    ) {
        let host_name = self.lock().hosts[hi].cfg.name.clone();
        let window = Duration::from_secs(self.cfg.reconnect_secs);
        let max_pause = Duration::from_secs(self.cfg.probe_interval_secs);
        let restart = matches!(why, Reattach::Restart);
        let (mut last, mut give_up_at) = match why {
            // Set once the host can't be reached (`unreachable_grace_secs`).
            Reattach::Restart => (None, None),
            Reattach::Dropped(o) => (Some(o), Some(Instant::now() + window)),
        };
        let mut pause = Duration::from_secs(1).min(max_pause);
        let mut waiting = false;
        loop {
            let (rt, job) = {
                let inner = self.lock();
                let Some(job) = inner.jobs.get(id).cloned() else {
                    return;
                };
                (inner.attempts.get(id).copied(), job)
            };
            let rt = rt.unwrap_or(AttemptRt {
                offset: 0,
                since: now_ms(),
                in_setup: false,
                log_other: None,
                unreachable_since: 0,
            });
            let timeout_at = job.spec.timeout_secs.map(|s| {
                let end = rt.since.saturating_add(s.saturating_mul(1000));
                Instant::now() + Duration::from_millis(end.saturating_sub(now_ms()))
            });
            // A cancel (or the daemon stopping) that came while no worker
            // was watching.
            let pending = *stop_rx.borrow_and_update();
            if let Some(stop) = pending {
                self.give_up_reattach(id, hi, stop, job.spec.timeout_secs);
                return;
            }
            let line = script::attach_line(id, rt.offset, &job.spec.out, crate::outfiles::MAX_OUT);
            let o = match JobLog::open(&self.log_path(id), self.cfg.max_log_mb * 1024 * 1024) {
                Err(e) => Outcome::failed(format!("cannot open log: {e}")),
                Ok(log) => {
                    let (reply, result) = oneshot::channel();
                    self.spawn_worker(
                        hi,
                        Some(Assignment {
                            job_id: id.to_string(),
                            push_line: line.clone(),
                            line,
                            snapshot: None,
                            log,
                            stop_rx: stop_rx.clone(),
                            timeout_secs: job.spec.timeout_secs,
                            timeout_at,
                            offset: rt.offset,
                            reply,
                        }),
                    );
                    result.await.unwrap_or_default()
                }
            };
            if o.gone {
                match last {
                    None => {
                        let reason = format!(
                            "nothing of attempt {} is left on {host_name} to pick up",
                            job.attempts
                        );
                        self.event(id, &host_name, Lvl::Info, &reason);
                        self.rerun_after_restart(id, Some(hi), false).await;
                    }
                    // A lost connection after all: run it again.
                    Some(_) => self.finish_attempt(id, hi, Outcome { ran: true, ..o }),
                }
                return;
            }
            if o.exit.is_some() || o.stop.is_some() {
                // Done, cancelled, timed out, or the daemon is stopping.
                self.finish_attempt(id, hi, o);
                return;
            }
            // The host can't be reached, or the connection dropped again
            // while we followed the job: it may well still be running.
            if o.ran {
                // It followed the job again just now: the window starts again.
                waiting = false;
                pause = Duration::from_secs(1).min(max_pause);
                give_up_at = give_up_at.map(|_| Instant::now() + window);
                if restart {
                    self.host_reached(id);
                }
            }
            if restart {
                // After a restart the window counts from the first failed
                // try, across restarts (`unreachable_since`).
                let until = self.host_unreachable(id);
                give_up_at =
                    Some(Instant::now() + Duration::from_millis(until.saturating_sub(now_ms())));
            }
            if !waiting {
                waiting = true;
                self.mark_recovery(id, RecoverState::Unreachable);
                let why = match last_line(o.stderr.trim()) {
                    "" => format!("exit {}", fmt_code(o.transport_code)),
                    s => s.to_string(),
                };
                let until = match give_up_at {
                    Some(end) => format!(
                        "for up to {}, then it runs again elsewhere",
                        fmt_span(end.saturating_duration_since(Instant::now()).as_secs())
                    ),
                    None => format!("until it answers, at least every {}s", max_pause.as_secs()),
                };
                let reason = format!(
                    "cannot reach {host_name} to pick the job up ({why}); trying again {until} (`lb cancel {id}` gives up on it)"
                );
                self.event(id, &host_name, Lvl::Warn, &reason);
            }
            let until_ms = give_up_at.map(|end| {
                now_ms() + end.saturating_duration_since(Instant::now()).as_millis() as u64
            });
            self.set_reconnecting(id, until_ms);
            last = last.map(|_| o);
            if restart
                && let Some(end) = give_up_at
                && Instant::now() >= end
            {
                let reason = format!(
                    "{host_name} stayed unreachable for {} after the daemon restarted; giving up on attempt {} there",
                    fmt_span(self.cfg.unreachable_grace_secs),
                    job.attempts
                );
                self.event(id, &host_name, Lvl::Warn, &reason);
                self.rerun_after_restart(id, Some(hi), true).await;
                return;
            }
            if let Some(end) = give_up_at
                && Instant::now() >= end
            {
                let reason = format!(
                    "{host_name} stayed unreachable for {}s; giving up on attempt {} there",
                    self.cfg.reconnect_secs, job.attempts
                );
                self.event(id, &host_name, Lvl::Warn, &reason);
                // A lost connection: run it again (if it may), and kill what
                // is left there once the host is back.
                let o = last.take().unwrap_or_default();
                self.finish_attempt(id, hi, Outcome { ran: true, ..o });
                return;
            }
            let wake = give_up_at.map_or(Instant::now() + pause, |end| {
                (Instant::now() + pause).min(end)
            });
            let deadline = tokio::time::sleep_until(
                timeout_at
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 86400))
                    .into(),
            );
            let stop = tokio::select! {
                _ = tokio::time::sleep_until(wake.into()) => None,
                _ = deadline => Some(Stop::Timeout),
                ch = stop_rx.changed() => match ch {
                    Ok(()) => *stop_rx.borrow(),
                    Err(_) => None,
                },
            };
            if let Some(stop) = stop {
                self.give_up_reattach(id, hi, stop, job.spec.timeout_secs);
                return;
            }
            pause = (pause * 2).min(max_pause);
        }
    }

    /// A cancel, `--timeout` or the daemon stopping while the job's host
    /// can't be reached. The job ends (or, when the daemon stops, stays
    /// `running` for the next daemon); what is left of it on the host is
    /// killed once the host is back.
    fn give_up_reattach(self: &Arc<Self>, id: &str, hi: usize, stop: Stop, timeout: Option<u64>) {
        match stop {
            Stop::Timeout => {
                let host = self.lock().hosts[hi].cfg.name.clone();
                let reason = format!("timed out after {}s", timeout.unwrap_or(0));
                self.event(id, &host, Lvl::Warn, &reason);
            }
            Stop::Cancel => self.note(id, "[lb] cancel requested\n"),
            Stop::Detach => {}
        }
        self.finish_attempt(
            id,
            hi,
            Outcome {
                stop: Some(stop),
                ran: true,
                ..Default::default()
            },
        );
    }

    /// Show the job as reconnecting (`lb status`), and when (unix ms) the
    /// daemon gives up on its host.
    fn set_reconnecting(&self, id: &str, until: Option<u64>) {
        {
            let mut guard = self.lock();
            let inner = &mut *guard;
            let Some(job) = inner.jobs.get_mut(id) else {
                return;
            };
            if job.state != JobState::Running {
                return;
            }
            // Recomputed each try; only a real change is news.
            let moved = match (job.reconnecting_until, until) {
                (Some(a), Some(b)) => a.abs_diff(b) > 1000,
                (a, b) => a.is_some() != b.is_some(),
            };
            if job.reconnecting_since.is_some() && !moved {
                return;
            }
            job.reconnecting_since.get_or_insert_with(now_ms);
            job.reconnecting_until = until;
            inner.dirty = true;
            inner.notify_job(id);
        }
        self.bump();
    }

    /// After a restart, `reattach` reached the job's host: its grace for an
    /// unreachable host starts again the next time it can't be reached.
    fn host_reached(&self, id: &str) {
        let mut inner = self.lock();
        if let Some(rt) = inner.attempts.get_mut(id)
            && rt.unreachable_since != 0
        {
            rt.unreachable_since = 0;
            inner.attempts_dirty = true;
        }
    }

    /// After a restart, `reattach` can't reach the job's host: note since
    /// when, and return when (unix ms) it gives up on the host.
    fn host_unreachable(&self, id: &str) -> u64 {
        let now = now_ms();
        let mut guard = self.lock();
        let inner = &mut *guard;
        let since = match inner.attempts.get_mut(id) {
            Some(rt) if rt.unreachable_since == 0 => {
                rt.unreachable_since = now;
                inner.attempts_dirty = true;
                now
            }
            Some(rt) => rt.unreachable_since,
            None => now,
        };
        since.saturating_add(self.cfg.unreachable_grace_secs.saturating_mul(1000))
    }

    /// A worker reached the job's host again.
    fn reconnected(&self, id: &str) {
        {
            let mut guard = self.lock();
            let inner = &mut *guard;
            let Some(job) = inner.jobs.get_mut(id) else {
                return;
            };
            job.reconnecting_until = None;
            if job.reconnecting_since.take().is_none() {
                return;
            }
            inner.dirty = true;
            inner.notify_job(id);
        }
        self.bump();
    }

    /// Kill what is left of an attempt on host `hi` in the background, now
    /// or once the host answers, and delete its files there. The job can't
    /// go back to that host until then. Saved in left_behind.json, so a
    /// daemon that stops first leaves it to the next one.
    fn cleanup_later(self: &Arc<Self>, hi: usize, id: &str) {
        let key = (id.to_string(), hi);
        {
            let mut inner = self.lock();
            if !inner.cleanups.insert(key.clone()) {
                return; // one is already on its way
            }
            save_cleanups(&self.state_dir, &inner);
        }
        self.spawn_cleanup(key);
    }

    fn spawn_cleanup(self: &Arc<Self>, key: (String, usize)) {
        let d = self.clone();
        tokio::spawn(async move {
            if d.stop_left_behind(&key.0, key.1).await {
                let mut inner = d.lock();
                inner.cleanups.remove(&key);
                save_cleanups(&d.state_dir, &inner);
                drop(inner);
                d.wake.notify_one();
            }
        });
    }

    /// Kill what is left of a job's attempt on a host and delete its run
    /// files and work dir (and its cancel flag), retrying while the host
    /// can't be reached. Returns false if the daemon stops first.
    async fn stop_left_behind(&self, id: &str, hi: usize) -> bool {
        let host = self.lock().hosts[hi].cfg.clone();
        let script = script::discard_script(host.os, &host.base_dir(), id);
        let mut waiting = false;
        loop {
            let res = self.ctl_script(hi, &script, Duration::from_secs(30)).await;
            match res {
                Ok(o) if o.stdout.contains("lb-discard-done") => {
                    let kill = o
                        .stdout
                        .lines()
                        .find(|l| l.starts_with("lb-cancel "))
                        .unwrap_or("lb-cancel done");
                    let line = format!(
                        "[lb] {kill} on {}; deleted the attempt's files there\n",
                        host.name
                    );
                    self.note_if_known(id, &line);
                    return true;
                }
                res => {
                    if !waiting {
                        waiting = true;
                        let why = match res {
                            Ok(o) => last_line(o.stderr.trim()).to_string(),
                            Err(e) => format!("{e:#}"),
                        };
                        let reason = format!(
                            "cannot reach {} to stop what is left of the job ({why}); retrying",
                            host.name
                        );
                        let attempt = self.lock().jobs.get(id).map_or(0, |j| j.attempts);
                        journal(Lvl::Warn, id, &host.name, attempt, &reason);
                        self.note_if_known(id, &format!("[lb] {reason}\n"));
                    }
                    if self.lock().stopping {
                        return false;
                    }
                    tokio::time::sleep(Duration::from_secs(self.cfg.probe_interval_secs)).await;
                    if self.lock().stopping {
                        return false;
                    }
                }
            }
        }
    }

    /// `note`, unless the job is gone from the daemon (no log to write to).
    fn note_if_known(&self, id: &str, text: &str) {
        if self.lock().jobs.contains_key(id) {
            self.note(id, text);
        }
    }

    /// A job the daemon could not pick up after a restart: stop whatever is
    /// left of its attempt on host `hi` (if it is still configured), free its
    /// room there, and queue it again, unless it has no retries left or
    /// lost its `--secret` values, or was cancelled meanwhile. The first
    /// `FREE_RESTART_RERUNS` such reruns of a job don't use a retry.
    ///
    /// `unreachable`: host `hi` stayed out of reach for `unreachable_grace_secs`.
    /// The attempt may still run there, so it is killed once the host is back
    /// (`cleanup_later`), and this rerun uses a retry, like a lost connection.
    async fn rerun_after_restart(self: &Arc<Self>, id: &str, hi: Option<usize>, unreachable: bool) {
        if let Some(hi) = hi.filter(|_| !unreachable) {
            // The host answered just now; a failure here leaves at most a
            // stray process, which the attempt's own end would kill anyway.
            let host = self.lock().hosts[hi].cfg.clone();
            let script = script::cancel_script(host.os, &host.base_dir(), id, false);
            match self.ctl_script(hi, &script, Duration::from_secs(30)).await {
                Ok(o) if o.stdout.contains("lb-cancel ") => {
                    self.note(id, &format!("[lb] {} on {}\n", o.stdout.trim(), host.name));
                }
                Ok(o) => {
                    let why = last_line(o.stderr.trim());
                    let reason = format!("cleanup on {} failed: {why}", host.name);
                    self.event(id, &host.name, Lvl::Warn, &reason);
                }
                Err(e) => {
                    let reason = format!("cleanup on {} failed: {e:#}", host.name);
                    self.event(id, &host.name, Lvl::Warn, &reason);
                }
            }
        }
        let mut guard = self.lock();
        let inner = &mut *guard;
        if inner.stopping {
            return; // still `running` in jobs.json: the next daemon tries again
        }
        inner.interrupted.retain(|i| i != id);
        inner.stops.remove(id);
        let in_setup = inner.attempts.remove(id).is_some_and(|rt| rt.in_setup);
        inner.attempts_dirty = true;
        let Some(job) = inner.jobs.get_mut(id) else {
            return;
        };
        job.reconnecting_since = None;
        job.reconnecting_until = None;
        if in_setup {
            // Its command never ran; this attempt doesn't count.
            job.attempts = job.attempts.saturating_sub(1);
        }
        let attempt = job.attempts;
        if let Some(hi) = hi {
            inner.hosts[hi].release(job);
        }
        let left_on = hi
            .filter(|_| unreachable)
            .map(|hi| inner.hosts[hi].cfg.name.clone());
        let job = inner.jobs.get_mut(id).expect("present");
        if job.state != JobState::Running {
            set_recovery(inner, id, RecoverState::Lost);
            drop(guard);
            if let Some(hi) = hi.filter(|_| unreachable) {
                self.cleanup_later(hi, id);
            }
            return; // cancelled meanwhile
        }
        // The job didn't fail; the daemon just wasn't there to see what
        // happened to it. Up to FREE_RESTART_RERUNS such reruns don't use a
        // retry (one in setup never counted). Giving up on an unreachable
        // host is different: the attempt may well still be running there.
        let free = !in_setup && left_on.is_none() && job.restart_reruns < FREE_RESTART_RERUNS;
        if free {
            job.restart_reruns += 1;
        }
        let kept = inner.secrets.contains_key(id);
        let grace = fmt_span(self.cfg.unreachable_grace_secs);
        let blocker = restart_blocker(job, kept, &self.secrets_lost, self.cfg.max_retries).map(
            |(kind, why)| match &left_on {
                Some(host) if kind == "daemon_restart" => (
                    "host_unreachable",
                    format!(
                        "{host} could not be reached for {grace} after the daemon restarted, and the job has no retries left; what is left of attempt {attempt} there is stopped once {host} is back"
                    ),
                ),
                _ => (kind, why),
            },
        );
        let (reason, lvl, state) = match blocker {
            None => {
                job.state = JobState::Queued;
                let reruns = job.restart_reruns;
                inner.enqueue(id.to_string());
                let reason = if let Some(host) = &left_on {
                    format!(
                        "requeued, using a retry; what is left of attempt {attempt} on {host} is stopped once {host} is back, and the job doesn't run there before that"
                    )
                } else if in_setup {
                    "requeued after the daemon restart".to_string()
                } else if free {
                    format!(
                        "requeued after the daemon restart; this rerun doesn't use one of the job's retries ({reruns} of {FREE_RESTART_RERUNS})"
                    )
                } else {
                    format!(
                        "requeued after the daemon restart; the job already ran again {FREE_RESTART_RERUNS} times after restarts, so this rerun uses a retry"
                    )
                };
                let lvl = if left_on.is_some() || (!free && !in_setup) {
                    Lvl::Warn
                } else {
                    Lvl::Info
                };
                (reason, Some(lvl), RecoverState::Rerun)
            }
            Some((kind, why)) => {
                if free {
                    job.restart_reruns -= 1; // it doesn't run again
                }
                job.state = JobState::Error;
                job.error_kind = Some(kind.into());
                job.error = Some(why.clone());
                job.finished_at = Some(now_ms());
                journal_error(job);
                (why, None, RecoverState::Lost)
            }
        };
        set_recovery(inner, id, state);
        match lvl {
            // Its host is the one the job last ran on, if any.
            Some(lvl) => {
                let host = hi.map(|hi| inner.hosts[hi].cfg.name.clone());
                let host = host.as_deref().unwrap_or("-");
                self.event_locked(inner, id, host, lvl, &reason);
            }
            None => self.note_locked(inner, id, &format!("[lb] {reason}\n")),
        }
        inner.dirty = true;
        inner.notify_job(id);
        drop(guard);
        self.bump();
        if let Some(hi) = hi.filter(|_| unreachable) {
            self.cleanup_later(hi, id);
        }
        self.wake.notify_one();
    }
}

/// Total size of the files under `dir`.
fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            _ => e.metadata().map(|m| m.len()).unwrap_or(0),
        })
        .sum()
}

/// Repack the snapshot store, dropping objects no snapshot ref reaches. The
/// caller holds `snapshot_lock`: with `--prune=now`, a pack being indexed
/// would go too.
fn gc_snapshot_store(store: &Path) -> SnapshotGc {
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(store)
        // Refs stay files: lb looks for each snapshot's ref by its path.
        .args(["-c", "gc.packRefs=false", "gc", "--prune=now", "-q"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    SnapshotGc {
        pending: false,
        last: Some(Instant::now()),
    }
}

/// A span of seconds for people: `45s`, `30m`, `1h30m`, `2d3h`.
fn fmt_span(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) if s == 0 => format!("{m}m"),
        (0, 0, _) => format!("{m}m{s}s"),
        (0, _, 0) => format!("{h}h"),
        (0, _, _) => format!("{h}h{m}m"),
        (_, 0, _) => format!("{d}d"),
        _ => format!("{d}d{h}h"),
    }
}

/// Set how picking up `id` went, for a job the last daemon left running.
fn set_recovery(inner: &mut Inner, id: &str, state: RecoverState) {
    if let Some(s) = inner.recovery.get_mut(id) {
        *s = state;
    }
}

// ---------- private state ----------
//
// jobs.json holds every job's spec (its --env values too) and the logs hold
// job output, so nothing in state_dir is for other local users.

/// Options for a file only its owner can read (mode 600 when created).
fn private_file() -> std::fs::OpenOptions {
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Replace `path` with `bytes`, mode 600 even if the file was already there.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    set_mode(path, 0o600);
    f.write_all(bytes)
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

/// The state dir's own entries: (path, is_dir). Log files included.
fn state_entries(state_dir: &Path) -> Vec<(PathBuf, bool)> {
    let mut out = vec![(state_dir.to_path_buf(), true)];
    for d in ["logs", "mux", "snapshots", "out"] {
        out.push((state_dir.join(d), true));
    }
    for f in [
        "jobs.json",
        "jobs.json.tmp",
        HISTORY,
        "history.jsonl.tmp",
        "drained.json",
        "drained.json.tmp",
        "left_behind.json",
        "left_behind.json.tmp",
    ] {
        out.push((state_dir.join(f), false));
    }
    if let Ok(rd) = std::fs::read_dir(state_dir.join("logs")) {
        for e in rd.flatten() {
            out.push((e.path(), false));
        }
    }
    out.retain(|(p, _)| {
        p.symlink_metadata()
            .is_ok_and(|m| !m.file_type().is_symlink())
    });
    out
}

/// Take group and other access off the state dir and everything lb keeps
/// in it (state left by older versions was created with the umask).
fn make_state_private(state_dir: &Path) {
    let home = crate::config::home_dir();
    for (p, is_dir) in state_entries(state_dir) {
        // A state_dir of ~ keeps the home directory's own mode.
        if p != home {
            set_mode(&p, if is_dir { 0o700 } else { 0o600 });
        }
    }
}

/// Paths in the state dir that other local users can get at, for `lb doctor`.
pub fn exposed_state_paths(state_dir: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        state_entries(state_dir)
            .into_iter()
            .filter(|(p, _)| {
                std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
            })
            .map(|(p, _)| p)
            .collect()
    }
    #[cfg(not(unix))]
    {
        let _ = state_dir;
        Vec::new()
    }
}

/// Whether a job whose attempt was cut short (lost connection, daemon
/// restart) may run again. Every attempt counts against its retries, so a
/// job that keeps killing the daemon can't loop forever.
/// Whether a job may run again after `job.attempts` attempts. Reruns after
/// daemon restarts (`restart_reruns`) don't count against its retries.
fn may_retry(job: &Job, default_retries: u32) -> bool {
    job.attempts.saturating_sub(job.restart_reruns) <= job.spec.retries.unwrap_or(default_retries)
}

/// Why a job interrupted by a daemon restart can't run again, if it can't:
/// `(error_kind, error)`.
fn restart_blocker(
    job: &Job,
    secrets_kept: bool,
    secrets_lost: &str,
    default_retries: u32,
) -> Option<(&'static str, String)> {
    if !job.spec.secrets.is_empty() && !secrets_kept {
        // Its --secret values were never written down.
        return Some(("secrets_lost", secrets_lost.into()));
    }
    if !may_retry(job, default_retries) {
        return Some((
            "daemon_restart",
            if job.restart_reruns >= FREE_RESTART_RERUNS {
                format!(
                    "the daemon restarted during attempt {} and the job has no retries left (it already ran again {FREE_RESTART_RERUNS} times after restarts without using one)",
                    job.attempts
                )
            } else {
                format!(
                    "the daemon restarted during attempt {} and the job has no retries left",
                    job.attempts
                )
            },
        ));
    }
    None
}

struct LimitedBufFile {
    file: std::io::BufWriter<std::fs::File>,
    bytes: u64,
    limit_hit: bool,
}

impl Write for LimitedBufFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len() as u64);
        if self.bytes > crate::outfiles::MAX_OUT {
            self.limit_hit = true;
            return Err(std::io::Error::other(format!(
                "over the limit of {} bytes; nothing kept",
                crate::outfiles::MAX_OUT
            )));
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

enum OutSink {
    Raw(LimitedBufFile),
    Gzip(Box<flate2::write::GzDecoder<LimitedBufFile>>),
}

/// `--out` files arriving as base64 lines (raw or gzipped tar); written to
/// `<path>.part` and moved to `path` when complete.
struct OutRecv {
    path: PathBuf,
    sink: Option<OutSink>,
    decode_buf: Vec<u8>,
    error: Option<String>,
}

impl OutRecv {
    fn part(path: &Path) -> PathBuf {
        path.with_extension("tar.part")
    }

    fn new(path: PathBuf, gzip: bool) -> OutRecv {
        let (sink, error) = match std::fs::File::create(Self::part(&path)) {
            Ok(f) => {
                let lim = LimitedBufFile {
                    file: std::io::BufWriter::with_capacity(256 * 1024, f),
                    bytes: 0,
                    limit_hit: false,
                };
                let s = if gzip {
                    OutSink::Gzip(Box::new(flate2::write::GzDecoder::new(lim)))
                } else {
                    OutSink::Raw(lim)
                };
                (Some(s), None)
            }
            Err(e) => (None, Some(format!("cannot store files: {e}"))),
        };
        OutRecv {
            path,
            sink,
            decode_buf: Vec::with_capacity(crate::script::OUT_LINE),
            error,
        }
    }

    fn add(&mut self, line: &str) {
        use base64::Engine;
        if self.error.is_some() {
            return;
        }
        self.decode_buf.clear();
        let res = base64::engine::general_purpose::STANDARD
            .decode_vec(line.trim(), &mut self.decode_buf)
            .map_err(|e| format!("damaged data: {e}"))
            .and_then(|()| match self.sink.as_mut() {
                Some(OutSink::Raw(w)) => w.write_all(&self.decode_buf).map_err(|e| {
                    if w.limit_hit {
                        e.to_string()
                    } else {
                        format!("cannot store files: {e}")
                    }
                }),
                Some(OutSink::Gzip(gz)) => gz.write_all(&self.decode_buf).map_err(|e| {
                    if gz.get_ref().limit_hit {
                        e.to_string()
                    } else {
                        format!("damaged gzip data: {e}")
                    }
                }),
                None => Ok(()),
            });
        if let Err(e) = res {
            self.error = Some(e);
            self.sink = None;
        }
    }

    /// Keep the archive if tar exited 0 and every line arrived intact.
    fn finish(mut self, tar_rc: i32) -> Result<u64, String> {
        let part = Self::part(&self.path);
        let kept = match (self.error.take(), self.sink.take()) {
            (Some(e), _) => Err(e),
            (None, _) if tar_rc != 0 => {
                Err(format!("tar failed (exit {tar_rc}); see the lines above"))
            }
            (None, Some(sink)) => {
                let flushed = match sink {
                    OutSink::Raw(mut w) => w
                        .flush()
                        .map(|()| w.bytes)
                        .map_err(|e| format!("cannot store files: {e}")),
                    OutSink::Gzip(gz) => gz
                        .finish()
                        .and_then(|mut w| w.flush().map(|()| w.bytes))
                        .map_err(|e| format!("damaged gzip data: {e}")),
                };
                flushed.and_then(|bytes| {
                    std::fs::rename(&part, &self.path)
                        .map(|()| bytes)
                        .map_err(|e| format!("cannot store files: {e}"))
                })
            }
            (None, None) => Err("cannot store files".into()),
        };
        if kept.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        kept
    }
}

/// Send raw bytes to a worker that reads them with `head -c`: its length line,
/// then the data as base64 lines (see `script::data_lines`).
async fn send_bytes(sess: &mut Session, data: &[u8]) -> std::io::Result<()> {
    let len = data.len() as u64;
    sess.send(&format!("{}\n", script::data_len(len))).await?;
    let chunk_size = 48 * script::DATA_LINE;
    for chunk in data.chunks(chunk_size) {
        sess.send(&script::data_lines(chunk)).await?;
    }
    Ok(())
}

/// Send a file to a worker that reads it with `head -c`: its length line,
/// then the data as base64 lines (see `script::data_lines`).
async fn send_data(sess: &mut Session, path: &Path) -> std::io::Result<()> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        // Gone (swept or never uploaded): "no data" fails the job's setup.
        Err(_) => return sess.send("0\n").await,
    };
    let len = f.metadata()?.len();
    sess.send(&format!("{}\n", script::data_len(len))).await?;
    let mut buf = vec![0u8; 48 * script::DATA_LINE];
    let mut left = len;
    while left > 0 {
        let want = buf.len().min(left as usize);
        f.read_exact(&mut buf[..want])?;
        sess.send(&script::data_lines(&buf[..want])).await?;
        left -= want as u64;
    }
    Ok(())
}

/// Read the jobs in `jobs.json` (a JSON array of `Job`). A job this version
/// can't read (say one saved by a newer version, after a downgrade) is
/// skipped rather than stopping the daemon from starting, and the file as it
/// was is kept next to it as `jobs.json.unreadable-<ms>`, since the next save
/// would otherwise drop those jobs for good.
fn read_jobs(state_dir: &Path) -> Vec<Job> {
    let path = state_dir.join("jobs.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let (jobs, bad) = match serde_json::from_slice::<Vec<serde_json::Value>>(&bytes) {
        Ok(items) => {
            let n = items.len();
            let jobs: Vec<Job> = items
                .into_iter()
                .filter_map(|v| match serde_json::from_value::<Job>(v) {
                    Ok(j) => Some(j),
                    Err(e) => {
                        warn!("skipping a job in jobs.json that this version can't read: {e}");
                        None
                    }
                })
                .collect();
            let bad = n - jobs.len();
            (jobs, bad)
        }
        Err(e) => {
            warn!("jobs.json is unreadable ({e}); starting with no job history");
            (Vec::new(), 1)
        }
    };
    if bad > 0 {
        let keep = state_dir.join(format!("jobs.json.unreadable-{}", now_ms()));
        match write_private(&keep, &bytes) {
            Ok(()) => warn!("kept the original jobs.json as {}", keep.display()),
            Err(e) => warn!("cannot keep a copy of jobs.json at {}: {e}", keep.display()),
        }
    }
    jobs
}

/// Read the finished jobs in history.jsonl, one per line; of a job saved
/// twice, the later line counts. A line this version can't read is skipped
/// and the file as it was is kept as `history.jsonl.unreadable-<ms>`, as
/// with jobs.json, unless it is only a last line a crash cut short.
fn read_history(state_dir: &Path) -> Vec<Job> {
    let Ok(bytes) = std::fs::read(state_dir.join(HISTORY)) else {
        return Vec::new();
    };
    let mut jobs: Vec<Job> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut bad = 0;
    let lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    for (i, line) in lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Job>(line) {
            Ok(j) => match at.get(&j.id) {
                Some(&k) => jobs[k] = j,
                None => {
                    at.insert(j.id.clone(), jobs.len());
                    jobs.push(j);
                }
            },
            // The last line has no newline only if its write was cut short.
            Err(_) if i == lines.len() - 1 => {}
            Err(e) => {
                warn!("skipping a job in {HISTORY} that this version can't read: {e}");
                bad += 1;
            }
        }
    }
    if bad > 0 {
        let keep = state_dir.join(format!("{HISTORY}.unreadable-{}", now_ms()));
        match write_private(&keep, &bytes) {
            Ok(()) => warn!("kept the original {HISTORY} as {}", keep.display()),
            Err(e) => warn!("cannot keep a copy of {HISTORY} at {}: {e}", keep.display()),
        }
    }
    jobs
}

/// Hosts `lb drain` drained, from drained.json: a JSON list of host names.
/// A missing or unreadable file means none; names not in the config are
/// dropped (and left out the next time the file is written).
fn load_drained(state_dir: &Path, cfg: &Config) -> BTreeSet<String> {
    let Ok(bytes) = std::fs::read(state_dir.join("drained.json")) else {
        return BTreeSet::new();
    };
    let Ok(names) = serde_json::from_slice::<Vec<String>>(&bytes) else {
        warn!("ignoring unreadable drained.json");
        return BTreeSet::new();
    };
    names
        .into_iter()
        .filter(|n| {
            let known = cfg.hosts.iter().any(|h| &h.name == n);
            if !known {
                warn!("drained.json names {n}, which is not in the config: ignored");
            }
            known
        })
        .collect()
}

/// Pending cleanups from left_behind.json: a JSON list of `[host, job id]`.
/// Hosts no longer in the config are dropped (nothing can reach them).
fn load_cleanups(state_dir: &Path, cfg: &Config) -> BTreeSet<(String, usize)> {
    let Ok(bytes) = std::fs::read(state_dir.join("left_behind.json")) else {
        return BTreeSet::new();
    };
    let Ok(pairs) = serde_json::from_slice::<Vec<(String, String)>>(&bytes) else {
        warn!("ignoring unreadable left_behind.json");
        return BTreeSet::new();
    };
    pairs
        .into_iter()
        .filter_map(|(host, id)| {
            let hi = cfg.hosts.iter().position(|h| h.name == host);
            if hi.is_none() {
                warn!("job {id} left an attempt on {host}, which is not in the config any more: nothing can stop it there");
            }
            Some((id, hi?))
        })
        .collect()
}

/// Save the pending cleanups (see `load_cleanups`): a temp file, renamed.
fn save_cleanups(state_dir: &Path, inner: &Inner) {
    let pairs: Vec<(&str, &str)> = inner
        .cleanups
        .iter()
        .map(|(id, hi)| (inner.hosts[*hi].cfg.name.as_str(), id.as_str()))
        .collect();
    let res = serde_json::to_vec(&pairs)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            let tmp = state_dir.join("left_behind.json.tmp");
            write_private(&tmp, &bytes)?;
            std::fs::rename(&tmp, state_dir.join("left_behind.json"))
        });
    if let Err(e) = res {
        warn!("cannot save left_behind.json: {e}");
    }
}

/// Save the drained hosts the way jobs.json is saved: a temp file, renamed.
fn save_drained(state_dir: &Path, drained: &BTreeSet<String>) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(drained).map_err(std::io::Error::other)?;
    let tmp = state_dir.join("drained.json.tmp");
    write_private(&tmp, &bytes)?;
    std::fs::rename(&tmp, state_dir.join("drained.json"))
}

/// Read history.jsonl and jobs.json. `kept` are the `--secret` values the
/// secret store kept from the last daemon; `secrets_lost` is the error for a
/// job they lack.
fn load_jobs(state_dir: &Path, inner: &mut Inner, mut kept: Secrets, secrets_lost: &str) {
    let mut all = read_history(state_dir);
    let finished: std::collections::HashSet<String> = all.iter().map(|j| j.id.clone()).collect();
    // A job in both was saved in jobs.json before it finished.
    all.extend(
        read_jobs(state_dir)
            .into_iter()
            .filter(|j| !finished.contains(&j.id)),
    );
    all.sort_by_key(|j| j.submitted_at);
    // The first save writes history.jsonl whole: without the jobs that
    // expired meanwhile, a line cut short or a job saved twice.
    inner.history_rewrite = true;
    inner.dirty = true;
    for mut job in all {
        let mut queue_it = false;
        if !job.spec.secrets.is_empty() && !job.state.is_done() {
            match kept.remove(&job.id) {
                Some(values) if values.keys().eq(job.spec.secrets.0.keys()) => {
                    inner.secrets.insert(job.id.clone(), values);
                }
                _ => {}
            }
        }
        match job.state {
            JobState::Queued
                if !job.spec.secrets.is_empty() && !inner.secrets.contains_key(&job.id) =>
            {
                // Its --secret values weren't kept, so it can't run.
                job.state = JobState::Error;
                job.error_kind = Some("secrets_lost".into());
                job.error = Some(secrets_lost.into());
                job.finished_at = Some(now_ms());
                journal_error(&job);
            }
            JobState::Queued => queue_it = true,
            JobState::Running => {
                // Its attempt may still be running on its host: `recover`
                // picks it up there, or else runs the job again.
                inner.interrupted.push(job.id.clone());
            }
            _ => {}
        }
        let id = job.id.clone();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.submit_seq.insert(id.clone(), seq);
        inner.order.push(id.clone());
        inner.jobs.insert(id.clone(), job);
        if queue_it {
            inner.enqueue(id);
        }
    }
}

/// How many bytes of its command's output an attempt's log at `log` holds.
/// `rt.offset` is saved every 2 s, so after a crash (no clean stop) it can be
/// behind; while the command ran, the log held `rt.log_other` bytes that are
/// not its output and then only output, which gives the exact count. That
/// holds unless the log filled up: then output went to the tail file, which
/// exists from the moment the log stops growing with it.
fn output_in_log(rt: &AttemptRt, log: &Path) -> u64 {
    let Some(other) = rt.log_other else {
        return rt.offset;
    };
    if crate::joblog::tail_path(log).exists() {
        return rt.offset;
    }
    match std::fs::metadata(log).map(|m| m.len().checked_sub(other)) {
        // Never behind what was saved: that would show output twice.
        Ok(Some(n)) if n >= rt.offset => n,
        _ => rt.offset,
    }
}

/// Read `attempts.json` for the jobs an earlier daemon left running, and
/// hold their room on their hosts (they are still running there) until
/// `recover` is done with them.
fn load_attempts(state_dir: &Path, inner: &mut Inner) {
    let saved: HashMap<String, AttemptRt> = std::fs::read(state_dir.join("attempts.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let now = Instant::now();
    for id in inner.interrupted.clone() {
        let mut rt = saved.get(&id).copied().unwrap_or(AttemptRt {
            offset: 0,
            since: now_ms(),
            in_setup: false,
            log_other: None,
            unreachable_since: 0,
        });
        let log = state_dir.join("logs").join(format!("{id}.log"));
        rt.offset = output_in_log(&rt, &log);
        rt.log_other = None;
        inner.attempts.insert(id.clone(), rt);
        inner.stops.insert(id.clone(), watch::channel(None).0);
        let job = &inner.jobs[&id];
        let s = &job.spec;
        let (cpus, mem_mb, share, gpu_mem_mb) =
            (s.cpus(), s.mem_mb(), s.gpu_share_milli(), s.gpu_mem_mb());
        let vendor = job.gpu_vendor.unwrap_or_default();
        let gpus: Vec<GpuKey> = job.gpu_ids.iter().map(|&i| (vendor, i)).collect();
        let Some(h) = inner
            .hosts
            .iter_mut()
            .find(|h| Some(&h.cfg.name) == job.host.as_ref())
        else {
            continue;
        };
        h.used += cpus;
        h.running += 1;
        match (share, gpus.first()) {
            (Some(milli), Some(&key)) => h.gpu_shares.push(GpuShare {
                job: id.clone(),
                key,
                milli,
                mem_mb: gpu_mem_mb,
                since: now,
            }),
            _ => h.gpus_held.extend(&gpus),
        }
        if mem_mb > 0 {
            h.mem_holds.push(MemHold {
                job: id.clone(),
                mb: mem_mb,
                since: now,
            });
        }
    }
    inner.attempts_dirty = true;
}

/// The variables that hand a job its GPUs.
fn gpu_env(vendor: GpuVendor, ids: &[u32]) -> Vec<(String, String)> {
    let ids: Vec<String> = ids.iter().map(u32::to_string).collect();
    let ids = ids.join(",");
    let mut env = Vec::new();
    match vendor {
        GpuVendor::Nvidia | GpuVendor::Unknown => {
            // nvidia-smi numbers GPUs in PCI bus order; make CUDA agree.
            env.push(("CUDA_DEVICE_ORDER".to_string(), "PCI_BUS_ID".to_string()));
            env.push(("CUDA_VISIBLE_DEVICES".to_string(), ids.clone()));
        }
        // The ROCm runtime under HIP, OpenCL and PyTorch reads this. Not
        // HIP_VISIBLE_DEVICES as well: it filters again, after ROCR has
        // renumbered the GPUs it left visible from 0.
        GpuVendor::Amd => env.push(("ROCR_VISIBLE_DEVICES".to_string(), ids.clone())),
    }
    env.push(("LB_GPUS".to_string(), ids));
    env.push(("LB_GPU_VENDOR".to_string(), vendor.as_str().to_string()));
    env
}

/// The extra variables of a job that shares its GPU. JAX and TensorFlow
/// grab most of a GPU's memory at start by default, which would starve the
/// jobs next to it; these make them allocate as they go. The job's own
/// `--env` comes later and wins.
fn shared_gpu_env(milli: u32, gpu_mem_mb: u64) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "LB_GPU_SHARE".to_string(),
            format!("{}", milli as f64 / scheduler::WHOLE_GPU as f64),
        ),
        (
            "XLA_PYTHON_CLIENT_PREALLOCATE".to_string(),
            "false".to_string(),
        ),
        ("TF_FORCE_GPU_ALLOW_GROWTH".to_string(), "true".to_string()),
    ];
    if gpu_mem_mb > 0 {
        env.push(("LB_GPU_MEM_MB".to_string(), gpu_mem_mb.to_string()));
    }
    env
}

fn validate_spec(spec: &JobSpec) -> Result<(), ApiErr> {
    if spec.command.trim().is_empty() {
        return Err(ApiErr::bad("command is empty"));
    }
    if spec.cpus == Some(0) {
        return Err(ApiErr::bad("cpus must be at least 1"));
    }
    for t in &spec.requires {
        if !is_safe_name(t) {
            return Err(ApiErr::bad(format!("tag {t:?} is not valid")));
        }
    }
    for k in spec.env.keys() {
        if !is_env_name(k) {
            return Err(ApiErr::bad(format!("env name {k:?} is not valid")));
        }
    }
    for (k, v) in &spec.secrets.0 {
        if !is_env_name(k) {
            return Err(ApiErr::bad(format!("secret name {k:?} is not valid")));
        }
        if spec.env.contains_key(k) {
            return Err(ApiErr::bad(format!("{k} is both an env and a secret")));
        }
        if v == SECRET_MASK {
            return Err(ApiErr::bad(format!(
                "secret {k} has the masked value {SECRET_MASK}; pass the real value"
            )));
        }
    }
    if let (Some(s), Some(n)) = (spec.shard, spec.shards)
        && s >= n
    {
        return Err(ApiErr::bad("shard must be below shards"));
    }
    if let Some(k) = &spec.cache_key
        && !is_safe_name(k)
    {
        return Err(ApiErr::bad(format!(
            "cache key {k:?} must use only [A-Za-z0-9_.-] and not start with '.'"
        )));
    }
    if spec.shards == Some(0) {
        return Err(ApiErr::bad("shards must be at least 1"));
    }
    if spec.out.len() > 64 {
        return Err(ApiErr::bad("at most 64 --out globs"));
    }
    for g in &spec.out {
        if !is_relative_path(g) {
            return Err(ApiErr::bad(format!(
                "--out {g:?} must be a relative path or glob without '..'"
            )));
        }
    }
    if spec.snapshot.is_some() && spec.repo.is_some() {
        return Err(ApiErr::bad("a job takes a repo or a snapshot, not both"));
    }
    if let Some(dir) = &spec.cwd
        && !is_relative_path(dir)
    {
        return Err(ApiErr::bad(format!(
            "cwd {dir:?} must be a relative path without '..'"
        )));
    }
    if let Some(g) = spec.gpus
        && !(g.is_finite() && g >= 0.0 && (g < 1.0 || g.fract() == 0.0) && g <= 1024.0)
    {
        return Err(ApiErr::bad(format!(
            "gpus {g} must be a whole number of GPUs, or a share of one below 1 (e.g. 0.5)"
        )));
    }
    if let Some(g) = spec.gpus
        && g > 0.0
        && g < 0.001
    {
        return Err(ApiErr::bad("a GPU share must be at least 0.001"));
    }
    Ok(())
}

fn is_env_name(k: &str) -> bool {
    !k.is_empty()
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A relative path that stays inside its base: no leading `/`, no `..`, no
/// backslashes or drive letters.
pub fn is_relative_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains(['\\', ':', '\0', '\n'])
        && p.split('/').all(|c| c != "..")
}

/// How loud a job event is in the daemon's journal.
#[derive(Clone, Copy)]
enum Lvl {
    Info,
    Warn,
}

/// One line in the daemon's journal about a job. Only for the unusual (not
/// each start or success), so a busy daemon's journal stays readable.
fn journal(lvl: Lvl, id: &str, host: &str, attempt: u32, reason: &str) {
    match lvl {
        Lvl::Info => info!(job = %id, host = %host, attempt, reason, "job event"),
        Lvl::Warn => warn!(job = %id, host = %host, attempt, reason, "job event"),
    }
}

/// A job just ended in `error`: say so in the journal, with why.
fn journal_error(job: &Job) {
    warn!(
        job = %job.id,
        host = %job.host.as_deref().unwrap_or("-"),
        attempt = job.attempts,
        kind = job.error_kind.as_deref().unwrap_or(""),
        reason = job.error.as_deref().unwrap_or(""),
        "job ended in error"
    );
}

/// What the daemon says when it loses the connection an attempt ran on.
fn lost_msg(host: &str, o: &Outcome) -> String {
    let why = match last_line(o.stderr.trim()) {
        "" => format!("exit {}", fmt_code(o.transport_code)),
        s => format!("exit {}: {s}", fmt_code(o.transport_code)),
    };
    format!("lost connection to {host} ({why})")
}

fn fmt_code(c: Option<i32>) -> String {
    c.map(|c| c.to_string())
        .unwrap_or_else(|| "by signal".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_in_log_counts_from_the_log_unless_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("j.log");
        // 10 bytes of setup and notes, then 25 of output; 20 were saved.
        std::fs::write(&log, [b'x'; 35]).unwrap();
        let rt = |log_other| AttemptRt {
            offset: 20,
            since: 0,
            in_setup: false,
            log_other,
            unreachable_since: 0,
        };
        assert_eq!(output_in_log(&rt(Some(10)), &log), 25);
        // No count (old attempts.json, or the command ended): the offset.
        assert_eq!(output_in_log(&rt(None), &log), 20);
        // A count that doesn't fit the log: never less than was saved.
        assert_eq!(output_in_log(&rt(Some(30)), &log), 20);
        assert_eq!(output_in_log(&rt(Some(50)), &log), 20);
        assert_eq!(
            output_in_log(&rt(Some(10)), &dir.path().join("gone.log")),
            20
        );
        // The log is full and output went to its tail file.
        std::fs::write(crate::joblog::tail_path(&log), b"").unwrap();
        assert_eq!(output_in_log(&rt(Some(10)), &log), 20);
    }

    #[test]
    fn queue_follows_priority_then_age_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            "state_dir = \"{}\"\n[[host]]\nname = \"h\"\nslots = 1\n",
            dir.path().display()
        ))
        .unwrap();
        let job = |cmd: &str, p: Option<Priority>| JobSpec {
            command: cmd.into(),
            priority: p,
            ..Default::default()
        };
        let d = Daemon::new(cfg.clone()).unwrap();
        let sub = |specs: Vec<JobSpec>| {
            d.submit_many(specs).unwrap();
            // Distinct submit times, except within a batch.
            std::thread::sleep(Duration::from_millis(2));
        };
        sub(vec![job("a", Some(Priority::Low))]);
        sub(vec![job("b", None)]);
        sub(vec![job("c", Some(Priority::High))]);
        sub(vec![
            job("d", Some(Priority::Normal)),
            job("e", Some(Priority::High)),
            job("f", Some(Priority::Low)),
            job("g", Some(Priority::High)),
        ]);
        let names = |d: &Daemon| -> Vec<String> {
            let inner = d.lock();
            inner
                .queue
                .iter()
                .map(|k| inner.jobs[&k.id].spec.command.clone())
                .collect()
        };
        assert_eq!(names(&d), ["c", "e", "g", "b", "d", "a", "f"]);
        // A requeued job goes back to its place (here between its batch
        // neighbours), not to the very front.
        {
            let mut inner = d.lock();
            let e = inner.queue.iter().nth(1).unwrap().id.clone();
            inner.dequeue(&e);
            inner.enqueue(e);
        }
        assert_eq!(names(&d), ["c", "e", "g", "b", "d", "a", "f"]);
        d.flush();
        let again = Daemon::new(cfg).unwrap();
        assert_eq!(names(&again), names(&d));
    }

    /// A daemon on a fresh state dir with `history_hours = 1`, and a way to
    /// add a job that finished `ago_ms` ago, with a log and `--out` file.
    fn history_daemon(dir: &Path) -> (Config, Arc<Daemon>) {
        let cfg = Config::parse(&format!(
            "state_dir = \"{}\"\nhistory_hours = 1\n[[host]]\nname = \"h\"\nslots = 1\n",
            dir.display()
        ))
        .unwrap();
        let d = Daemon::new(cfg.clone()).unwrap();
        (cfg, d)
    }

    fn finished_job(d: &Daemon, ago_ms: u64) -> String {
        let id = d
            .submit(JobSpec {
                command: "true".into(),
                ..Default::default()
            })
            .unwrap()
            .id;
        // Distinct submit times, so the order after a restart is known.
        std::thread::sleep(Duration::from_millis(2));
        {
            let mut inner = d.lock();
            inner.dequeue(&id);
            let j = inner.jobs.get_mut(&id).unwrap();
            j.state = JobState::Succeeded;
            j.finished_at = Some(now_ms() - ago_ms);
            inner.dirty = true;
        }
        std::fs::write(d.log_path(&id), "output\n").unwrap();
        std::fs::write(d.out_path(&id), "tar").unwrap();
        id
    }

    fn history_lines(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join(HISTORY))
            .unwrap()
            .lines()
            .count()
    }

    /// Finished jobs stay for `history_hours`, then go with their log and
    /// `--out` file. jobs.json holds only unfinished jobs; finished ones are
    /// appended to history.jsonl once, and both come back after a restart.
    #[test]
    fn history_is_kept_by_age() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, d) = history_daemon(dir.path());
        let hour = 3_600_000;
        let old = finished_job(&d, hour + 60_000);
        let recent = finished_job(&d, hour - 60_000);
        let queued = d
            .submit(JobSpec {
                command: "true".into(),
                ..Default::default()
            })
            .unwrap()
            .id;
        std::thread::sleep(Duration::from_millis(2));
        d.flush();
        let ids = |d: &Daemon| d.jobs().into_iter().map(|j| j.id).collect::<Vec<_>>();
        assert_eq!(ids(&d), [recent.clone(), queued.clone()]);
        assert!(!d.log_path(&old).exists() && !d.out_path(&old).exists());
        assert!(d.log_path(&recent).exists() && d.out_path(&recent).exists());
        let saved: Vec<Job> =
            serde_json::from_slice(&std::fs::read(dir.path().join("jobs.json")).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, queued);
        assert_eq!(history_lines(dir.path()), 1);
        // A job that finishes later is appended, not the file written again.
        let newer = finished_job(&d, 0);
        d.flush();
        assert_eq!(history_lines(dir.path()), 2);
        let again = Daemon::new(cfg).unwrap();
        assert_eq!(ids(&again), [recent.clone(), queued, newer]);
        assert_eq!(again.lock().queue.len(), 1);
        // `?last=N` gives the newest ones.
        assert_eq!(again.last_jobs(1)[0].id, again.jobs()[2].id);
        assert_eq!(again.last_jobs(10).len(), 3);
        // The next daemon forgets `recent` once it is past the hour too.
        again.lock().jobs.get_mut(&recent).unwrap().finished_at = Some(now_ms() - 2 * hour);
        again.flush();
        assert!(!again.lock().jobs.contains_key(&recent));
        assert!(!again.log_path(&recent).exists() && !again.out_path(&recent).exists());
        assert_eq!(history_lines(dir.path()), 1);
    }

    /// A last line a crash cut short is dropped quietly and tidied away by
    /// the next save; a bad line elsewhere keeps a copy of the file.
    #[test]
    fn history_survives_a_cut_line() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, d) = history_daemon(dir.path());
        let a = finished_job(&d, 0);
        d.flush();
        let path = dir.path().join(HISTORY);
        let line = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{line}{}", &line[..20])).unwrap();
        let again = Daemon::new(cfg.clone()).unwrap();
        assert_eq!(again.jobs().len(), 1);
        again.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), line);
        let copies = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".unreadable-"))
                .count()
        };
        assert_eq!(copies(dir.path()), 0);
        // The same job twice (saved again after a failed append): one job.
        std::fs::write(&path, format!("{{oops\n{line}{line}")).unwrap();
        let again = Daemon::new(cfg).unwrap();
        assert_eq!(again.jobs().len(), 1);
        assert_eq!(again.jobs()[0].id, a);
        assert_eq!(copies(dir.path()), 1);
    }

    /// Past the byte budget, the oldest finished jobs go first.
    #[test]
    fn history_is_capped_by_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (_, d) = history_daemon(dir.path());
        let ids: Vec<String> = (0..3).map(|_| finished_job(&d, 0)).collect();
        d.flush();
        // Each job has 7 log bytes and 3 --out bytes: room for two.
        d.sweep_history_bytes(25);
        d.persist();
        let kept: Vec<String> = d.jobs().into_iter().map(|j| j.id).collect();
        assert_eq!(kept, ids[1..]);
        assert!(!d.log_path(&ids[0]).exists() && !d.out_path(&ids[0]).exists());
    }

    /// Past `KEEP_FINISHED`, the oldest go whatever their age.
    #[test]
    fn history_is_capped_by_count() {
        let dir = tempfile::tempdir().unwrap();
        let (_, d) = history_daemon(dir.path());
        let mut inner = d.lock();
        let now = now_ms();
        for i in 0..KEEP_FINISHED + 2 {
            let id = format!("{i:08x}");
            let mut j: Job = serde_json::from_value(serde_json::json!({
                "id": id, "spec": {"command": "true"}, "state": "succeeded",
                "host": "h", "attempts": 1, "exit_code": 0, "error": null,
                "submitted_at": now, "started_at": now, "finished_at": now,
            }))
            .unwrap();
            j.submitted_at += i as u64;
            inner.order.push(id.clone());
            inner.jobs.insert(id, j);
        }
        assert_eq!(inner.expired(now, 3_600_000), ["00000000", "00000001"]);
    }

    /// A daemon must start on the jobs.json an older version saved: this
    /// file is in the 0.1.0 format. Keep it as it is when adding fields.
    #[test]
    fn loads_jobs_json_from_0_1() {
        let dir = tempfile::tempdir().unwrap();
        // Its jobs finished long ago: keep them anyway.
        let cfg = Config::parse(&format!(
            "state_dir = \"{}\"\nhistory_hours = 1000000\n[[host]]\nname = \"pc\"\nslots = 1\n",
            dir.path().display()
        ))
        .unwrap();
        std::fs::write(
            dir.path().join("jobs.json"),
            include_str!("../tests/fixtures/jobs-0.1.0.json"),
        )
        .unwrap();
        let d = Daemon::new(cfg.clone()).unwrap();
        {
            let inner = d.lock();
            assert_eq!(inner.jobs.len(), 8);
            let j = |id: &str| &inner.jobs[id];
            let ci = j("1a2b3c4d");
            assert_eq!(ci.state, JobState::Succeeded);
            assert_eq!(ci.spec.cpus, Some(6));
            assert_eq!(ci.spec.out, ["target/*.xml"]);
            assert_eq!(ci.spec.cache_key.as_deref(), Some("deps-v2"));
            assert_eq!(ci.out_bytes, Some(2048));
            let bench = j("2b3c4d5e");
            assert_eq!((bench.state, bench.exit_code), (JobState::Failed, Some(2)));
            assert_eq!(bench.gpu_ids, [0]);
            assert_eq!(bench.spec.priority, Some(Priority::Low));
            assert_eq!(j("3c4d5e6f").state, JobState::TimedOut);
            assert_eq!(
                j("4d5e6f70").error_kind.as_deref(),
                Some("no_eligible_host")
            );
            assert_eq!(j("5e6f7081").state, JobState::Cancelled);
            // Was running: still running, until `recover` picks it up on
            // its host or runs it again.
            assert_eq!(j("6f708192").state, JobState::Running);
            assert_eq!(inner.interrupted, ["6f708192"]);
            let ids: Vec<&str> = inner.queue.iter().map(|k| k.id.as_str()).collect();
            assert_eq!(ids, ["708192a3"]);
            assert_eq!(j("8192a3b4").error_kind.as_deref(), Some("secrets_lost"));
        }
        assert!(unreadable_copies(dir.path()).is_empty());
        // What it saves, the next daemon reads back.
        d.flush();
        let again = Daemon::new(cfg).unwrap();
        assert_eq!(again.lock().jobs.len(), 8);
        // Its finished jobs moved to history.jsonl.
        let saved: Vec<Job> =
            serde_json::from_slice(&std::fs::read(dir.path().join("jobs.json")).unwrap()).unwrap();
        assert_eq!(saved.len(), 2);
    }

    #[test]
    fn restart_reruns_dont_use_retries() {
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "id": "1a2b3c4d", "spec": {"command": "true", "retries": 0},
            "state": "running", "host": "h", "attempts": 1, "exit_code": null,
            "error": null, "submitted_at": 0, "started_at": 0, "finished_at": null,
        }))
        .unwrap();
        // The first attempt vanished: with no retries, it may not run again...
        assert!(!may_retry(&job, 2));
        assert!(restart_blocker(&job, false, "lost", 2).is_some());
        // ...unless that rerun is a free one.
        job.restart_reruns = 1;
        assert!(may_retry(&job, 2));
        assert!(restart_blocker(&job, false, "lost", 2).is_none());
        // Its next attempt, lost to a dropped connection, counts as usual.
        job.attempts = 2;
        assert!(!may_retry(&job, 2));
        // With all its free reruns used, it ends.
        job.restart_reruns = FREE_RESTART_RERUNS;
        job.attempts = FREE_RESTART_RERUNS + 1;
        let (kind, why) = restart_blocker(&job, false, "lost", 2).unwrap();
        assert_eq!(kind, "daemon_restart");
        assert!(why.contains("already ran again 3 times"), "{why}");
        // Saved without the field while it is 0, and read back with it.
        job.restart_reruns = 0;
        let v = serde_json::to_value(&job).unwrap();
        assert!(v.get("restart_reruns").is_none(), "{v}");
        job.restart_reruns = 2;
        let back: Job = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!(back.restart_reruns, 2);
    }

    fn unreadable_copies(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("jobs.json.unreadable-")
            })
            .collect()
    }

    /// Jobs it can't read (from a newer version, say) don't stop the daemon
    /// starting, and the file is kept so they aren't lost for good.
    #[test]
    fn unreadable_jobs_json_is_kept_aside() {
        let good = r#"{"id":"aaaa0001","spec":{"command":"true"},"state":"succeeded","host":"pc","attempts":1,"exit_code":0,"error":null,"submitted_at":1,"started_at":2,"finished_at":3}"#;
        let newer = r#"{"id":"aaaa0002","spec":{"command":"true","from_the_future":1},"state":"paused","host":null,"attempts":0,"exit_code":null,"error":null,"submitted_at":1,"started_at":null,"finished_at":null}"#;
        for (text, n) in [(format!("[{good},{newer}]"), 1), ("{not json".into(), 0)] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = Config::parse(&format!(
                "state_dir = \"{}\"\n[[host]]\nname = \"pc\"\nslots = 1\n",
                dir.path().display()
            ))
            .unwrap();
            std::fs::write(dir.path().join("jobs.json"), &text).unwrap();
            let d = Daemon::new(cfg).unwrap();
            assert_eq!(d.lock().jobs.len(), n, "{text}");
            let kept = unreadable_copies(dir.path());
            assert_eq!(kept.len(), 1, "{text}");
            assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), text);
        }
    }

    #[test]
    fn spec_validation() {
        let ok = JobSpec {
            command: "true".into(),
            ..Default::default()
        };
        assert!(validate_spec(&ok).is_ok());
        let mut bad = ok.clone();
        bad.command = "  ".into();
        assert!(validate_spec(&bad).is_err());
        let mut bad = ok.clone();
        bad.env.insert("1X".into(), "v".into());
        assert!(validate_spec(&bad).is_err());
        for (key, good) in [
            ("deps-v2", true),
            ("../x", false),
            (".busy", false),
            ("", false),
        ] {
            let mut s = ok.clone();
            s.cache_key = Some(key.into());
            assert_eq!(validate_spec(&s).is_ok(), good, "{key}");
        }
        let mut bad = ok.clone();
        bad.shard = Some(3);
        bad.shards = Some(3);
        assert!(validate_spec(&bad).is_err());
        let mut bad = ok.clone();
        bad.requires = vec!["a b".into()];
        assert!(validate_spec(&bad).is_err());
        for dir in ["../x", "/etc", "a/../../b", "C:/x", ""] {
            let mut bad = ok.clone();
            bad.cwd = Some(dir.into());
            assert!(validate_spec(&bad).is_err(), "{dir}");
        }
        let mut fine = ok.clone();
        fine.cwd = Some("sub/dir/".into());
        assert!(validate_spec(&fine).is_ok());
        let mut bad = ok.clone();
        bad.snapshot = Some("a".repeat(40));
        bad.repo = Some("https://x/y.git".into());
        assert!(validate_spec(&bad).is_err());
        let mut sec = ok;
        sec.secrets.0.insert("TOKEN".into(), "hunter2".into());
        assert!(validate_spec(&sec).is_ok());
        for (env, name, value) in [
            (None, "1X", "hunter2"),
            (None, "", "hunter2"),
            (Some("TOKEN"), "TOKEN", "hunter2"),
            (None, "TOKEN", SECRET_MASK),
        ] {
            let mut bad = sec.clone();
            bad.secrets.0.clear();
            bad.secrets.0.insert(name.into(), value.into());
            if let Some(e) = env {
                bad.env.insert(e.into(), "v".into());
            }
            let e = validate_spec(&bad).unwrap_err();
            assert!(!e.msg.contains("hunter2"), "{}", e.msg);
        }
    }

    #[tokio::test]
    async fn snapshots_over_the_cap_go_least_recently_used_first() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            "state_dir = \"{}\"\n[[host]]\nname = \"h\"\nslots = 1\n",
            dir.path().display()
        ))
        .unwrap();
        let d = Daemon::new(cfg).unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        crate::snapshot::tests::repo(&src);
        // Four snapshots, each with 64 KiB of its own that doesn't compress.
        let mut ids = Vec::new();
        let mut x: u64 = 88172645463325252;
        for _ in 0..4 {
            let noise: Vec<u8> = (0..65536)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            std::fs::write(src.join("noise.bin"), noise).unwrap();
            let snap = crate::snapshot::take(&src).unwrap();
            let tmp = dir.path().join("upload.pack");
            std::fs::write(&tmp, &snap.pack).unwrap();
            d.store_snapshot(&snap.commit, &tmp, None, None)
                .await
                .unwrap();
            ids.push(snap.commit);
        }
        // Last used 3 h, 2 h and 1 h ago, and just now; a queued job needs
        // the second.
        let used = |id: &str, ago: u64| {
            let t = std::time::SystemTime::now() - Duration::from_secs(ago);
            for p in [d.snapshot_path(id).unwrap(), d.snapshot_ref_path(id)] {
                let f = std::fs::File::options().append(true).open(p).unwrap();
                f.set_modified(t).unwrap();
            }
        };
        used(&ids[0], 3 * 3600);
        used(&ids[1], 2 * 3600);
        used(&ids[2], 3600);
        d.submit(JobSpec {
            command: "true".into(),
            snapshot: Some(ids[1].clone()),
            ..Default::default()
        })
        .unwrap();
        let store = d.snapshot_store_dir();
        let in_store = |id: &str| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&store)
                .args(["cat-file", "-e", &format!("{id}^{{commit}}")])
                .status()
                .unwrap()
                .success()
        };
        let kept =
            |id: &str| d.snapshot_path(id).unwrap().exists() && d.snapshot_ref_path(id).exists();
        let gone =
            |id: &str| !d.snapshot_path(id).unwrap().exists() && !d.snapshot_ref_path(id).exists();
        // An older daemon's `git gc` packed the refs, where nothing reads them.
        std::fs::write(
            store.join("packed-refs"),
            format!("{} refs/lb/{}\n", ids[0], "f".repeat(40)),
        )
        .unwrap();
        let day = Duration::from_secs(24 * 3600);
        d.sweep_snapshots(day, u64::MAX).await;
        assert!(!store.join("packed-refs").exists());
        assert!(ids.iter().all(|id| kept(id) && in_store(id)));
        // Over the cap: the least recently used one goes, which is enough.
        let total = dir_bytes(&d.state_dir.join("snapshots"));
        d.sweep_snapshots(day, total - 1).await;
        assert!(gone(&ids[0]) && !in_store(&ids[0]));
        assert!(ids[1..].iter().all(|id| kept(id) && in_store(id)));
        assert!(dir_bytes(&d.state_dir.join("snapshots")) < total / 5 * 4);
        // One that expires is freed from store.git at the next repack, not
        // right after the last one...
        d.sweep_snapshots(Duration::from_secs(1800), u64::MAX).await;
        assert!(gone(&ids[2]) && in_store(&ids[2]));
        // ...or once the store is over the cap. In use (queued, or used in
        // the last 10 minutes), the rest stay even then.
        d.sweep_snapshots(day, 0).await;
        assert!(!in_store(&ids[2]));
        assert!([&ids[1], &ids[3]].iter().all(|id| kept(id) && in_store(id)));
        // The refs are still files after every repack.
        assert!(store.join("refs/lb").join(&ids[3]).is_file());
    }

    #[tokio::test]
    async fn drained_hosts_are_remembered_and_bad_entries_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            "state_dir = \"{}\"\n[[host]]\nname = \"a\"\nslots = 1\n\
             [[host]]\nname = \"b\"\nslots = 1\n\
             [[host]]\nname = \"c\"\nslots = 1\nenabled = false\n",
            dir.path().display()
        ))
        .unwrap();
        let file = dir.path().join("drained.json");
        let enabled = |d: &Daemon| -> Vec<bool> { d.hosts().iter().map(|h| h.enabled).collect() };
        // No file, or one that isn't a list of names: only the config counts.
        assert_eq!(
            enabled(&Daemon::new(cfg.clone()).unwrap()),
            [true, true, false]
        );
        std::fs::write(&file, "{not json").unwrap();
        assert_eq!(
            enabled(&Daemon::new(cfg.clone()).unwrap()),
            [true, true, false]
        );
        // A host that left the config is ignored.
        std::fs::write(&file, r#"["gone", "b"]"#).unwrap();
        let d = Daemon::new(cfg.clone()).unwrap();
        assert_eq!(enabled(&d), [true, false, false]);
        // A drain is saved at once, without the unknown name.
        d.set_enabled("a", false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"["a","b"]"#);
        assert!(!dir.path().join("drained.json.tmp").exists());
        assert_eq!(enabled(&Daemon::new(cfg).unwrap()), [false, false, false]);
    }

    #[test]
    fn mux_pools_cap_sessions() {
        let cfg: HostConfig = toml::from_str("name='h'").unwrap();
        let mut h = HostRt::new(cfg, 1024);
        let slots: Vec<usize> = (0..20).map(|_| h.acquire_mux()).collect();
        assert_eq!(slots.iter().filter(|s| **s == 0).count(), 8);
        assert_eq!(slots.iter().filter(|s| **s == 2).count(), 4);
        h.release_mux(0);
        assert_eq!(h.acquire_mux(), 0);
    }
}
