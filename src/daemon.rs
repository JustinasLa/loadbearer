//! The coordinator: host state, probe loop, dispatcher and job runner.

use crate::api::{HostInfo, HostStatus, Job, JobSpec, JobState, now_ms};
use crate::config::{Config, HostConfig, is_safe_name};
use crate::probe::{self, ProbeResult};
use crate::scheduler::{self, Demand, HostView};
use crate::script::{self, JobScript, Marker};
use crate::transport::{self, JOBS_PER_MUX, Mux};
use anyhow::{Context, Result};
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, watch};
use tracing::{info, warn};

/// Finished jobs kept in memory and in jobs.json.
const KEEP_FINISHED: usize = 2000;
/// How long to wait for a job to exit after asking the host to kill it.
const KILL_GRACE: Duration = Duration::from_secs(30);
const MAX_LOG_CHUNK: usize = 256 * 1024;
/// Concurrent probe/cancel sessions per host.
const CTL_SESSIONS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Cancel,
    Timeout,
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
    fn not_found(what: &str) -> Self {
        Self::new(404, "not_found", format!("{what} not found"))
    }
}

struct HostRt {
    cfg: HostConfig,
    tags: Vec<String>,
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
    mux: Vec<u32>,
    /// One lock per ssh pool so only one connection sets up its master.
    mux_locks: Vec<Arc<tokio::sync::Mutex<()>>>,
    ctl_lock: Arc<tokio::sync::Mutex<()>>,
    /// Caps concurrent probe/cancel sessions (sshd MaxSessions is 10).
    ctl_sem: Arc<tokio::sync::Semaphore>,
    probing: bool,
}

impl HostRt {
    fn slots(&self) -> Option<u32> {
        self.cfg.slots.or(self.probe.as_ref().map(|p| p.cores))
    }

    fn external(&self) -> u32 {
        match (&self.probe, self.cfg.respect_external_load) {
            (Some(p), true) => scheduler::external_cores(p.busy, self.used_at_probe),
            _ => 0,
        }
    }

    fn schedulable(&self) -> bool {
        self.status == HostStatus::Online && self.enabled && !self.suspect && self.slots().is_some()
    }

    fn view(&self) -> HostView<'_> {
        HostView {
            name: &self.cfg.name,
            schedulable: self.schedulable(),
            slots: self.slots().unwrap_or(0),
            reserve: self.cfg.reserve_cores,
            used: self.used,
            external: self.external(),
            tags: &self.tags,
        }
    }

    fn acquire_mux(&mut self) -> usize {
        if let Some(i) = self.mux.iter().position(|n| *n < JOBS_PER_MUX) {
            self.mux[i] += 1;
            i
        } else {
            self.mux.push(1);
            self.mux_locks.push(Arc::new(tokio::sync::Mutex::new(())));
            self.mux.len() - 1
        }
    }

    fn release_mux(&mut self, i: usize) {
        if let Some(n) = self.mux.get_mut(i) {
            *n = n.saturating_sub(1);
        }
    }

    fn info(&self) -> HostInfo {
        let view = self.view();
        HostInfo {
            name: self.cfg.name.clone(),
            ssh: self.cfg.ssh.clone(),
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
            load1: self.probe.as_ref().and_then(|p| p.load1),
            uname: self.probe.as_ref().map(|p| p.uname.clone()),
            tags: self.tags.clone(),
            last_error: self.last_error.clone(),
            last_probe_secs_ago: self.probed_at.map(|t| t.elapsed().as_secs()),
        }
    }
}

struct Inner {
    hosts: Vec<HostRt>,
    jobs: HashMap<String, Job>,
    order: Vec<String>,
    queue: VecDeque<String>,
    stops: HashMap<String, watch::Sender<Option<Stop>>>,
    dirty: bool,
}

pub struct Daemon {
    pub cfg: Config,
    pub state_dir: PathBuf,
    inner: Mutex<Inner>,
    wake: Notify,
    seq: AtomicU64,
}

struct Outcome {
    exit: Option<i32>,
    stop: Option<Stop>,
    transport_code: Option<i32>,
    stderr: String,
}

