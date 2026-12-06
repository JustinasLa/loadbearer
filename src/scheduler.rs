//! Pure placement logic. No I/O, so it is easy to test.
//!
//! A host's usable capacity is `slots - reserve`. Its load is the cpus our own
//! running jobs hold plus the busy cores that aren't ours. A job goes to the
//! eligible host with the lowest `(used + external + cpus) / capacity`, which
//! makes N identical jobs split in proportion to capacity.
//!
//! GPUs are whole units: a job that asks for N GPUs only goes to a host with
//! N GPUs that are neither held by our jobs nor busy with other work, and
//! with `gpu_mem_mb` only GPUs with at least that much memory count. A job's
//! GPUs all come from one vendor, and a vendor tag in `requires` (`nvidia`,
//! `amd`) limits it to that vendor's GPUs (see [`take_gpus`]).
//!
//! Memory: a job with `mem_mb` only goes to a host whose `mem_free_mb` (the
//! daemon's estimate, see [`HostView::mem_free_mb`]) is at least that. Jobs
//! without it ignore memory.
//!
//! A dedicated host (a Colab runtime, which costs money while it runs) only
//! takes jobs that name it or one of its own tags in `requires`.
//!
//! Overload: busy cores (a short `/proc/stat` sample, capped at the core
//! count) can't show work that is *waiting* for a core. So a Linux host
//! whose 1-minute load is above its core count, with CPU pressure confirming
//! that tasks wait for a CPU, is [`overloaded`] and takes no new jobs until
//! the load drops back (see [`overloaded`] for why this doesn't flap).
//!
//! A fallback host (by default the daemon's own machine) only gets a job
//! when no other eligible host has room for it.

use crate::api::{GpuVendor, JobSpec};

#[derive(Debug, Clone)]
pub struct HostView<'a> {
    pub name: &'a str,
    /// Online, enabled, not suspect.
    pub schedulable: bool,
    /// false until the first good probe: memory and GPUs are unknown, so
    /// [`HostView::could_fit`] assumes they would fit.
    pub probed: bool,
    pub slots: u32,
    pub reserve: u32,
    /// cpus held by our running jobs.
    pub used: u32,
    /// Busy cores that are not ours (see [`external_cores`]).
    pub external: u32,
    pub tags: &'a [String],
    /// GPUs jobs may use on this host.
    pub gpus: Vec<GpuView>,
    /// Physical RAM; 0 if the probe couldn't tell (then any `mem_mb` could fit).
    pub mem_total_mb: u64,
    /// RAM a new job can count on: the probed free memory minus what jobs
    /// started since then were promised (see [`mem_free_for_jobs`]).
    pub mem_free_mb: u64,
    /// Dedicated host: a job must require one of these tags.
    pub opt_in: Option<&'a [String]>,
    /// More runnable tasks than cores (see [`overloaded`]): no new jobs.
    pub overloaded: bool,
    /// Only used when no other eligible host has room.
    pub fallback: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuView {
    pub vendor: GpuVendor,
    /// Total memory; 0 if unknown (then any `gpu_mem_mb` could fit).
    pub mem_mb: u64,
    /// Idle: no job of ours on it, whole or shared, and not busy with other
    /// work. A job with whole GPUs needs idle ones.
    pub free: bool,
    /// Shared jobs may start here: no job of ours has it to itself, it isn't
    /// busy with other work, and no waiting job is holding it back.
    pub open: bool,
    /// Thousandths of it that our shared jobs hold.
    pub share_used: u32,
    /// Memory a new shared job can count on (see [`gpu_mem_room`]).
    /// Ignored when `mem_mb` is 0.
    pub mem_room_mb: u64,
}

/// A whole GPU, in thousandths.
pub const WHOLE_GPU: u32 = 1000;

impl GpuView {
    /// An idle GPU with nothing of ours on it.
    pub fn idle(vendor: GpuVendor, mem_mb: u64) -> GpuView {
        GpuView {
            vendor,
            mem_mb,
            free: true,
            open: true,
            share_used: 0,
            mem_room_mb: mem_mb,
        }
    }

    /// Does a GPU with `mem_mb` (0 = unknown) have at least `need_mb`?
    pub fn fits(mem_mb: u64, need_mb: u64) -> bool {
        mem_mb == 0 || mem_mb >= need_mb
    }

    fn has_mem(&self, mb: u64) -> bool {
        Self::fits(self.mem_mb, mb)
    }

    /// Could this GPU ever serve the job: the right vendor and big enough?
    /// A GPU of unknown vendor (from `gpus = N`) matches any vendor tag.
    fn suits(&self, d: &Demand) -> bool {
        self.has_mem(d.gpu_mem_mb)
            && d.gpu_vendor()
                .is_none_or(|v| self.vendor == v || self.vendor == GpuVendor::Unknown)
    }

    /// Is there room on it now for a shared job taking `share` thousandths
    /// and `d.gpu_mem_mb` of its memory?
    fn share_fits(&self, d: &Demand, share: u32) -> bool {
        self.open
            && self.suits(d)
            && self.share_used + share <= WHOLE_GPU
            && (self.mem_mb == 0 || self.mem_room_mb >= d.gpu_mem_mb)
    }
}

/// Memory on a GPU of `total_mb` that a new shared job can count on.
///
/// The probe shows what was in use (`probed_used_mb`, other work and ours),
/// but it is up to a probe interval old and a job that just started hasn't
/// allocated yet. So memory promised to our jobs that started since
/// (`unsettled_mb`, as with `--mem`) is added to it. And a job may not use
/// all it was promised yet, or only at its peak, so the GPU never counts as
/// having more room than what all our shared jobs on it were promised
/// (`promised_mb`) leaves: the larger of the two is taken as used.
pub fn gpu_mem_room(
    total_mb: u64,
    probed_used_mb: u64,
    unsettled_mb: u64,
    promised_mb: u64,
) -> u64 {
    total_mb.saturating_sub((probed_used_mb.saturating_add(unsettled_mb)).max(promised_mb))
}

/// The most GPUs of one vendor that suit the job (idle ones only if
/// `free_only`): a job's GPUs never mix vendors.
fn gpus_suiting(gpus: &[GpuView], d: &Demand, free_only: bool) -> u32 {
    let count = |v: GpuVendor| {
        gpus.iter()
            .filter(|g| g.vendor == v && g.suits(d) && (g.free || !free_only))
            .count() as u32
    };
    let mut vendors: Vec<GpuVendor> = gpus.iter().map(|g| g.vendor).collect();
    vendors.sort();
    vendors.dedup();
    vendors.into_iter().map(count).max().unwrap_or(0)
}

