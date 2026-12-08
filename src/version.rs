//! Which build of lb this is, and whether the daemon runs the same one.
//!
//! The version in `Cargo.toml` only changes at a release, so two builds of
//! `main` days apart both say `0.1.0`. `build.rs` adds the git commit, so
//! `lb` can tell when the daemon still runs an older binary.

use std::path::{Path, PathBuf};

/// `0.1.0 (aa957c7)`: the version plus the build, as `lb --version` prints it.
pub const VERSION: &str = env!("LB_VERSION");

/// The semver part alone.
pub const SEMVER: &str = env!("CARGO_PKG_VERSION");

const BUILD_RAW: &str = env!("LB_BUILD");

/// The git commit this lb was built from (`aa957c7`, or `aa957c7-dirty`
/// when tracked files had changes), if the build knew it.
pub const BUILD: Option<&str> = if BUILD_RAW.is_empty() {
    None
} else {
    Some(BUILD_RAW)
};

/// What the `x-lb-build` header says when the build is unknown.
pub const UNKNOWN: &str = "unknown";

/// The build a daemon reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build<'a> {
    /// It doesn't report one: it is older than build ids.
    Absent,
    /// It was built without knowing its commit.
    Unknown,
    Known(&'a str),
}

impl<'a> Build<'a> {
    /// From the `x-lb-build` header.
    pub fn from_header(v: Option<&'a str>) -> Self {
        match v {
            None => Build::Absent,
            Some("") | Some(UNKNOWN) => Build::Unknown,
            Some(b) => Build::Known(b),
        }
    }

    /// From `/health`'s `build` field (`null` when unknown).
    pub fn from_health(h: &'a serde_json::Value) -> Self {
        match h.get("build") {
            None => Build::Absent,
            Some(serde_json::Value::String(b)) if !b.is_empty() => Build::Known(b),
            Some(_) => Build::Unknown,
        }
    }
}

/// Whether a daemon running `version`/`build` runs the same lb as one built
/// as `mine_version`/`mine_build`. Builds are compared only when both are
/// known; a daemon too old to report its build is another build.
pub fn same(mine_version: &str, mine_build: Option<&str>, version: &str, build: Build) -> bool {
    if version != mine_version {
        return false;
    }
    match (mine_build, build) {
        (None, _) | (_, Build::Unknown) => true,
        (Some(_), Build::Absent) => false,
        (Some(m), Build::Known(d)) => m == d,
    }
}

/// `0.1.0 (aa957c7)`, as `lb --version` would print it.
pub fn describe(version: &str, build: Build) -> String {
    match build {
        Build::Known(b) => format!("{version} ({b})"),
        Build::Unknown => version.to_string(),
        Build::Absent => format!("{version} (an older build)"),
    }
}

/// `daemon 0.1.0 (aa957c7)` and this lb, side by side, when they differ.
pub fn mismatch(version: &str, build: Build) -> Option<String> {
    (!same(SEMVER, BUILD, version, build))
        .then(|| format!("daemon is {}, lb is {VERSION}", describe(version, build)))
}

/// The binary a still-running daemon was started from was replaced (or
/// removed) since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stale {
    pub path: PathBuf,
    /// When the file now at `path` was written (ms since the epoch); `None`
    /// when nothing is there any more.
    pub installed_ms: Option<u64>,
}

impl Stale {
    pub fn describe(&self) -> String {
        match self.installed_ms {
            Some(ms) => format!(
                "the daemon runs an older lb than {} (installed {})",
                self.path.display(),
                utc(ms)
            ),
            None => format!(
                "the daemon's binary {} was deleted after it started",
                self.path.display()
            ),
        }
    }
}

/// Split a `/proc/<pid>/exe` link target into the path and whether the
/// kernel marked the file deleted (replaced by a rename, or removed).
pub fn parse_exe_link(link: &str) -> (PathBuf, bool) {
    match link.strip_suffix(" (deleted)") {
        Some(p) => (PathBuf::from(p), true),
        None => (PathBuf::from(link), false),
    }
}