impl Daemon {
    pub fn new(cfg: Config) -> Result<Arc<Daemon>> {
        cfg.validate()?;
        let state_dir = cfg.state_dir();
        for d in ["logs", "mux"] {
            std::fs::create_dir_all(state_dir.join(d))
                .with_context(|| format!("cannot create {}", state_dir.join(d).display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                state_dir.join("mux"),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let hosts = cfg
            .hosts
            .iter()
            .map(|h| HostRt {
                cfg: h.clone(),
                tags: h.all_tags(),
                status: HostStatus::Unknown,
                enabled: h.enabled,
                suspect: false,
                probe: None,
                probed_at: None,
                used_at_probe: 0,
                failures: 0,
                last_error: None,
                used: 0,
                running: 0,
                mux: Vec::new(),
                mux_locks: Vec::new(),
                ctl_lock: Arc::new(tokio::sync::Mutex::new(())),
                ctl_sem: Arc::new(tokio::sync::Semaphore::new(CTL_SESSIONS)),
                probing: false,
            })
            .collect();
        let mut inner = Inner {
            hosts,
            jobs: HashMap::new(),
            order: Vec::new(),
            queue: VecDeque::new(),
            stops: HashMap::new(),
            dirty: false,
        };
        load_jobs(&state_dir, &mut inner);
        Ok(Arc::new(Daemon {
            cfg,
            state_dir,
            inner: Mutex::new(inner),
            wake: Notify::new(),
            seq: AtomicU64::new(0),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mux_dir(&self) -> PathBuf {
        self.state_dir.join("mux")
    }

    pub fn log_path(&self, id: &str) -> PathBuf {
        self.state_dir.join("logs").join(format!("{id}.log"))
    }

    /// Start the probe loop, dispatcher and persister.
    pub fn start(self: &Arc<Self>) {
        let d = self.clone();
        tokio::spawn(async move { d.probe_loop().await });
        let d = self.clone();
        tokio::spawn(async move { d.dispatch_loop().await });
        let d = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                d.persist();
            }
        });
    }

    // ---------- API ----------

    pub fn submit(&self, spec: JobSpec) -> Result<Job, ApiErr> {
        validate_spec(&spec)?;
        let mut inner = self.lock();
        let demand = Demand {
            cpus: spec.cpus(),
            requires: &spec.requires,
            avoid: &[],
        };
        // Hosts not probed yet might still fit, so assume they could.
        let views: Vec<HostView> = inner
            .hosts
            .iter()
            .map(|h| {
                let mut v = h.view();
                if h.slots().is_none() {
                    v.slots = u32::MAX / 2;
                }
                v
            })
            .collect();
        if !scheduler::placeable(&views, &demand) {
            return Err(ApiErr::new(
                422,
                "no_eligible_host",
                format!(
                    "no configured host has tags {:?} and at least {} slot(s); see `lb hosts` for hosts and tags",
                    spec.requires,
                    spec.cpus()
                ),
            ));
        }
        let id = self.new_id(&inner);
        let job = Job {
            id: id.clone(),
            spec,
            state: JobState::Queued,
            host: None,
            attempts: 0,
            hosts_tried: Vec::new(),
            exit_code: None,
            error: None,
            error_kind: None,
            submitted_at: now_ms(),
            started_at: None,
            finished_at: None,
        };
        inner.jobs.insert(id.clone(), job.clone());
        inner.order.push(id.clone());
        inner.queue.push_back(id);
        inner.dirty = true;
        drop(inner);
        self.wake.notify_one();
        Ok(job)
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
        let inner = self.lock();
        inner
            .order
            .iter()
            .filter_map(|id| inner.jobs.get(id).cloned())
            .collect()
    }

    pub fn job(&self, id: &str) -> Result<Job, ApiErr> {
        self.lock()
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| ApiErr::not_found(&format!("job {id}")))
    }

    pub fn cancel(&self, id: &str) -> Result<Job, ApiErr> {
        let mut inner = self.lock();
        let job = inner
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| ApiErr::not_found(&format!("job {id}")))?;
        match job.state {
            JobState::Queued => {
                inner.queue.retain(|q| q != id);
                let j = inner.jobs.get_mut(id).expect("present");
                j.state = JobState::Cancelled;
                j.finished_at = Some(now_ms());
                let j = j.clone();
                inner.dirty = true;
                drop(inner);
                self.note(id, "[lb] cancelled while queued\n");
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
        self.lock().hosts.iter().map(|h| h.info()).collect()
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<HostInfo, ApiErr> {
        let mut inner = self.lock();
        let h = inner
            .hosts
            .iter_mut()
            .find(|h| h.cfg.name == name)
            .ok_or_else(|| ApiErr::not_found(&format!("host {name}")))?;
        h.enabled = enabled;
        let info = h.info();
        drop(inner);
        self.wake.notify_one();
        Ok(info)
    }

    /// Up to `max` log bytes from `offset`, the next offset, and whether the
    /// job is finished and all of its log has been read.
    pub fn read_log(&self, id: &str, offset: u64) -> Result<(Vec<u8>, u64, bool), ApiErr> {
        let finished = self.job(id)?.state.is_done();
        let path = self.log_path(id);
        let mut buf = Vec::new();
        let mut len = 0;
        if let Ok(mut f) = std::fs::File::open(&path) {
            len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if offset < len {
                let _ = f.seek(SeekFrom::Start(offset));
                let _ = f.take(MAX_LOG_CHUNK as u64).read_to_end(&mut buf);
            }
        }
        let next = offset + buf.len() as u64;
        Ok((buf, next, finished && next >= len))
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
        let (cfg, used_before) = {
            let mut inner = self.lock();
            let h = &mut inner.hosts[idx];
            if h.probing {
                return;
            }
            h.probing = true;
            (h.cfg.clone(), h.used)
        };
        let timeout = Duration::from_secs(self.cfg.probe_timeout_secs);
        let res = self
            .ctl_script(idx, probe::probe_script(cfg.os), timeout)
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
                }
                h.status = HostStatus::Online;
                h.failures = 0;
                h.suspect = false;
                h.last_error = None;
                h.used_at_probe = used_before.max(h.used);
                h.probe = Some(p);
                h.probed_at = Some(Instant::now());
            }
            Err(e) => {
                h.failures += 1;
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
        let mut inner = self.lock();
        let now = now_ms();
        let queued: Vec<String> = inner.queue.iter().cloned().collect();
        let mut expired = Vec::new();
        for id in queued {
            let Some(job) = inner.jobs.get(&id) else {
                continue;
            };
            let spec = job.spec.clone();
            let avoid = job.hosts_tried.clone();
            let demand = Demand {
                cpus: spec.cpus(),
                requires: &spec.requires,
                avoid: &avoid,
            };
            let views: Vec<HostView> = inner.hosts.iter().map(|h| h.view()).collect();
            let Some(hi) = scheduler::pick(&views, &demand) else {
                if let Some(t) = spec.queue_timeout_secs
                    && now.saturating_sub(job.submitted_at) > t * 1000
                {
                    expired.push(id);
                }
                continue;
            };
            drop(views);
            inner.queue.retain(|q| q != &id);
            let host = &mut inner.hosts[hi];
            host.used += spec.cpus();
            host.running += 1;
            let mux = host.acquire_mux();
            let host_name = host.cfg.name.clone();
            let (tx, rx) = watch::channel(None);
            inner.stops.insert(id.clone(), tx);
            let job = inner.jobs.get_mut(&id).expect("present");
            job.state = JobState::Running;
            job.host = Some(host_name.clone());
            job.attempts += 1;
            job.hosts_tried.push(host_name);
            if job.started_at.is_none() {
                job.started_at = Some(now);
            }
            inner.dirty = true;
            let d = self.clone();
            tokio::spawn(async move { d.run_attempt(id, hi, mux, rx).await });
        }
        for id in expired {
            inner.queue.retain(|q| q != &id);
            if let Some(j) = inner.jobs.get_mut(&id) {
                j.state = JobState::Error;
                j.error_kind = Some("no_eligible_host".into());
                j.error = Some("no eligible host had room before the queue timeout".into());
                j.finished_at = Some(now);
                inner.dirty = true;
            }
        }
    }

    // ---------- running ----------

    fn note(&self, id: &str, text: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path(id))
        {
            let _ = f.write_all(text.as_bytes());
        }
    }

    async fn run_attempt(
        self: Arc<Self>,
        id: String,
        hi: usize,
        mux: usize,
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
            self.note(
                &id,
                &format!("[lb] attempt {} on host {}\n", job.attempts, host.name),
            );
        }
        let env: Vec<(String, String)> = job.spec.env.clone().into_iter().collect();
        let script = script::job_script(&JobScript {
            job_id: &id,
            host: &host.name,
            os: Some(host.os),
            base_dir: &host.base_dir(),
            command: &job.spec.command,
            env: &env,
            shard: job.spec.shard.unwrap_or(0),
            shards: job.spec.shards.unwrap_or(1),
            repo: job.spec.repo.as_deref(),
            rev: job.spec.rev.as_deref(),
        });
        if let Err(e) = self.warm(hi, Mux::Job(mux)).await {
            // The job's own connection attempt will fail and be retried.
            tracing::debug!(host = %host.name, "ssh master: {e:#}");
        }
        let outcome = self
            .execute(&id, hi, &host, mux, &script, stop_rx, job.spec.timeout_secs)
            .await;
        self.finish_attempt(&id, hi, mux, outcome);
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        self: &Arc<Self>,
        id: &str,
        hi: usize,
        host: &HostConfig,
        mux: usize,
        script: &str,
        mut stop_rx: watch::Receiver<Option<Stop>>,
        timeout_secs: Option<u64>,
    ) -> Outcome {
        let fail = |msg: String| Outcome {
            exit: None,
            stop: None,
            transport_code: None,
            stderr: msg,
        };
        let log = match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path(id))
        {
            Ok(f) => f,
            Err(e) => return fail(format!("cannot open log: {e}")),
        };
        let mut child = match transport::command(host, &self.mux_dir(), Mux::Job(mux)).spawn() {
            Ok(c) => c,
            Err(e) => return fail(format!("cannot start transport: {e}")),
        };
        let mut stdin = child.stdin.take().expect("piped");
        let script = script.to_string();
        tokio::spawn(async move {
            let _ = stdin.write_all(script.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        let stdout = child.stdout.take().expect("piped");
        let reader = tokio::spawn(pump_output(stdout, log));
        let mut stderr = child.stderr.take().expect("piped");
        let err_reader = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });

        let far = Instant::now() + Duration::from_secs(10 * 365 * 86400);
        let timeout_at = timeout_secs.map(|s| Instant::now() + Duration::from_secs(s));
        let mut stop: Option<Stop> = None;
        let mut kill_at: Option<Instant> = None;
        let mut watching = true;
        let status = loop {
            tokio::select! {
                st = child.wait() => break st.ok(),
                ch = stop_rx.changed(), if watching && stop.is_none() => {
                    match ch {
                        Ok(()) => {
                            let s = *stop_rx.borrow();
                            if let Some(s) = s {
                                stop = Some(s);
                                self.note(id, "[lb] cancel requested\n");
                                self.remote_cancel(hi, id, true);
                                kill_at = Some(Instant::now() + KILL_GRACE);
                            }
                        }
                        Err(_) => watching = false,
                    }
                }
                _ = tokio::time::sleep_until(timeout_at.unwrap_or(far).into()), if timeout_at.is_some() && stop.is_none() => {
                    stop = Some(Stop::Timeout);
                    self.note(id, &format!("[lb] timed out after {}s\n", timeout_secs.unwrap_or(0)));
                    self.remote_cancel(hi, id, true);
                    kill_at = Some(Instant::now() + KILL_GRACE);
                }
                _ = tokio::time::sleep_until(kill_at.unwrap_or(far).into()), if kill_at.is_some() => {
                    let _ = child.start_kill();
                    kill_at = None;
                }
            }
        };
        let exit = match tokio::time::timeout(Duration::from_secs(5), reader).await {
            Ok(Ok(code)) => code,
            _ => None,
        };
        let stderr = tokio::time::timeout(Duration::from_secs(2), err_reader)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        Outcome {
            exit,
            stop,
            transport_code: status.and_then(|s| s.code()),
            stderr,
        }
    }

    /// Bring up the ssh control master for a pool, one connection at a time.
    async fn warm(&self, hi: usize, mux: Mux) -> Result<()> {
        let (cfg, lock) = {
            let inner = self.lock();
            let h = &inner.hosts[hi];
            let lock = match mux {
                Mux::Control => h.ctl_lock.clone(),
                Mux::Job(n) => h.mux_locks[n].clone(),
            };
            (h.cfg.clone(), lock)
        };
        if cfg.is_local() {
            return Ok(());
        }
        let _guard = lock.lock().await;
        transport::ensure_master(&cfg, &self.mux_dir(), mux).await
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
        let log = self.log_path(id);
        let d = self.clone();
        tokio::spawn(async move {
            let res = d.ctl_script(hi, &script, Duration::from_secs(30)).await;
            let line = match res {
                Ok(o) => format!("[lb] {} on {}\n", o.stdout.trim(), host.name),
                Err(e) => format!("[lb] cancel on {} failed: {e:#}\n", host.name),
            };
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(log) {
                let _ = f.write_all(line.as_bytes());
            }
        });
    }

    fn finish_attempt(self: &Arc<Self>, id: &str, hi: usize, mux: usize, o: Outcome) {
        let now = now_ms();
        let mut notes = String::new();
        let mut reprobe = false;
        {
            let mut inner = self.lock();
            let inner = &mut *inner;
            inner.stops.remove(id);
            let retries_default = self.cfg.max_retries;
            let Some(job) = inner.jobs.get_mut(id) else {
                return;
            };
            let host = &mut inner.hosts[hi];
            host.used = host.used.saturating_sub(job.spec.cpus());
            host.running = host.running.saturating_sub(1);
            host.release_mux(mux);
            job.exit_code = o.exit;
            match (o.stop, o.exit) {
                (Some(Stop::Cancel), _) => job.state = JobState::Cancelled,
                (Some(Stop::Timeout), _) => job.state = JobState::TimedOut,
                (None, Some(0)) => job.state = JobState::Succeeded,
                (None, Some(_)) => job.state = JobState::Failed,
                (None, None) => {
                    let why = match last_line(o.stderr.trim()) {
                        "" => format!("exit {}", fmt_code(o.transport_code)),
                        s => format!("exit {}: {s}", fmt_code(o.transport_code)),
                    };
                    let msg = format!("lost connection to {} ({why})", host.cfg.name);
                    notes += &format!("[lb] {msg}\n");
                    host.suspect = true;
                    host.last_error = Some(msg.clone());
                    reprobe = true;
                    let retries = job.spec.retries.unwrap_or(retries_default);
                    if job.attempts <= retries {
                        notes += "[lb] requeued on another host\n";
                        job.state = JobState::Queued;
                        inner.queue.push_front(id.to_string());
                    } else {
                        job.state = JobState::Error;
                        job.error_kind = Some("transport".into());
                        job.error = Some(msg);
                    }
                }
            }
            if job.state.is_done() {
                job.finished_at = Some(now);
            }
            inner.dirty = true;
        }
        if !notes.is_empty() {
            self.note(id, &notes);
        }
        if o.exit.is_none() {
            // No exit marker: the job may still be running there, or a cancel
            // flag may be waiting for a job that never arrived. Clean up both.
            self.remote_cancel(hi, id, false);
        }
        if reprobe {
            let d = self.clone();
            tokio::spawn(async move { d.probe_host(hi).await });
        }
        self.wake.notify_one();
    }

    // ---------- persistence ----------

    fn persist(&self) {
        let (jobs, dropped) = {
            let mut inner = self.lock();
            if !inner.dirty {
                return;
            }
            inner.dirty = false;
            let finished: Vec<String> = inner
                .order
                .iter()
                .filter(|id| inner.jobs.get(*id).is_some_and(|j| j.state.is_done()))
                .cloned()
                .collect();
            let mut dropped = Vec::new();
            if finished.len() > KEEP_FINISHED {
                for id in &finished[..finished.len() - KEEP_FINISHED] {
                    inner.jobs.remove(id);
                    dropped.push(id.clone());
                }
                let jobs = &inner.jobs;
                let order: Vec<String> = inner
                    .order
                    .iter()
                    .filter(|id| jobs.contains_key(*id))
                    .cloned()
                    .collect();
                inner.order = order;
            }
            let jobs: Vec<Job> = inner
                .order
                .iter()
                .filter_map(|id| inner.jobs.get(id).cloned())
                .collect();
            (jobs, dropped)
        };
        for id in dropped {
            let _ = std::fs::remove_file(self.log_path(&id));
        }
        let path = self.state_dir.join("jobs.json");
        let tmp = self.state_dir.join("jobs.json.tmp");
        match serde_json::to_vec(&jobs) {
            Ok(bytes) => {
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            }
            Err(e) => warn!("cannot serialize jobs: {e}"),
        }
    }

    /// Flush job state to disk now (used on shutdown and in tests).
    pub fn flush(&self) {
        self.lock().dirty = true;
        self.persist();
    }
}

fn load_jobs(state_dir: &Path, inner: &mut Inner) {
    let Ok(bytes) = std::fs::read(state_dir.join("jobs.json")) else {
        return;
    };
    let Ok(jobs) = serde_json::from_slice::<Vec<Job>>(&bytes) else {
        warn!("ignoring unreadable jobs.json");
        return;
    };
    for mut job in jobs {
        match job.state {
            JobState::Queued => inner.queue.push_back(job.id.clone()),
            JobState::Running => {
                job.state = JobState::Error;
                job.error_kind = Some("daemon_restart".into());
                job.error = Some("the daemon restarted while this job was running".into());
                job.finished_at = Some(now_ms());
            }
            _ => {}
        }
        inner.order.push(job.id.clone());
        inner.jobs.insert(job.id.clone(), job);
    }
}

/// Copy job output to the log, stripping markers. Returns the exit code from
/// the `LB-EXIT` marker, if the job got that far.
async fn pump_output(mut out: tokio::process::ChildStdout, mut log: std::fs::File) -> Option<i32> {
    let mut exit = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let handle = |line: &[u8], log: &mut std::fs::File, exit: &mut Option<i32>| {
        let (text, marker) = script::split_marker(line);
        if !text.is_empty() {
            let _ = log.write_all(text);
        }
        if let Some(Marker::Exit(c)) = marker {
            *exit = Some(c);
        }
    };
    loop {
        let n = match out.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&chunk[..n]);
        while let Some(nl) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=nl).collect();
            handle(&line, &mut log, &mut exit);
        }
        // Stream partial lines right away, but hold back a possible marker.
        match pending.iter().position(|b| *b == script::MARK) {
            None => {
                let _ = log.write_all(&pending);
                pending.clear();
            }
            Some(p) => {
                let _ = log.write_all(&pending[..p]);
                pending.drain(..p);
                if pending.len() > 4096 {
                    let _ = log.write_all(&pending);
                    pending.clear();
                }
            }
        }
    }
    if !pending.is_empty() {
        handle(&pending, &mut log, &mut exit);
    }
    let _ = log.flush();
    exit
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
        let ok = !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            return Err(ApiErr::bad(format!("env name {k:?} is not valid")));
        }
    }
    if let (Some(s), Some(n)) = (spec.shard, spec.shards)
        && s >= n
    {
        return Err(ApiErr::bad("shard must be below shards"));
    }
    if spec.shards == Some(0) {
        return Err(ApiErr::bad("shards must be at least 1"));
    }
    Ok(())
}