/// Pick the GPUs for a job that [`pick`] placed on this host, mark them
/// taken and return their positions, or None if they don't fit (then
/// nothing changes). See [`choose_gpus`].
pub fn take_gpus(gpus: &mut [GpuView], d: &Demand) -> Option<Vec<usize>> {
    let picked = choose_gpus(gpus, d)?;
    apply_gpus(gpus, &picked, d);
    Some(picked)
}

/// The positions of the GPUs a job would get, or None if they don't fit.
///
/// Whole GPUs: `d.gpus` idle ones that suit it, all of one vendor (the first
/// vendor in `gpus` order that has enough), in index order.
///
/// A shared job: the one GPU with room for it that is already the fullest
/// (most share held, then least memory left), so shared jobs pack together
/// and leave other GPUs idle for jobs that need whole ones.
pub fn choose_gpus(gpus: &[GpuView], d: &Demand) -> Option<Vec<usize>> {
    if let Some(share) = d.gpu_share {
        let (i, _) = gpus
            .iter()
            .enumerate()
            .filter(|(_, g)| g.share_fits(d, share))
            .min_by_key(|(i, g)| {
                (
                    std::cmp::Reverse(g.share_used + u32::from(!g.free)),
                    if g.mem_mb == 0 {
                        u64::MAX
                    } else {
                        g.mem_room_mb
                    },
                    *i,
                )
            })?;
        return Some(vec![i]);
    }
    if d.gpus == 0 {
        return Some(Vec::new());
    }
    let mut vendors: Vec<GpuVendor> = Vec::new();
    for g in gpus {
        if !vendors.contains(&g.vendor) {
            vendors.push(g.vendor);
        }
    }
    vendors.into_iter().find_map(|v| {
        let picked: Vec<usize> = gpus
            .iter()
            .enumerate()
            .filter(|(_, g)| g.vendor == v && g.free && g.suits(d))
            .map(|(i, _)| i)
            .take(d.gpus as usize)
            .collect();
        (picked.len() == d.gpus as usize).then_some(picked)
    })
}

/// Mark the GPUs at `picked` as taken by the job.
pub fn apply_gpus(gpus: &mut [GpuView], picked: &[usize], d: &Demand) {
    for &i in picked {
        let Some(g) = gpus.get_mut(i) else { continue };
        g.free = false;
        match d.gpu_share {
            Some(share) => {
                g.share_used += share;
                g.mem_room_mb = g.mem_room_mb.saturating_sub(d.gpu_mem_mb);
            }
            None => g.open = false,
        }
    }
}

/// How many jobs like `d` the GPUs in `gpus` could take at once, as far as
/// GPUs go (at most a few thousand). `u32::MAX` for a job without GPUs.
pub fn gpu_jobs_fit(gpus: &[GpuView], d: &Demand) -> u32 {
    if !d.uses_gpu() {
        return u32::MAX;
    }
    let mut left = gpus.to_vec();
    let mut n = 0;
    while n < 4096 && take_gpus(&mut left, d).is_some() {
        n += 1;
    }
    n
}

#[derive(Debug, Clone, Default)]
pub struct Demand<'a> {
    pub cpus: u32,
    /// Whole GPUs, each to itself.
    pub gpus: u32,
    /// A job that shares one GPU: its share in thousandths (0 when it only
    /// asked for GPU memory). `gpus` is then 0.
    pub gpu_share: Option<u32>,
    /// RAM the job needs free (0 = don't care).
    pub mem_mb: u64,
    /// GPU memory: whole GPUs must have at least this much in total; a
    /// shared job needs this much of its GPU's room (0 = any).
    pub gpu_mem_mb: u64,
    pub requires: &'a [String],
    /// Hosts this job already failed on; avoided while another host could run it.
    pub avoid: &'a [String],
}

impl<'a> Demand<'a> {
    /// What the scheduler needs to know about a job.
    pub fn of(spec: &'a JobSpec, avoid: &'a [String]) -> Demand<'a> {
        Demand {
            cpus: spec.cpus(),
            gpus: spec.gpus(),
            gpu_share: spec.gpu_share_milli(),
            mem_mb: spec.mem_mb(),
            gpu_mem_mb: spec.gpu_mem_mb(),
            requires: &spec.requires,
            avoid,
        }
    }

    /// The GPU vendor a tag in `requires` asks for (`nvidia`, `amd`).
    pub fn gpu_vendor(&self) -> Option<GpuVendor> {
        self.requires.iter().find_map(|t| GpuVendor::from_tag(t))
    }

    /// Does it need a GPU, whole or shared?
    pub fn uses_gpu(&self) -> bool {
        self.gpus > 0 || self.gpu_share.is_some()
    }
}

