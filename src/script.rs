//! Generates the bash scripts piped to each host, and parses the markers the
//! job script prints.
//!
//! Every script is wrapped in `main() { ... }; main </dev/null 2>&1` so bash
//! parses the whole thing before running any of it, and nothing the job runs
//! can read the rest of the script from stdin.

use crate::config::Os;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

/// Record separator: starts every marker line so it can't clash with output.
pub const MARK: u8 = 0x1e;
/// Exit code reported when setup (mkdir, git) fails before the command runs.
pub const SETUP_FAILED: i32 = 125;

#[derive(Debug, Clone, Default)]
pub struct JobScript<'a> {
    pub job_id: &'a str,
    pub host: &'a str,
    pub os: Option<Os>,
    pub base_dir: &'a str,
    pub command: &'a str,
    pub env: &'a [(String, String)],
    pub shard: u32,
    pub shards: u32,
    pub repo: Option<&'a str>,
    pub rev: Option<&'a str>,
}

/// Single-quote a string for bash.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A path for bash, with a leading `~/` expanded remotely via $HOME.
pub fn sh_path(p: &str) -> String {
    if p == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("\"$HOME\"/{}", sh_quote(rest))
    } else {
        sh_quote(p)
    }
}

fn b64_value(s: &str) -> String {
    format!("\"$(printf %s {} | base64 -d)\"", sh_quote(&B64.encode(s)))
}

/// Short, stable, path-safe cache key for a repo URL.
pub fn repo_key(url: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let base = url
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':', '\\'])
        .next()
        .unwrap_or("repo");
    let base: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(40)
        .collect();
    format!(
        "{}-{:012x}",
        base.trim_start_matches('.'),
        h & 0xffff_ffff_ffff
    )
}

/// `lb_kill <pid>`: stop a job's whole process tree.
fn kill_fn(os: Os) -> &'static str {
    match os {
        Os::Linux => {
            r#"lb_kill() {
  kill -TERM -- "-$1" 2>/dev/null || return 0
  lb_i=0
  while [ "$lb_i" -lt 20 ] && kill -0 -- "-$1" 2>/dev/null; do sleep 0.25; lb_i=$((lb_i+1)); done
  kill -KILL -- "-$1" 2>/dev/null
  return 0
}"#
        }
        Os::Windows => {
            r#"lb_kill() {
  lb_w=$(cat "/proc/$1/winpid" 2>/dev/null) || return 0
  taskkill //F //T //PID "$lb_w" >/dev/null 2>&1
  kill -KILL -- "-$1" 2>/dev/null
  return 0
}"#
        }
    }
}

const LOCK_FN: &str = r#"lb_lock() {
  lb_i=0
  until mkdir "$1" 2>/dev/null; do
    lb_m=$(stat -c %Y "$1" 2>/dev/null || echo 0)
    if [ $(( $(date +%s) - lb_m )) -gt 900 ]; then
      echo "loadbearer: removing stale lock $1"; rm -rf "$1"; continue
    fi
    lb_i=$((lb_i+1)); [ "$lb_i" -gt 3600 ] && return 1
    sleep 1
  done
}"#;