fn last_line(s: &str) -> &str {
    s.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
}

fn fmt_code(c: Option<i32>) -> String {
    c.map(|c| c.to_string())
        .unwrap_or_else(|| "by signal".into())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut bad = ok.clone();
        bad.shard = Some(3);
        bad.shards = Some(3);
        assert!(validate_spec(&bad).is_err());
        let mut bad = ok;
        bad.requires = vec!["a b".into()];
        assert!(validate_spec(&bad).is_err());
    }

    #[test]
    fn mux_pools_cap_sessions() {
        let cfg: HostConfig = toml::from_str("name='h'").unwrap();
        let mut h = HostRt {
            tags: cfg.all_tags(),
            cfg,
            status: HostStatus::Online,
            enabled: true,
            suspect: false,
            probe: None,
            probed_at: None,
            used_at_probe: 0,
            failures: 0,
            last_error: None,
            used: 0,
            running: 0,
            mux: Vec::new(),
            mux_locks: Vec::new(),
            ctl_lock: Arc::new(tokio::sync::Mutex::new(())),
            ctl_sem: Arc::new(tokio::sync::Semaphore::new(CTL_SESSIONS)),
            probing: false,
        };
        let slots: Vec<usize> = (0..20).map(|_| h.acquire_mux()).collect();
        assert_eq!(slots.iter().filter(|s| **s == 0).count(), 8);
        assert_eq!(slots.iter().filter(|s| **s == 2).count(), 4);
        h.release_mux(0);
        assert_eq!(h.acquire_mux(), 0);
    }

    #[tokio::test]
    async fn pump_strips_markers_and_keeps_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let log = std::fs::File::create(&path).unwrap();
        let mut child = tokio::process::Command::new("printf")
            .arg("\\036LB-START\\nhello\\nno newline\\036LB-EXIT 4\\n")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let code = pump_output(out, log).await;
        assert_eq!(code, Some(4));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\nno newline");
    }
}