impl HostView<'_> {
    pub fn capacity(&self) -> u32 {
        self.slots.saturating_sub(self.reserve)
    }

    /// Slots free for new jobs: none while overloaded.
    pub fn free(&self) -> u32 {
        if self.overloaded {
            return 0;
        }
        self.capacity()
            .saturating_sub(self.used)
            .saturating_sub(self.external)
    }

    /// Free GPUs, of any vendor or size.
    pub fn gpus_free(&self) -> u32 {
        self.gpus.iter().filter(|g| g.free).count() as u32
    }

    /// Leave room for jobs that are waiting for this host: `cpus` more in
    /// use, `mem_mb` less free, and `gpus` GPUs held back (see
    /// [`HostView::hold_back_gpus`]).
    pub fn hold_back(&mut self, cpus: u32, gpus: u32, mem_mb: u64) {
        self.used = self.used.saturating_add(cpus);
        self.mem_free_mb = self.mem_free_mb.saturating_sub(mem_mb);
        self.hold_back_gpus(gpus);
    }

    /// Keep `n` GPUs for waiting jobs: no new job starts on them. Idle ones
    /// first, biggest first (so a waiting job that needs a big GPU keeps
    /// it); then the ones our shared jobs use least, which drain as those
    /// jobs end instead of taking on new ones, so a job that needs a whole
    /// GPU gets one even while shared jobs keep coming.
    pub fn hold_back_gpus(&mut self, n: u32) {
        if n == 0 {
            return;
        }
        let mut open: Vec<&mut GpuView> = self.gpus.iter_mut().filter(|g| g.open).collect();
        open.sort_by_key(|g| {
            let idle_mem = if g.free { g.mem_mb } else { 0 };
            (!g.free, std::cmp::Reverse(idle_mem), g.share_used)
        });
        for g in open.into_iter().take(n as usize) {
            g.free = false;
            g.open = false;
        }
    }

    pub fn matches(&self, d: &Demand) -> bool {
        d.requires.iter().all(|t| self.tags.contains(t))
            && self
                .opt_in
                .is_none_or(|o| d.requires.iter().any(|t| o.contains(t)))
    }

    fn mem_could_fit(&self, mb: u64) -> bool {
        !self.probed || self.mem_total_mb == 0 || self.mem_total_mb >= mb
    }

    fn gpus_could_fit(&self, d: &Demand) -> bool {
        if !self.probed {
            return true;
        }
        if d.gpu_share.is_some() {
            return self.gpus.iter().any(|g| g.suits(d));
        }
        gpus_suiting(&self.gpus, d, false) >= d.gpus
    }

    /// Room on its GPUs for the job right now.
    fn gpus_have_room(&self, d: &Demand) -> bool {
        match d.gpu_share {
            Some(share) => self.gpus.iter().any(|g| g.share_fits(d, share)),
            None => gpus_suiting(&self.gpus, d, true) >= d.gpus,
        }
    }

    /// Could this host ever run the job (ignoring current load and state)?
    pub fn could_fit(&self, d: &Demand) -> bool {
        self.matches(d)
            && self.capacity() >= d.cpus.max(1)
            && self.mem_could_fit(d.mem_mb)
            && self.gpus_could_fit(d)
    }

    /// Does the job fit right now?
    fn has_room(&self, d: &Demand) -> bool {
        self.schedulable
            && self.matches(d)
            && self.free() >= d.cpus.max(1)
            && self.mem_free_mb >= d.mem_mb
            && self.gpus_have_room(d)
    }

    fn score(&self, cpus: u32) -> f64 {
        (self.used + self.external + cpus) as f64 / self.capacity().max(1) as f64
    }
}

/// Least CPU pressure (`some avg10`, in percent) that confirms a load above
/// the core count is tasks waiting for a CPU. Load also counts tasks stuck
/// on disk or network I/O (a hung NFS mount can push it to 50 on an idle
/// CPU); those leave the pressure near 0. A host with all its cores busy and
/// a short run queue sits around 5-15%; one with twice as many runnable
/// tasks as cores is near 100%.
pub const OVERLOAD_PRESSURE: f64 = 20.0;

/// Is a host oversubscribed: more runnable tasks than cores?
///
/// True when the 1-minute load is above the core count and, where the kernel
/// reports CPU pressure (Linux PSI; not WSL1 or Windows), the pressure is at
/// least [`OVERLOAD_PRESSURE`]. Without a load average (Windows) it is never
/// overloaded; busy cores are all lb has there.
///
/// It doesn't flap: load1 is a one-minute moving average, so it crosses the
/// core count slowly and takes a minute or more to fall back under it once
/// the excess work ends, which is the settling time we want. Near the
/// threshold the cores are all busy anyway, so busy-core accounting already
/// leaves no free slots and it doesn't matter which side of it the load is.
/// Pressure alone is not used as a trigger: its 10-second average swings
/// with every burst, as often as the probe runs.
pub fn overloaded(cores: u32, load1: Option<f64>, cpu_pressure: Option<f64>) -> bool {
    load1.is_some_and(|l| l > cores as f64) && cpu_pressure.is_none_or(|p| p >= OVERLOAD_PRESSURE)
}

/// Busy cores that aren't ours: probed busy minus our running cpus, rounded
/// down (so fractional noise is ignored) and never below zero.
pub fn external_cores(probed_busy: f64, ours: u32) -> u32 {
    (probed_busy - ours as f64).max(0.0).floor() as u32
}

/// RAM a new job can count on: the probed free memory minus the memory
/// promised to our jobs that the probe doesn't show yet.
///
/// A probe sees the memory of the jobs that were running while it ran, but
/// a job that just started hasn't allocated much yet, and probes are up to
/// `probe_interval_secs` old. So the daemon keeps each `--mem` job's amount
/// as *unsettled* until a probe that began at least a settle time after the
/// job started has finished, and passes their sum here. After that the probe
/// is trusted to include the job, so its memory isn't counted twice.
/// Memory of jobs that finished since the probe is not given back early: the
/// next probe shows it free again.
pub fn mem_free_for_jobs(probed_free_mb: u64, unsettled_mb: u64) -> u64 {
    probed_free_mb.saturating_sub(unsettled_mb)
}

/// Is there any configured host that could ever run this job?
pub fn placeable(hosts: &[HostView], d: &Demand) -> bool {
    hosts.iter().any(|h| h.could_fit(d))
}

/// Why no host could ever run this job, naming the first requirement that
/// rules out every host and the closest any host comes to it.
pub fn unplaceable_reason(hosts: &[HostView], d: &Demand) -> String {
    let cpus = d.cpus.max(1);
    let mut left: Vec<&HostView> = hosts.iter().filter(|h| h.matches(d)).collect();
    if left.is_empty() {
        return format!("no configured host has tags {:?}", d.requires);
    }
    let what = if d.requires.is_empty() {
        "no host".to_string()
    } else {
        format!("no host with tags {:?}", d.requires)
    };
    let best = |hs: &[&HostView], f: &dyn Fn(&HostView) -> u64| {
        hs.iter()
            .max_by_key(|h| f(h))
            .map(|h| (f(h), h.name.to_string()))
            .unwrap_or_default()
    };
    let before = left.clone();
    left.retain(|h| h.capacity() >= cpus);
    if left.is_empty() {
        let (n, host) = best(&before, &|h| h.capacity() as u64);
        return format!("{what} has {cpus} slot(s) (the most is {n} on {host})");
    }
    let before = left.clone();
    left.retain(|h| h.mem_could_fit(d.mem_mb));
    if left.is_empty() {
        let (mb, host) = best(&before, &|h| h.mem_total_mb);
        return format!(
            "{what} has {} of RAM (the most is {} on {host})",
            fmt_mb(d.mem_mb),
            fmt_mb(mb)
        );
    }
    let before = left.clone();
    left.retain(|h| h.gpus_could_fit(d));
    let kind = match d.gpu_vendor() {
        Some(v) => format!("{} GPU", v.as_str()),
        None => "GPU".to_string(),
    };
    if left.is_empty() {
        let any_size = Demand {
            gpu_mem_mb: 0,
            ..d.clone()
        };
        if d.gpu_mem_mb > 0 && before.iter().any(|h| h.gpus_could_fit(&any_size)) {
            let (mb, host) = best(&before, &|h| {
                h.gpus
                    .iter()
                    .filter(|g| g.suits(&any_size))
                    .map(|g| g.mem_mb)
                    .max()
                    .unwrap_or(0)
            });
            let biggest = if mb == 0 {
                "none has a GPU".to_string()
            } else {
                format!("the biggest GPU is {} on {host}", fmt_mb(mb))
            };
            if d.gpu_share.is_some() {
                return format!(
                    "{what} has a {kind} with {} of memory ({biggest})",
                    fmt_mb(d.gpu_mem_mb)
                );
            }
            return format!(
                "{what} has {} {kind}(s) with {} of memory each ({biggest})",
                d.gpus,
                fmt_mb(d.gpu_mem_mb)
            );
        }
        if d.gpu_share.is_some() {
            return format!("{what} has a {kind}");
        }
        let (n, host) = best(&before, &|h| gpus_suiting(&h.gpus, &any_size, false) as u64);
        return format!(
            "{what} has {} {kind}(s) (the most is {n} on {host})",
            d.gpus
        );
    }
    "a host could run it".to_string()
}