pub fn job_script(p: &JobScript) -> String {
    let os = p.os.unwrap_or(Os::Linux);
    let mut s = String::from("main() {\n");
    s += &format!(
        "export LB_JOB_ID={} LB_HOST={} LB_SHARD={} LB_SHARDS={}\n",
        sh_quote(p.job_id),
        sh_quote(p.host),
        p.shard,
        p.shards.max(1)
    );
    for (k, v) in p.env {
        s += &format!("export {k}={}\n", b64_value(v));
    }
    s += &format!("lb_base={}\n", sh_path(p.base_dir));
    s += r#"lb_work="$lb_base/work/$LB_JOB_ID"
lb_run="$lb_base/run"
lb_pidfile="$lb_run/$LB_JOB_ID.pid"
lb_cancel="$lb_run/$LB_JOB_ID.cancel"
lb_cleanup() { cd "$HOME" 2>/dev/null || cd /; rm -rf "$lb_work"; rm -f "$lb_pidfile" "$lb_cancel"; }
lb_exit() { lb_cleanup; printf '\036LB-EXIT %d\n' "$1"; exit 0; }
"#;
    s += &format!("lb_fail() {{ echo \"loadbearer: $*\"; lb_unlock; lb_exit {SETUP_FAILED}; }}\n");
    s += "lb_unlock() { [ -n \"${lb_lockdir:-}\" ] && rmdir \"$lb_lockdir\" 2>/dev/null; lb_lockdir=; }\n";
    s += kill_fn(os);
    s += "\n";
    s += r#"mkdir -p "$lb_work" "$lb_run" || lb_fail "cannot create $lb_work"
find "$lb_run" -name '*.cancel' -mmin +1440 -delete 2>/dev/null
[ -e "$lb_cancel" ] && lb_exit 143
"#;
    if let Some(repo) = p.repo {
        s += LOCK_FN;
        s += "\n";
        s += &format!("lb_repo={}\n", b64_value(repo));
        s += &format!(
            "lb_cache=\"$lb_base/cache/{}.git\"\n",
            repo_key(repo) // path-safe by construction
        );
        s += r#"mkdir -p "$lb_base/cache" || lb_fail "cannot create cache dir"
lb_lock "$lb_cache.lock" || lb_fail "timed out waiting for cache lock"
lb_lockdir="$lb_cache.lock"
if [ -d "$lb_cache" ]; then
  git -C "$lb_cache" fetch -q --prune origin || lb_fail "git fetch failed for $lb_repo"
else
  rm -rf "$lb_cache.tmp"
  git clone -q --mirror "$lb_repo" "$lb_cache.tmp" || lb_fail "git clone failed for $lb_repo"
  git -C "$lb_cache.tmp" config gc.auto 0
  mv "$lb_cache.tmp" "$lb_cache" || lb_fail "cannot move mirror into place"
fi
git clone -q --shared --no-checkout "$lb_cache" "$lb_work/src" || lb_fail "git clone from cache failed"
lb_unlock
cd "$lb_work/src" || lb_fail "cannot cd to checkout"
"#;
        let rev = p.rev.unwrap_or("HEAD");
        s += &format!("lb_rev={}\n", b64_value(rev));
        s += r#"git -c advice.detachedHead=false checkout -q --detach "$lb_rev" 2>/dev/null ||
  git -c advice.detachedHead=false checkout -q --detach "origin/$lb_rev" ||
  lb_fail "revision $lb_rev not found"
"#;
    } else {
        s += "cd \"$lb_work\" || lb_fail \"cannot cd to $lb_work\"\n";
    }
    s += &format!("lb_cmd={}\n", b64_value(p.command));
    s += r#"printf '\036LB-START\n'
set -m
( eval "$lb_cmd" ) &
lb_pid=$!
set +m
echo "$lb_pid" > "$lb_pidfile"
[ -e "$lb_cancel" ] && lb_kill "$lb_pid"
wait "$lb_pid"
lb_exit $?
}
main </dev/null 2>&1
"#;
    s
}

/// Script that cancels a job and kills the command's process tree.
///
/// With `keep_flag`, it also leaves a cancel flag so a job that hasn't started
/// its command yet won't. Without it (cleanup after an attempt ended without
/// an exit marker), it removes the flag so nothing is left behind.
pub fn cancel_script(os: Os, base_dir: &str, job_id: &str, keep_flag: bool) -> String {
    let (flag, after) = if keep_flag {
        (format!(": > \"$lb_run/{job_id}.cancel\""), String::new())
    } else {
        (String::new(), format!("rm -f \"$lb_run/{job_id}.cancel\""))
    };
    format!(
        r#"main() {{
lb_run={base}/run
mkdir -p "$lb_run"
{flag}
{kill}
if [ -s "$lb_run/{id}.pid" ]; then
  lb_kill "$(cat "$lb_run/{id}.pid")"
  echo "lb-cancel signalled"
else
  echo "lb-cancel nothing running"
fi
{after}
}}
main </dev/null 2>&1
"#,
        base = sh_path(base_dir),
        id = job_id,
        kill = kill_fn(os)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Start,
    Exit(i32),
}

