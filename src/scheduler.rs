//! Pure placement logic. No I/O, so it is easy to test.
//!
//! A host's usable capacity is `slots - reserve`. Its load is the cpus our own
//! running jobs hold plus the busy cores that aren't ours. A job goes to the
//! eligible host with the lowest `(used + external + cpus) / capacity`, which
//! makes N identical jobs split in proportion to capacity.
//!
//! GPUs are whole units: a job that asks for N GPUs only goes to a host with
//! N GPUs that are neither held by our jobs nor busy with other work.
//!
//! A dedicated host (a Colab runtime, which costs money while it runs) only
//! takes jobs that name it or one of its own tags in `requires`.

#[derive(Debug, Clone)]
pub struct HostView<'a> {
    pub name: &'a str,
    /// Online, enabled, not suspect.
    pub schedulable: bool,
    pub slots: u32,
    pub reserve: u32,
    /// cpus held by our running jobs.
    pub used: u32,
    /// Busy cores that are not ours (see [`external_cores`]).
    pub external: u32,
    pub tags: &'a [String],
    /// GPUs jobs may use on this host.
    pub gpus: u32,
    /// Of those, the ones free right now.
    pub gpus_free: u32,
    /// Dedicated host: a job must require one of these tags.
    pub opt_in: Option<&'a [String]>,
}

#[derive(Debug, Clone, Default)]
pub struct Demand<'a> {
    pub cpus: u32,
    pub gpus: u32,
    pub requires: &'a [String],
    /// Hosts this job already failed on; avoided while another host could run it.
    pub avoid: &'a [String],
}

impl HostView<'_> {
    pub fn capacity(&self) -> u32 {
        self.slots.saturating_sub(self.reserve)
    }

    pub fn free(&self) -> u32 {
        self.capacity()
            .saturating_sub(self.used)
            .saturating_sub(self.external)
    }

    pub fn matches(&self, d: &Demand) -> bool {
        d.requires.iter().all(|t| self.tags.contains(t))
            && self
                .opt_in
                .is_none_or(|o| d.requires.iter().any(|t| o.contains(t)))
    }

    /// Could this host ever run the job (ignoring current load and state)?
    pub fn could_fit(&self, d: &Demand) -> bool {
        self.matches(d) && self.capacity() >= d.cpus.max(1) && self.gpus >= d.gpus
    }

    fn score(&self, cpus: u32) -> f64 {
        (self.used + self.external + cpus) as f64 / self.capacity().max(1) as f64
    }
}

/// Busy cores that aren't ours: probed busy minus our running cpus, rounded
/// down (so fractional noise is ignored) and never below zero.
pub fn external_cores(probed_busy: f64, ours: u32) -> u32 {
    (probed_busy - ours as f64).max(0.0).floor() as u32
}

/// Is there any configured host that could ever run this job?
pub fn placeable(hosts: &[HostView], d: &Demand) -> bool {
    hosts.iter().any(|h| h.could_fit(d))
}

/// Pick the host for one job, or None if it has to wait.
pub fn pick(hosts: &[HostView], d: &Demand) -> Option<usize> {
    let cpus = d.cpus.max(1);
    let candidates = |avoid: &[String]| {
        hosts
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                h.schedulable && h.matches(d) && h.free() >= cpus && h.gpus_free >= d.gpus
            })
            .filter(|(_, h)| !avoid.iter().any(|a| a == h.name))
            .min_by(|(_, a), (_, b)| {
                a.score(cpus)
                    .total_cmp(&b.score(cpus))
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
        gpus: u32,
        gpus_free: u32,
        opt_in: Option<Vec<String>>,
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
            gpus: 0,
            gpus_free: 0,
            opt_in: None,
        }
    }

    fn views(hs: &[H]) -> Vec<HostView<'_>> {
        hs.iter()
            .map(|x| HostView {
                name: x.name,
                schedulable: x.up,
                slots: x.slots,
                reserve: x.reserve,
                used: x.used,
                external: x.external,
                tags: &x.tags,
                gpus: x.gpus,
                gpus_free: x.gpus_free,
                opt_in: x.opt_in.as_deref(),
            })
            .collect()
    }

    /// Place `n` jobs one after another (none finish) and count per host.
    fn place(hs: &mut [H], n: usize, d: &Demand) -> Vec<u32> {
        let mut counts = vec![0; hs.len()];
        for _ in 0..n {
            let i = pick(&views(hs), d).expect("a host has room");
            hs[i].used += d.cpus.max(1);
            hs[i].gpus_free -= d.gpus;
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
        let mut hs = vec![h("contabo", 8), h("pc", 16), h("laptop", 22)];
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
        hs[1].gpus = 1;
        hs[1].gpus_free = 1;
        hs[2].gpus = 1;
        hs[2].gpus_free = 1;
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

    #[test]
    fn dedicated_hosts_only_take_jobs_that_ask_for_them() {
        let mut hs = vec![h("pc", 1), h("colab", 8)];
        hs[1].tags = vec!["linux".into(), "colab".into(), "gpu".into()];
        hs[1].opt_in = Some(vec!["colab".into()]);
        hs[1].gpus = 1;
        hs[1].gpus_free = 1;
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

    #[test]
    fn external_core_math() {
        assert_eq!(external_cores(0.6, 0), 0);
        assert_eq!(external_cores(3.0, 5), 0);
        assert_eq!(external_cores(5.6, 2), 3);
        assert_eq!(external_cores(2.4, 2), 0);
        assert_eq!(external_cores(16.0, 0), 16);
    }
}