/// Whether the daemon's binary is newer than the daemon: it was replaced
/// (`deleted`: the running file is gone from `path`) or rewritten in place
/// after `started_ms`. `mtime_ms` is that of the file now at `path`.
pub fn judge_stale(
    path: &Path,
    deleted: bool,
    mtime_ms: Option<u64>,
    started_ms: u64,
) -> Option<Stale> {
    // A second of slack: an install right before the start isn't newer.
    let newer = mtime_ms.is_some_and(|m| m > started_ms + 1000);
    (deleted || newer).then(|| Stale {
        path: path.to_path_buf(),
        installed_ms: mtime_ms,
    })
}

/// Whether a daemon URL points at this machine.
pub fn is_local_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Best effort, Linux only: whether the local daemon `pid`, started at
/// `started_ms`, runs a binary that was replaced since. Silent (`None`)
/// wherever it can't tell: another user's process, a pid that isn't an lb
/// (a tunnel to a remote daemon), or another OS.
pub fn stale_daemon(pid: u64, started_ms: u64) -> Option<Stale> {
    #[cfg(target_os = "linux")]
    {
        let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let (path, deleted) = parse_exe_link(&link.to_string_lossy());
        let name = path.file_name()?.to_string_lossy().to_string();
        if !name.starts_with("lb") {
            return None;
        }
        let mtime_ms = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        judge_stale(&path, deleted, mtime_ms, started_ms)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, started_ms);
        None
    }
}

/// `2026-12-08 14:03 UTC`.
pub fn utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// The `lb` binary the installed systemd unit starts, if there is a unit.
pub fn unit_exe(unit: &str) -> Option<PathBuf> {
    let line = unit
        .lines()
        .find_map(|l| l.trim().strip_prefix("ExecStart="))?;
    let line = line.trim_start_matches(['-', '@', '+', '!', ':']);
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    let quoted = chars.peek() == Some(&'"');
    if quoted {
        chars.next();
    }
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted => break,
            ' ' | '\t' if !quoted => break,
            '\\' if quoted => out.extend(chars.next()),
            '%' | '$' if chars.peek() == Some(&c) => {
                chars.next();
                out.push(c);
            }
            c => out.push(c),
        }
    }
    (!out.is_empty()).then(|| PathBuf::from(out))
}