/// `512M`, `4G`, `1.5G`.
pub fn fmt_mb(mb: u64) -> String {
    if mb < 1024 {
        format!("{mb}M")
    } else if mb.is_multiple_of(1024) {
        format!("{}G", mb / 1024)
    } else {
        format!("{:.1}G", mb as f64 / 1024.0)
    }
}

/// Pick the host for one job, or None if it has to wait.
pub fn pick(hosts: &[HostView], d: &Demand) -> Option<usize> {
    let cpus = d.cpus.max(1);
    let candidates = |avoid: &[String]| {
        hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| h.has_room(d))
            .filter(|(_, h)| !avoid.iter().any(|a| a == h.name))
            .min_by(|(_, a), (_, b)| {
                a.fallback
                    .cmp(&b.fallback)
                    .then(a.score(cpus).total_cmp(&b.score(cpus)))
                    .then(b.capacity().cmp(&a.capacity()))
                    .then(a.name.cmp(b.name))
            })
            .map(|(i, _)| i)
    };
    if let Some(i) = candidates(d.avoid) {
        return Some(i);
    }
    // Only fall back to an avoided host if no other host could ever take it.
    let others_could = hosts
        .iter()
        .any(|h| !d.avoid.iter().any(|a| a == h.name) && h.could_fit(d));
    if others_could { None } else { candidates(&[]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct H {
        name: &'static str,
        slots: u32,
        reserve: u32,
        external: u32,
        up: bool,
        tags: Vec<String>,
        used: u32,
        gpus: Vec<GpuView>,
        mem_total: u64,
        mem_free: u64,
        probed: bool,
        opt_in: Option<Vec<String>>,
        overloaded: bool,
        fallback: bool,
    }

    fn h(name: &'static str, slots: u32) -> H {
        H {
            name,
            slots,
            reserve: 0,
            external: 0,
            up: true,
            tags: vec!["linux".into()],
            used: 0,
            gpus: Vec::new(),
            mem_total: 0,
            mem_free: 0,
            probed: true,
            opt_in: None,
            overloaded: false,
            fallback: false,
        }
    }

    /// `n` free GPUs with `mb` of memory each.
    fn gpus(n: usize, mb: u64) -> Vec<GpuView> {
        vec![GpuView::idle(GpuVendor::Nvidia, mb); n]
    }

    fn views(hs: &[H]) -> Vec<HostView<'_>> {
        hs.iter()
            .map(|x| HostView {
                name: x.name,
                schedulable: x.up,
                probed: x.probed,
                slots: x.slots,
                reserve: x.reserve,
                used: x.used,
                external: x.external,
                tags: &x.tags,
                gpus: x.gpus.clone(),
                mem_total_mb: x.mem_total,
                mem_free_mb: x.mem_free,
                opt_in: x.opt_in.as_deref(),
                overloaded: x.overloaded,
                fallback: x.fallback,
            })
            .collect()
    }

    /// Place `n` jobs one after another (none finish) and count per host.
    fn place(hs: &mut [H], n: usize, d: &Demand) -> Vec<u32> {
        let mut counts = vec![0; hs.len()];
        for _ in 0..n {
            let i = pick(&views(hs), d).expect("a host has room");
            hs[i].used += d.cpus.max(1);
            hs[i].mem_free -= d.mem_mb;
            take_gpus(&mut hs[i].gpus, d).expect("GPUs fit");
            counts[i] += 1;
        }
        counts
    }

    fn one() -> Demand<'static> {
        Demand {
            cpus: 1,
            ..Default::default()
        }
    }

    #[test]
    fn fills_my_machines_exactly_to_capacity() {
        let mut hs = vec![h("server", 8), h("pc", 16), h("laptop", 22)];
        hs[0].reserve = 1;
        let counts = place(&mut hs, 45, &one());
        assert_eq!(counts, vec![7, 16, 22]);
        assert!(pick(&views(&hs), &one()).is_none(), "all full: job waits");
    }

    #[test]
    fn partial_load_is_proportional() {
        let mut hs = vec![h("a", 7), h("b", 16), h("c", 22)];
        for n in [5usize, 9, 15, 30] {
            for x in hs.iter_mut() {
                x.used = 0;
            }
            let counts = place(&mut hs, n, &one());
            for (i, x) in hs.iter().enumerate() {
                let ideal = n as f64 * x.slots as f64 / 45.0;
                assert!(
                    (counts[i] as f64 - ideal).abs() <= 1.0,
                    "n={n}: {} got {} want ~{ideal:.1}",
                    x.name,
                    counts[i]
                );
            }
        }
    }

    #[test]
    fn two_to_one_split() {
        let mut hs = vec![h("big", 2), h("small", 1)];
        assert_eq!(place(&mut hs, 3, &one()), vec![2, 1]);
    }

    #[test]
    fn skips_offline_and_busy_hosts() {
        let mut hs = vec![h("off", 32), h("busy", 16), h("ok", 4)];
        hs[0].up = false;
        hs[1].external = 16;
        assert_eq!(place(&mut hs, 4, &one()), vec![0, 0, 4]);
        assert!(pick(&views(&hs), &one()).is_none());
    }

    #[test]
    fn external_load_shifts_work_away() {
        let mut hs = vec![h("a", 8), h("b", 8)];
        hs[0].external = 6;
        assert_eq!(place(&mut hs, 8, &one()), vec![1, 7]);
    }

    #[test]
    fn respects_requires_tags_and_cpus() {
        let mut hs = vec![h("lin", 8), h("win", 8)];
        hs[1].tags = vec!["windows".into(), "gpu".into()];
        let req = vec!["windows".to_string()];
        let d = Demand {
            cpus: 2,
            requires: &req,
            ..Default::default()
        };
        assert_eq!(place(&mut hs, 4, &d), vec![0, 4]);
        assert!(pick(&views(&hs), &d).is_none());
        let big = Demand {
            cpus: 9,
            ..Default::default()
        };
        assert!(!placeable(&views(&hs), &big));
        let nope = vec!["mac".to_string()];
        let d = Demand {
            cpus: 1,
            requires: &nope,
            ..Default::default()
        };
        assert!(!placeable(&views(&hs), &d));
    }

    #[test]
    fn avoids_failed_host_unless_it_is_the_only_one() {
        let hs = vec![h("broken", 8), h("ok", 1)];
        let avoid = vec!["broken".to_string()];
        let d = Demand {
            cpus: 1,
            avoid: &avoid,
            ..Default::default()
        };
        assert_eq!(pick(&views(&hs), &d), Some(1));
        let mut hs2 = vec![h("broken", 8), h("ok", 1)];
        hs2[1].used = 1;
        assert_eq!(pick(&views(&hs2), &d), None, "wait for ok to free up");
        let only = vec![h("broken", 8)];
        assert_eq!(pick(&views(&only), &d), Some(0));
    }

    #[test]
    fn gpu_jobs_take_whole_free_gpus() {
        let mut hs = vec![h("cpu-only", 32), h("pc", 16), h("colab", 2)];
        hs[1].gpus = gpus(1, 8192);
        hs[2].gpus = gpus(1, 15360);
        let d = Demand {
            cpus: 1,
            gpus: 1,
            ..Default::default()
        };
        // One job per free GPU, never on the host without one.
        assert_eq!(place(&mut hs, 2, &d), vec![0, 1, 1]);
        assert!(pick(&views(&hs), &d).is_none(), "both GPUs held: wait");
        assert!(placeable(&views(&hs), &d));
        // CPU jobs still go anywhere.
        assert!(pick(&views(&hs), &one()).is_some());
        let two = Demand {
            cpus: 1,
            gpus: 2,
            ..Default::default()
        };
        assert!(!placeable(&views(&hs), &two), "no host has 2 GPUs");
    }

    fn gpu(vendor: GpuVendor, mem_mb: u64) -> GpuView {
        GpuView::idle(vendor, mem_mb)
    }

    #[test]
    fn vendor_tags_pick_that_vendors_gpus_and_jobs_never_mix_them() {
        use GpuVendor::{Amd, Nvidia};
        // A mixed box: one NVIDIA and two AMD GPUs; tags as the daemon sets them.
        let mut hs = vec![h("mixed", 16), h("green", 16)];
        hs[0].tags = vec!["linux".into(), "gpu".into(), "nvidia".into(), "amd".into()];
        hs[0].gpus = vec![gpu(Nvidia, 8 * G), gpu(Amd, 16 * G), gpu(Amd, 16 * G)];
        hs[1].tags = vec!["linux".into(), "gpu".into(), "nvidia".into()];
        hs[1].gpus = vec![gpu(Nvidia, 24 * G)];
        let amd = vec!["amd".to_string()];
        let d = |n, requires| Demand {
            cpus: 1,
            gpus: n,
            requires,
            ..Default::default()
        };
        // Two AMD GPUs for one job: only the mixed box, and its AMD pair.
        let mut v = views(&hs);
        assert_eq!(pick(&v, &d(2, &amd)), Some(0));
        assert_eq!(take_gpus(&mut v[0].gpus, &d(2, &amd)), Some(vec![1, 2]));
        assert!(pick(&v, &d(1, &amd)).is_none(), "both AMD GPUs taken");
        // Three GPUs exist there, but not three of one vendor.
        assert!(!placeable(&views(&hs), &d(3, &[])));
        assert_eq!(
            unplaceable_reason(&views(&hs), &d(3, &[])),
            "no host has 3 GPU(s) (the most is 2 on mixed)"
        );
        // Without a vendor tag the first vendor with enough free GPUs serves it.
        let mut g = hs[0].gpus.clone();
        assert_eq!(take_gpus(&mut g, &d(1, &[])), Some(vec![0]));
        assert_eq!(take_gpus(&mut g, &d(2, &[])), Some(vec![1, 2]));
        assert_eq!(take_gpus(&mut g, &d(1, &[])), None);
        // How many jobs fit, as `shard --auto` counts them.
        assert_eq!(gpu_jobs_fit(&hs[0].gpus, &d(1, &[])), 3);
        assert_eq!(gpu_jobs_fit(&hs[0].gpus, &d(2, &[])), 1);
        assert_eq!(gpu_jobs_fit(&hs[0].gpus, &d(1, &amd)), 2);
        assert_eq!(gpu_jobs_fit(&hs[0].gpus, &d(0, &amd)), u32::MAX);
        // A vendor no host has.
        hs[0].tags.retain(|t| t != "amd");
        hs[0].gpus.truncate(1);
        assert_eq!(
            unplaceable_reason(&views(&hs), &d(1, &amd)),
            "no configured host has tags [\"amd\"]"
        );
        // A host tagged amd by hand whose GPUs no probe identified: they count.
        hs[1].tags.push("amd".into());
        hs[1].gpus = vec![gpu(GpuVendor::Unknown, 0)];
        assert_eq!(pick(&views(&hs), &d(1, &amd)), Some(1));
    }

    #[test]
    fn vendor_and_gpu_mem_together_name_the_biggest_of_that_vendor() {
        use GpuVendor::{Amd, Nvidia};
        let mut hs = vec![h("box", 8)];
        hs[0].tags = vec!["linux".into(), "nvidia".into(), "amd".into()];
        hs[0].gpus = vec![gpu(Nvidia, 24 * G), gpu(Amd, 16 * G)];
        let amd = vec!["amd".to_string()];
        let d = Demand {
            cpus: 1,
            gpus: 1,
            gpu_mem_mb: 20 * G,
            requires: &amd,
            ..Default::default()
        };
        assert!(!placeable(&views(&hs), &d), "the 24G GPU is NVIDIA");
        assert_eq!(
            unplaceable_reason(&views(&hs), &d),
            "no host with tags [\"amd\"] has 1 amd GPU(s) with 20G of memory each (the biggest GPU is 16G on box)"
        );
    }

    fn shared(share: u32, gpu_mem_mb: u64) -> Demand<'static> {
        Demand {
            cpus: 1,
            gpu_share: Some(share),
            gpu_mem_mb,
            ..Default::default()
        }
    }

    fn whole(n: u32) -> Demand<'static> {
        Demand {
            cpus: 1,
            gpus: n,
            ..Default::default()
        }
    }

    #[test]
    fn shared_jobs_pack_onto_one_gpu_and_leave_the_others_idle() {
        let mut hs = vec![h("pc", 16)];
        hs[0].gpus = gpus(2, 8 * G);
        // Two half-GPU jobs share GPU 0; GPU 1 stays idle for a whole-GPU job.
        let mut g = hs[0].gpus.clone();
        assert_eq!(take_gpus(&mut g, &shared(500, 0)), Some(vec![0]));
        assert_eq!(take_gpus(&mut g, &shared(500, 0)), Some(vec![0]));
        assert_eq!((g[0].share_used, g[0].free, g[1].free), (1000, false, true));
        assert_eq!(take_gpus(&mut g, &whole(1)), Some(vec![1]));
        assert_eq!(
            take_gpus(&mut g, &shared(1, 0)),
            None,
            "GPU 0 full, GPU 1 whole"
        );
        // A whole-GPU job never lands next to a shared one.
        let mut g = hs[0].gpus.clone();
        take_gpus(&mut g, &shared(250, 0)).unwrap();
        take_gpus(&mut g, &whole(1)).unwrap();
        assert_eq!(take_gpus(&mut g, &whole(1)), None);
        assert!(take_gpus(&mut g, &shared(750, 0)).is_some(), "fills GPU 0");
        // Through pick(): it counts as room on the host.
        hs[0].gpus = g;
        assert!(pick(&views(&hs), &shared(1, 0)).is_none());
        assert!(placeable(&views(&hs), &shared(1, 0)));
    }

    #[test]
    fn gpu_mem_only_jobs_pack_by_free_memory() {
        let mut hs = vec![h("pc", 16)];
        // An 8G GPU on which other work already holds 1G.
        let mut g = GpuView::idle(GpuVendor::Nvidia, 8 * G);
        g.mem_room_mb = gpu_mem_room(8 * G, G, 0, 0);
        hs[0].gpus = vec![g];
        let d = shared(0, 3 * G);
        assert_eq!(gpu_jobs_fit(&hs[0].gpus, &d), 2, "7G room: two 3G jobs");
        assert_eq!(place(&mut hs, 2, &d), vec![2]);
        assert!(pick(&views(&hs), &d).is_none(), "1G left");
        assert!(pick(&views(&hs), &shared(0, G)).is_some());
        assert!(placeable(&views(&hs), &d), "fits once one ends");
        // Bigger than the GPU: refused, with the biggest GPU named.
        let huge = shared(500, 16 * G);
        assert!(!placeable(&views(&hs), &huge));
        assert_eq!(
            unplaceable_reason(&views(&hs), &huge),
            "no host has a GPU with 16G of memory (the biggest GPU is 8G on pc)"
        );
        assert_eq!(
            unplaceable_reason(&views(&[h("cpu", 4)]), &shared(500, 0)),
            "no host has a GPU"
        );
        // A GPU of unknown size: memory can't be checked, shares still count.
        let mut g = vec![GpuView::idle(GpuVendor::Unknown, 0)];
        assert_eq!(take_gpus(&mut g, &shared(600, 99 * G)), Some(vec![0]));
        assert_eq!(take_gpus(&mut g, &shared(600, 0)), None);
        assert_eq!(
            gpu_jobs_fit(&[GpuView::idle(GpuVendor::Unknown, 0)], &shared(0, G)),
            4096
        );
    }

    #[test]
    fn gpu_mem_room_takes_the_larger_of_probe_and_promises() {
        // Probe saw 2G used, a job that started since was promised 3G.
        assert_eq!(gpu_mem_room(8 * G, 2 * G, 3 * G, 3 * G), 3 * G);
        // Jobs promised 6G but use 1G so far: still count 6G.
        assert_eq!(gpu_mem_room(8 * G, G, 0, 6 * G), 2 * G);
        // A game took 7G on top of our settled 1G job.
        assert_eq!(gpu_mem_room(8 * G, 8 * G, 0, G), 0);
        assert_eq!(gpu_mem_room(8 * G, 9 * G, 0, 0), 0);
    }

    #[test]
    fn a_waiting_whole_gpu_job_drains_a_shared_gpu() {
        // Both GPUs have shared jobs; a whole-GPU job waits for one.
        let mut hs = vec![h("pc", 16)];
        hs[0].gpus = gpus(2, 8 * G);
        let mut g = hs[0].gpus.clone();
        take_gpus(&mut g, &shared(500, 0)).unwrap();
        g[1] = g[0];
        g[1].share_used = 250;
        hs[0].gpus = g;
        assert!(pick(&views(&hs), &whole(1)).is_none());
        let mut v = views(&hs);
        v[0].hold_back_gpus(1);
        // The least-used GPU (1) is held back: new shared jobs go to GPU 0.
        assert_eq!((v[0].gpus[0].open, v[0].gpus[1].open), (true, false));
        let mut gg = v[0].gpus.clone();
        assert_eq!(take_gpus(&mut gg, &shared(500, 0)), Some(vec![0]));
        assert_eq!(take_gpus(&mut gg, &shared(250, 0)), None, "GPU 1 drains");
        // An idle GPU is held back before a shared one, biggest first.
        let mut hs = vec![h("pc", 16)];
        hs[0].gpus = vec![
            GpuView::idle(GpuVendor::Nvidia, 8 * G),
            GpuView::idle(GpuVendor::Nvidia, 8 * G),
        ];
        take_gpus(&mut hs[0].gpus, &shared(100, 0)).unwrap();
        let mut v = views(&hs);
        v[0].hold_back_gpus(1);
        assert_eq!((v[0].gpus[0].open, v[0].gpus[1].open), (true, false));
        assert_eq!(v[0].gpus_free(), 0);
        v[0].hold_back_gpus(5);
        assert!(v[0].gpus.iter().all(|g| !g.open));
    }

    #[test]
    fn dedicated_hosts_only_take_jobs_that_ask_for_them() {
        let mut hs = vec![h("pc", 1), h("colab", 8)];
        hs[1].tags = vec!["linux".into(), "colab".into(), "gpu".into()];
        hs[1].opt_in = Some(vec!["colab".into()]);
        hs[1].gpus = gpus(1, 15360);
        // Plain jobs fill pc and then wait rather than spend Colab credits.
        assert_eq!(place(&mut hs, 1, &one()), vec![1, 0]);
        assert!(pick(&views(&hs), &one()).is_none());
        let gpu = Demand {
            cpus: 1,
            gpus: 1,
            ..Default::default()
        };
        assert!(
            !placeable(&views(&hs), &gpu),
            "pc has no GPU, colab not asked for"
        );
        let req = vec!["colab".to_string()];
        let d = Demand {
            cpus: 1,
            gpus: 1,
            requires: &req,
            ..Default::default()
        };
        assert_eq!(pick(&views(&hs), &d), Some(1));
        let req = vec!["gpu".to_string()];
        let d = Demand {
            requires: &req,
            ..one()
        };
        assert!(
            !placeable(&views(&hs), &d),
            "gpu is not one of its own tags"
        );
    }

    fn mem(mb: u64) -> Demand<'static> {
        Demand {
            cpus: 1,
            mem_mb: mb,
            ..Default::default()
        }
    }

    const G: u64 = 1024;

    #[test]
    fn memory_limits_how_many_jobs_a_host_takes() {
        // pc: 8 free slots but 5.5G free; eight 2G jobs must not all go there.
        let mut hs = vec![h("pc", 8)];
        hs[0].mem_total = 16 * G;
        hs[0].mem_free = 5 * G + G / 2;
        assert_eq!(place(&mut hs, 2, &mem(2 * G)), vec![2]);
        assert!(pick(&views(&hs), &mem(2 * G)).is_none(), "1.5G left: wait");
        assert!(
            placeable(&views(&hs), &mem(2 * G)),
            "it fits once memory frees"
        );
        // Jobs that don't ask for memory still use the free slots.
        assert_eq!(place(&mut hs, 6, &one()), vec![6]);
        // A smaller job still fits in what is left.
        assert_eq!(pick(&views(&hs), &mem(G)), None, "no slots left");
        hs[0].used = 0;
        assert_eq!(pick(&views(&hs), &mem(G)), Some(0));
    }

    #[test]
    fn memory_jobs_go_where_the_memory_is() {
        let mut hs = vec![h("pc", 16), h("laptop", 22)];
        hs[0].mem_total = 16 * G;
        hs[0].mem_free = 5 * G + G / 2;
        hs[1].mem_total = 32 * G;
        hs[1].mem_free = 17 * G;
        // Eight 2G jobs: pc can only hold two, the rest go to the laptop.
        assert_eq!(place(&mut hs, 8, &mem(2 * G)), vec![2, 6]);
        assert!(
            pick(&views(&hs), &mem(2 * G)).is_some(),
            "laptop has 5G left"
        );
    }

    #[test]
    fn job_bigger_than_any_host_is_unplaceable() {
        let mut hs = vec![h("pc", 16), h("server", 8)];
        hs[0].mem_total = 16 * G;
        hs[1].mem_total = 24 * G;
        let d = mem(64 * G);
        assert!(!placeable(&views(&hs), &d));
        assert_eq!(
            unplaceable_reason(&views(&hs), &d),
            "no host has 64G of RAM (the most is 24G on server)"
        );
        // A host whose total is unknown, or that hasn't been probed, might fit.
        hs[0].mem_total = 0;
        assert!(placeable(&views(&hs), &d));
        hs[0].mem_total = 16 * G;
        hs[0].probed = false;
        assert!(placeable(&views(&hs), &d));
    }

    #[test]
    fn gpu_mem_picks_only_big_enough_gpus() {
        let mut hs = vec![h("pc", 16), h("laptop", 22), h("big", 4)];
        hs[0].gpus = gpus(1, 8 * G);
        hs[1].gpus = gpus(1, 6 * G);
        hs[2].gpus = gpus(1, 15 * G);
        let d = Demand {
            cpus: 1,
            gpus: 1,
            gpu_mem_mb: 10 * G,
            ..Default::default()
        };
        // Only the 15G GPU qualifies, even though the laptop has more free slots.
        assert_eq!(place(&mut hs, 1, &d), vec![0, 0, 1]);
        assert!(pick(&views(&hs), &d).is_none(), "the 15G GPU is held: wait");
        assert!(placeable(&views(&hs), &d));
        // Without --gpu-mem the smaller GPUs are fine.
        let any = Demand {
            gpu_mem_mb: 0,
            ..d.clone()
        };
        assert!(pick(&views(&hs), &any).is_some());
        let huge = Demand {
            gpu_mem_mb: 16 * G,
            ..d.clone()
        };
        assert!(!placeable(&views(&hs), &huge));
        assert_eq!(
            unplaceable_reason(&views(&hs), &huge),
            "no host has 1 GPU(s) with 16G of memory each (the biggest GPU is 15G on big)"
        );
    }

    #[test]
    fn gpu_mem_counts_per_gpu_on_mixed_hosts() {
        let mut hs = vec![h("mixed", 8)];
        hs[0].gpus = vec![
            GpuView::idle(GpuVendor::Nvidia, 6 * G),
            GpuView::idle(GpuVendor::Nvidia, 16 * G),
        ];
        let d = |n, gpu_mem_mb| Demand {
            cpus: 1,
            gpus: n,
            gpu_mem_mb,
            ..Default::default()
        };
        assert_eq!(pick(&views(&hs), &d(1, 10 * G)), Some(0));
        assert_eq!(pick(&views(&hs), &d(2, 6 * G)), Some(0));
        assert!(!placeable(&views(&hs), &d(2, 10 * G)), "only one 16G GPU");
        hs[0].gpus[1].free = false;
        hs[0].gpus[1].open = false;
        assert!(
            pick(&views(&hs), &d(1, 10 * G)).is_none(),
            "6G one is free, too small"
        );
        assert_eq!(pick(&views(&hs), &d(1, 0)), Some(0));
        // A GPU of unknown size (configured but not seen by nvidia-smi) might fit.
        hs[0].gpus[0].mem_mb = 0;
        assert_eq!(pick(&views(&hs), &d(1, 10 * G)), Some(0));
    }

    #[test]
    fn unplaceable_reasons_name_the_missing_requirement() {
        let mut hs = vec![h("a", 4), h("b", 8)];
        hs[1].gpus = gpus(1, 8 * G);
        let v = views(&hs);
        let req = vec!["mac".to_string()];
        let tagged = Demand {
            requires: &req,
            ..one()
        };
        assert_eq!(
            unplaceable_reason(&v, &tagged),
            "no configured host has tags [\"mac\"]"
        );
        let cpus = Demand {
            cpus: 16,
            ..Default::default()
        };
        assert_eq!(
            unplaceable_reason(&v, &cpus),
            "no host has 16 slot(s) (the most is 8 on b)"
        );
        let lin = vec!["linux".to_string()];
        let gpus2 = Demand {
            cpus: 1,
            gpus: 2,
            requires: &lin,
            ..Default::default()
        };
        assert_eq!(
            unplaceable_reason(&v, &gpus2),
            "no host with tags [\"linux\"] has 2 GPU(s) (the most is 1 on b)"
        );
    }

    #[test]
    fn hold_back_keeps_room_and_the_biggest_gpus() {
        let mut hs = vec![h("mixed", 8)];
        hs[0].mem_free = 8 * G;
        hs[0].gpus = vec![
            GpuView::idle(GpuVendor::Nvidia, 6 * G),
            GpuView::idle(GpuVendor::Nvidia, 16 * G),
            GpuView::idle(GpuVendor::Nvidia, 8 * G),
        ];
        let mut v = views(&hs);
        v[0].hold_back(6, 1, 6 * G);
        assert_eq!((v[0].used, v[0].mem_free_mb), (6, 2 * G));
        let free: Vec<u64> = v[0]
            .gpus
            .iter()
            .filter(|g| g.free)
            .map(|g| g.mem_mb)
            .collect();
        assert_eq!(free, vec![6 * G, 8 * G], "the 16G GPU is held back");
        assert!(
            pick(&v, &mem(4 * G)).is_none(),
            "only 2G left after the claim"
        );
        assert_eq!(pick(&v, &mem(2 * G)), Some(0));
        v[0].hold_back(0, 5, 99 * G);
        assert_eq!((v[0].gpus_free(), v[0].mem_free_mb), (0, 0));
    }

    #[test]
    fn memory_math_and_formatting() {
        assert_eq!(mem_free_for_jobs(5632, 4096), 1536);
        assert_eq!(mem_free_for_jobs(1000, 4096), 0);
        assert_eq!(fmt_mb(512), "512M");
        assert_eq!(fmt_mb(4096), "4G");
        assert_eq!(fmt_mb(1536), "1.5G");
    }

    #[test]
    fn external_core_math() {
        assert_eq!(external_cores(0.6, 0), 0);
        assert_eq!(external_cores(3.0, 5), 0);
        assert_eq!(external_cores(5.6, 2), 3);
        assert_eq!(external_cores(2.4, 2), 0);
        assert_eq!(external_cores(16.0, 0), 16);
    }

    #[test]
    fn overload_needs_load_above_cores_and_pressure() {
        // The incident: load 17 on 8 cores, the CPU contended.
        assert!(overloaded(8, Some(17.0), Some(93.0)));
        // No PSI (WSL1): the load alone decides.
        assert!(overloaded(8, Some(8.5), None));
        // Load at or under the core count is not overload.
        assert!(!overloaded(8, Some(8.0), Some(100.0)));
        assert!(!overloaded(8, Some(3.0), None));
        // High load from tasks stuck on I/O: the CPU isn't contended.
        assert!(!overloaded(8, Some(50.0), Some(2.0)));
        assert!(overloaded(8, Some(9.0), Some(OVERLOAD_PRESSURE)));
        // Pressure alone (load1 still catching up) doesn't trigger it.
        assert!(!overloaded(8, Some(6.0), Some(80.0)));
        // No load average (Windows): never.
        assert!(!overloaded(8, None, Some(100.0)));
    }

    #[test]
    fn overloaded_host_takes_no_jobs_until_it_settles() {
        // The busy sample said 1 core busy with other work; the run queue
        // says otherwise.
        let mut hs = vec![h("contabo", 8), h("laptop", 22)];
        hs[0].reserve = 3;
        hs[0].external = 1;
        hs[0].overloaded = true;
        let d = Demand {
            cpus: 4,
            ..Default::default()
        };
        assert_eq!(views(&hs)[0].free(), 0);
        assert_eq!(place(&mut hs, 5, &d), vec![0, 5], "all on the laptop");
        assert!(pick(&views(&hs), &d).is_none(), "laptop full; wait");
        assert!(placeable(&views(&hs), &d), "it can run once load settles");
        // Load back under the core count: contabo takes work again.
        hs[0].overloaded = false;
        assert_eq!(pick(&views(&hs), &d), Some(0));
        assert_eq!(views(&hs)[0].free(), 4);
    }

    #[test]
    fn fallback_host_only_gets_jobs_others_have_no_room_for() {
        // contabo runs the daemon: least loaded, but it goes last.
        let mut hs = vec![h("contabo", 8), h("pc", 4), h("laptop", 4)];
        hs[0].fallback = true;
        hs[1].external = 2;
        assert_eq!(place(&mut hs, 6, &one()), vec![0, 2, 4]);
        // Only when the others are full does it take jobs.
        assert_eq!(place(&mut hs, 3, &one()), vec![3, 0, 0]);
        // A job the others can't fit goes there right away.
        let mut hs = vec![h("contabo", 8), h("pc", 4)];
        hs[0].fallback = true;
        let wide = Demand {
            cpus: 6,
            ..Default::default()
        };
        assert_eq!(pick(&views(&hs), &wide), Some(0));
        // So does one only it matches.
        hs[0].tags.push("cargo".into());
        let req = vec!["cargo".to_string()];
        let cargo = Demand {
            requires: &req,
            ..one()
        };
        assert_eq!(pick(&views(&hs), &cargo), Some(0));
        // Several fallback hosts split by load as usual.
        let mut hs = vec![h("a", 4), h("b", 4)];
        hs[0].fallback = true;
        hs[1].fallback = true;
        assert_eq!(place(&mut hs, 4, &one()), vec![2, 2]);
    }
}