/// Split one line of job output into the user-visible bytes and an optional
/// marker. Markers may follow output that didn't end in a newline.
pub fn split_marker(line: &[u8]) -> (&[u8], Option<Marker>) {
    let Some(pos) = line.iter().position(|b| *b == MARK) else {
        return (line, None);
    };
    let rest = String::from_utf8_lossy(&line[pos + 1..]);
    let rest = rest.trim();
    let marker = if rest == "LB-START" {
        Some(Marker::Start)
    } else if let Some(code) = rest.strip_prefix("LB-EXIT ") {
        code.trim().parse().ok().map(Marker::Exit)
    } else {
        None
    };
    match marker {
        Some(m) => (&line[..pos], Some(m)),
        None => (line, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn run_bash(script: &str) -> String {
        use std::io::Write;
        let mut child = Command::new("bash")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn exit_code(out: &str) -> Option<i32> {
        out.lines()
            .find_map(|l| match split_marker(l.as_bytes()).1 {
                Some(Marker::Exit(c)) => Some(c),
                _ => None,
            })
    }

    fn base(dir: &tempfile::TempDir) -> String {
        dir.path().to_str().unwrap().to_string()
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("a'b"), r"'a'\''b'");
        assert_eq!(sh_path("~/.lb"), "\"$HOME\"/'.lb'");
        assert_eq!(sh_path("/x y"), "'/x y'");
    }

    #[test]
    fn markers() {
        assert_eq!(
            split_marker(b"\x1eLB-START\n"),
            (&b""[..], Some(Marker::Start))
        );
        assert_eq!(
            split_marker(b"partial\x1eLB-EXIT 3\n"),
            (&b"partial"[..], Some(Marker::Exit(3)))
        );
        assert_eq!(split_marker(b"plain line\n"), (&b"plain line\n"[..], None));
        assert_eq!(split_marker(b"\x1enot ours\n").1, None);
    }

    #[test]
    fn repo_keys_are_safe_and_distinct() {
        let a = repo_key("https://github.com/JustinasLa/loadbearer.git");
        let b = repo_key("git@github.com:other/loadbearer.git");
        assert!(a.starts_with("loadbearer-"));
        assert_ne!(a, b);
        assert!(crate::config::is_safe_name(&repo_key("../../etc")));
    }

    #[test]
    fn runs_command_with_env_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let env = vec![("GREETING".to_string(), "it's \"quoted\" $HOME".to_string())];
        let script = job_script(&JobScript {
            job_id: "t1",
            host: "h1",
            base_dir: &b,
            command: "echo \"$LB_HOST $LB_JOB_ID $LB_SHARD/$LB_SHARDS $GREETING\"; pwd; read x && echo stdin-leak; exit 7",
            env: &env,
            shard: 2,
            shards: 5,
            ..Default::default()
        });
        assert!(script.starts_with("main() {\n"));
        let out = run_bash(&script);
        assert!(out.contains("h1 t1 2/5 it's \"quoted\" $HOME"), "{out}");
        assert!(out.contains(&format!("{b}/work/t1")), "{out}");
        assert!(
            !out.contains("stdin-leak"),
            "command must not see the script"
        );
        assert_eq!(exit_code(&out), Some(7));
        assert!(!dir.path().join("work/t1").exists(), "work dir removed");
        assert!(!dir.path().join("run/t1.pid").exists(), "pidfile removed");
    }

    #[test]
    fn pending_cancel_skips_command() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let out = run_bash(&cancel_script(Os::Linux, &b, "c1", true));
        assert!(out.contains("lb-cancel nothing running"));
        let out = run_bash(&job_script(&JobScript {
            job_id: "c1",
            host: "h",
            base_dir: &b,
            command: "echo ran",
            ..Default::default()
        }));
        assert!(!out.contains("ran"));
        assert_eq!(exit_code(&out), Some(143));
        assert!(!dir.path().join("run/c1.cancel").exists());
        // Cleanup mode leaves no flag behind.
        run_bash(&cancel_script(Os::Linux, &b, "c2", false));
        assert!(!dir.path().join("run/c2.cancel").exists());
    }

    #[test]
    fn cancel_kills_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let script = job_script(&JobScript {
            job_id: "k1",
            host: "h",
            base_dir: &b,
            command: "sleep 30 & sleep 30; echo survived",
            ..Default::default()
        });
        let b2 = b.clone();
        let canceller = std::thread::spawn(move || {
            let pid = dir_wait(&format!("{b2}/run/k1.pid"));
            assert!(!pid.is_empty());
            run_bash(&cancel_script(Os::Linux, &b2, "k1", true))
        });
        let start = std::time::Instant::now();
        let out = run_bash(&script);
        let cancel_out = canceller.join().unwrap();
        assert!(cancel_out.contains("lb-cancel signalled"), "{cancel_out}");
        assert!(start.elapsed().as_secs() < 15);
        assert!(!out.contains("survived"));
        assert_eq!(exit_code(&out), Some(143));
        assert!(!dir.path().join("work/k1").exists());
    }

    fn dir_wait(path: &str) -> String {
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(path)
                && !s.trim().is_empty()
            {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        String::new()
    }

    #[test]
    fn checks_out_repo_rev_from_mirror_cache() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("origin");
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(st.status.success(), "{st:?}");
            String::from_utf8_lossy(&st.stdout).trim().to_string()
        };
        git(&["init", "-q", repo.to_str().unwrap()]);
        let r = repo.to_str().unwrap();
        std::fs::write(repo.join("f"), "one").unwrap();
        git(&["-C", r, "add", "f"]);
        git(&["-C", r, "commit", "-qm", "one"]);
        let first = git(&["-C", r, "rev-parse", "HEAD"]);
        git(&["-C", r, "checkout", "-qb", "feature"]);
        std::fs::write(repo.join("f"), "two").unwrap();
        git(&["-C", r, "commit", "-qam", "two"]);
        git(&["-C", r, "checkout", "-q", "main"]);
        let b = dir.path().join("lb").to_str().unwrap().to_string();
        let run = |rev: Option<&str>| {
            run_bash(&job_script(&JobScript {
                job_id: "r1",
                host: "h",
                base_dir: &b,
                command: "cat f; echo",
                repo: Some(r),
                rev,
                ..Default::default()
            }))
        };
        let out = run(None);
        assert!(out.contains("one"), "default branch: {out}");
        let out = run(Some("feature"));
        assert!(out.contains("two"), "branch via origin/: {out}");
        let out = run(Some(&first));
        assert!(out.contains("one"), "sha: {out}");
        assert_eq!(exit_code(&out), Some(0));
        let out = run(Some("nope"));
        assert_eq!(exit_code(&out), Some(SETUP_FAILED), "{out}");
        assert!(dir.path().join("lb/cache").read_dir().unwrap().count() == 1);
        assert!(!dir.path().join("lb/work/r1").exists());
    }
}