/// The fix for a daemon that runs another build: `lb restart`, unless the
/// unit starts another binary than this lb, which a restart wouldn't change.
pub fn restart_fix(unit: Option<&str>, me: Option<&Path>) -> String {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if let (Some(exe), Some(me)) = (unit.and_then(unit_exe), me)
        && canon(&exe) != canon(me)
    {
        return format!(
            "lb init --keep-config  # the unit starts {}, not this lb ({}); this points it here and restarts the daemon",
            exe.display(),
            me.display()
        );
    }
    "lb restart  # the daemon keeps running the old binary until restarted".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_has_the_build() {
        match BUILD {
            Some(b) => assert_eq!(VERSION, format!("{SEMVER} ({b})")),
            None => assert_eq!(VERSION, SEMVER),
        }
    }

    #[test]
    fn builds_are_compared_when_both_known() {
        let k = Build::Known;
        assert!(same("0.1.0", Some("aaa"), "0.1.0", k("aaa")));
        assert!(!same("0.1.0", Some("aaa"), "0.1.0", k("bbb")));
        assert!(!same("0.1.0", Some("aaa"), "0.1.0", k("aaa-dirty")));
        assert!(!same("0.1.0", Some("aaa"), "0.2.0", k("aaa")));
        // A daemon from before build ids is another build...
        assert!(!same("0.1.0", Some("aaa"), "0.1.0", Build::Absent));
        // ...but an unknown build on either side compares the version only.
        assert!(same("0.1.0", Some("aaa"), "0.1.0", Build::Unknown));
        assert!(same("0.1.0", None, "0.1.0", k("bbb")));
        assert!(same("0.1.0", None, "0.1.0", Build::Absent));
        assert!(!same("0.1.0", None, "0.2.0", Build::Unknown));
    }

    #[test]
    fn builds_from_header_and_health() {
        assert_eq!(Build::from_header(None), Build::Absent);
        assert_eq!(Build::from_header(Some("unknown")), Build::Unknown);
        assert_eq!(Build::from_header(Some("")), Build::Unknown);
        assert_eq!(Build::from_header(Some("aa957c7")), Build::Known("aa957c7"));
        let h = serde_json::json!({"version": "0.1.0"});
        assert_eq!(Build::from_health(&h), Build::Absent);
        let h = serde_json::json!({"build": null});
        assert_eq!(Build::from_health(&h), Build::Unknown);
        let h = serde_json::json!({"build": "aa957c7-dirty"});
        assert_eq!(Build::from_health(&h), Build::Known("aa957c7-dirty"));
    }

    #[test]
    fn describes_builds() {
        assert_eq!(
            describe("0.1.0", Build::Known("abc1234")),
            "0.1.0 (abc1234)"
        );
        assert_eq!(describe("0.1.0", Build::Unknown), "0.1.0");
        assert_eq!(describe("0.1.0", Build::Absent), "0.1.0 (an older build)");
        assert_eq!(mismatch(SEMVER, Build::from_header(BUILD)), None);
        let m = mismatch("0.0.1", Build::Known("abc1234")).unwrap();
        assert_eq!(m, format!("daemon is 0.0.1 (abc1234), lb is {VERSION}"));
    }

    #[test]
    fn exe_links() {
        assert_eq!(
            parse_exe_link("/home/a/.local/bin/lb (deleted)"),
            (PathBuf::from("/home/a/.local/bin/lb"), true)
        );
        assert_eq!(
            parse_exe_link("/usr/bin/lb"),
            (PathBuf::from("/usr/bin/lb"), false)
        );
    }

    #[test]
    fn stale_when_replaced_or_rewritten() {
        let p = Path::new("/bin/lb");
        let started = 1_000_000;
        assert_eq!(judge_stale(p, false, Some(started - 5000), started), None);
        assert_eq!(judge_stale(p, false, Some(started + 500), started), None);
        let s = judge_stale(p, false, Some(started + 60_000), started).unwrap();
        assert_eq!(s.installed_ms, Some(started + 60_000));
        // Replaced by a rename: the new file can even be older (a copy that
        // kept its mtime).
        assert!(judge_stale(p, true, Some(started - 5000), started).is_some());
        let gone = judge_stale(p, true, None, started).unwrap();
        assert!(gone.describe().contains("was deleted"), "{gone:?}");
        let s = Stale {
            path: "/home/a/.local/bin/lb".into(),
            installed_ms: Some(1_765_202_580_000),
        };
        assert_eq!(
            s.describe(),
            "the daemon runs an older lb than /home/a/.local/bin/lb (installed 2025-12-08 14:03 UTC)"
        );
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(951_782_400_000), "2000-02-29 00:00 UTC");
        assert_eq!(utc(1_798_761_599_000), "2026-12-31 23:59 UTC");
    }

    #[test]
    fn local_urls() {
        for u in [
            "http://127.0.0.1:7878",
            "http://localhost:7878/",
            "http://[::1]:7878",
            "http://127.0.0.2",
            "localhost:7878",
        ] {
            assert!(is_local_url(u), "{u}");
        }
        for u in [
            "http://10.0.0.5:7878",
            "https://box.tail.ts.net:7878",
            "http://127.0.0.1.evil.com",
        ] {
            assert!(!is_local_url(u), "{u}");
        }
    }

    #[test]
    fn unit_exec_start() {
        let u = "[Service]\nExecStart=/opt/lb/bin/lb serve\n";
        assert_eq!(unit_exe(u), Some(PathBuf::from("/opt/lb/bin/lb")));
        let u = "ExecStart=\"/home/a b/lb\" serve --config \"/etc/lb/100%%.toml\"\n";
        assert_eq!(unit_exe(u), Some(PathBuf::from("/home/a b/lb")));
        let u = "ExecStart=\"/x/50%%/l\\\"b\" serve\n";
        assert_eq!(unit_exe(u), Some(PathBuf::from("/x/50%/l\"b")));
        assert_eq!(unit_exe("[Unit]\n"), None);
    }

    #[test]
    fn fix_points_the_unit_at_this_lb() {
        let me = Path::new("/nonexistent/new/lb");
        let unit = "ExecStart=/nonexistent/old/lb serve\n";
        let f = restart_fix(Some(unit), Some(me));
        assert!(
            f.starts_with("lb init --keep-config") && f.contains("/nonexistent/old/lb"),
            "{f}"
        );
        let unit = "ExecStart=/nonexistent/new/lb serve\n";
        assert!(restart_fix(Some(unit), Some(me)).starts_with("lb restart"));
        assert!(restart_fix(None, Some(me)).starts_with("lb restart"));
    }
}
