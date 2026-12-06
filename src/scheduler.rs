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

use crate::api::GpuVendor;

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
    /// Neither held by our jobs nor busy with other work.
    pub free: bool,
}

impl GpuView {
    /// Does a GPU with `mem_mb` (0 = unknown) have at least `need_mb`?
    pub fn fits(mem_mb: u64, need_mb: u64) -> bool {
        mem_mb == 0 || mem_mb >= need_mb
    }

    fn has_mem(&self, mb: u64) -> bool {
        Self::fits(self.mem_mb, mb)
    }

    /// Could this GPU serve the job, ignoring whether it is free? A GPU of
    /// unknown vendor (from `gpus = N`) matches any vendor tag.
    fn suits(&self, d: &Demand) -> bool {
        self.has_mem(d.gpu_mem_mb)
            && d.gpu_vendor()
                .is_none_or(|v| self.vendor == v || self.vendor == GpuVendor::Unknown)
    }
}

/// The most GPUs of one vendor that suit the job (free ones only if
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

/// Pick the GPUs for a job that [`pick`] placed on this host: `d.gpus` free
/// ones that suit it, all of one vendor (the first vendor in `gpus` order
/// that has enough), in index order. Marks them taken and returns their
/// positions, or None if they don't fit (then nothing changes).
pub fn take_gpus(gpus: &mut [GpuView], d: &Demand) -> Option<Vec<usize>> {
    if d.gpus == 0 {
        return Some(Vec::new());
    }
    let mut vendors: Vec<GpuVendor> = Vec::new();
    for g in gpus.iter() {
        if !vendors.contains(&g.vendor) {
            vendors.push(g.vendor);
        }
    }
    for v in vendors {
        let picked: Vec<usize> = gpus
            .iter()
            .enumerate()
            .filter(|(_, g)| g.vendor == v && g.free && g.suits(d))
            .map(|(i, _)| i)
            .take(d.gpus as usize)
            .collect();
        if picked.len() == d.gpus as usize {
            for &i in &picked {
                gpus[i].free = false;
            }
            return Some(picked);
        }
    }
    None
}

/// How many jobs like `d` the free GPUs in `gpus` could take at once.
/// `u32::MAX` for a job without GPUs.
pub fn gpu_jobs_fit(gpus: &[GpuView], d: &Demand) -> u32 {
    if d.gpus == 0 {
        return u32::MAX;
    }
    let mut left = gpus.to_vec();
    let mut n = 0;
    while take_gpus(&mut left, d).is_some() {
        n += 1;
    }
    n
}

#[derive(Debug, Clone, Default)]
pub struct Demand<'a> {
    pub cpus: u32,
    pub gpus: u32,
    /// RAM the job needs free (0 = don't care).
    pub mem_mb: u64,
    /// Smallest total memory each of its GPUs must have (0 = any).
    pub gpu_mem_mb: u64,
    pub requires: &'a [String],
    /// Hosts this job already failed on; avoided while another host could run it.
    pub avoid: &'a [String],
}

impl Demand<'_> {
    /// The GPU vendor a tag in `requires` asks for (`nvidia`, `amd`).
    pub fn gpu_vendor(&self) -> Option<GpuVendor> {
        self.requires.iter().find_map(|t| GpuVendor::from_tag(t))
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
    /// use, `mem_mb` less free, and the `gpus` biggest free GPUs taken (so a
    /// waiting job that needs a big GPU keeps it).
    pub fn hold_back(&mut self, cpus: u32, gpus: u32, mem_mb: u64) {
        self.used = self.used.saturating_add(cpus);
        self.mem_free_mb = self.mem_free_mb.saturating_sub(mem_mb);
        if gpus > 0 && !self.gpus.is_empty() {
            let mut free: Vec<&mut GpuView> = self.gpus.iter_mut().filter(|g| g.free).collect();
            free.sort_by_key(|g| std::cmp::Reverse(g.mem_mb));
            for g in free.into_iter().take(gpus as usize) {
                g.free = false;
            }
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
        !self.probed || gpus_suiting(&self.gpus, d, false) >= d.gpus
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
            && gpus_suiting(&self.gpus, d, true) >= d.gpus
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
            return format!(
                "{what} has {} {kind}(s) with {} of memory each ({biggest})",
                d.gpus,
                fmt_mb(d.gpu_mem_mb)
            );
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
        vec![
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: mb,
                free: true
            };
            n
        ]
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
        GpuView {
            vendor,
            mem_mb,
            free: true,
        }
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
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: 6 * G,
                free: true,
            },
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: 16 * G,
                free: true,
            },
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
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: 6 * G,
                free: true,
            },
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: 16 * G,
                free: true,
            },
            GpuView {
                vendor: GpuVendor::Nvidia,
                mem_mb: 8 * G,
                free: true,
            },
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
