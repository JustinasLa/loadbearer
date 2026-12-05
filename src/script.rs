//! Generates the bash scripts piped to each host, and parses the markers the
//! worker script prints.
//!
//! A worker is one long-lived bash per ssh session. It reads the worker
//! script once, then one job line per job from the same stdin, so a job costs
//! a round trip and a fork instead of a new session and a new shell. Every
//! script is wrapped in `main() { ... }; main` so bash parses the whole thing
//! before running any of it, and each job runs with stdin on /dev/null so it
//! can't read the lines meant for the worker.
//!
//! Everything sent to a worker is plain ASCII: on Windows hosts whose ssh
//! default shell is PowerShell the lines pass through a text pipeline.

use crate::config::Os;

/// Record separator: starts every marker line so it can't clash with output.
pub const MARK: u8 = 0x1e;
/// Exit code reported when setup (mkdir, git) fails before the command runs.
pub const SETUP_FAILED: i32 = 125;
/// Work dirs a worker creates per `mkdir`, and jobs it finishes per `rm`.
const POOL: usize = 8;

/// The worker script for one host.
#[derive(Debug, Clone)]
pub struct WorkerScript<'a> {
    pub host: &'a str,
    pub os: Os,
    pub base_dir: &'a str,
    /// Unique, path-safe id: the worker's work dirs are `work/<wid>.<n>`.
    pub wid: &'a str,
    /// Run each job's command at low CPU priority.
    pub low_cpu_priority: bool,
}

/// One job for a worker.
#[derive(Debug, Clone, Default)]
pub struct JobLine<'a> {
    pub job_id: &'a str,
    pub command: &'a str,
    pub env: &'a [(String, String)],
    pub shard: u32,
    pub shards: u32,
    /// Slots the job holds (`--cpus`), exported as `LB_CPUS`.
    pub cpus: u32,
    pub repo: Option<&'a str>,
    pub rev: Option<&'a str>,
}

/// Quote any string for bash using only printable ASCII, on one line:
/// `$'...'` with escapes for quotes, control characters and non-ASCII bytes.
/// NUL bytes are dropped (bash variables can't hold them).
pub fn ansi_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 3);
    out.push_str("$'");
    for b in s.bytes() {
        match b {
            0 => {}
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('\'');
    out
}

/// A path for bash, with a leading `~/` expanded remotely via $HOME.
pub fn sh_path(p: &str) -> String {
    if p == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("\"$HOME\"/{}", ansi_quote(rest))
    } else {
        ansi_quote(p)
    }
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

/// Nice value for low-priority jobs. Git Bash maps 6..11 to the Windows
/// below-normal priority class.
pub const NICE: u32 = 10;

/// Runs `$lb_cmd` inside the job's subshell (the process in the pidfile).
///
/// Linux lowers the subshell's own priority in place, so its pid, process
/// group and `eval` stay as they are. Git Bash has no `renice`, so on Windows
/// the subshell execs `nice bash -c`: the Cygwin pid stays the same and
/// `/proc/<pid>/winpid` follows the exec, so cancel still finds the tree.
/// Children inherit the priority either way (on Windows native ones too).
fn exec_cmd(os: Os, low_cpu_priority: bool) -> String {
    let eval = "eval \"$lb_cmd\"";
    if !low_cpu_priority {
        return eval.to_string();
    }
    match os {
        Os::Linux => format!(
            "renice -n {NICE} -p \"$BASHPID\" >/dev/null 2>&1\n    \
             ionice -c 2 -n 7 -p \"$BASHPID\" >/dev/null 2>&1\n    {eval}"
        ),
        Os::Windows => format!(
            "command -v nice >/dev/null 2>&1 && exec nice -n {NICE} \"$BASH\" -c \"$lb_cmd\"\n    {eval}"
        ),
    }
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

/// The script a worker runs: setup, then a loop that takes one line per job.
pub fn worker_script(p: &WorkerScript) -> String {
    let mut s = String::from("main() {\n");
    s += &format!(
        "lb_base={}\nlb_host={}\nlb_wid={}\n",
        sh_path(p.base_dir),
        ansi_quote(p.host),
        ansi_quote(p.wid)
    );
    s += "lb_run=\"$lb_base/run\"\nlb_n=0\nlb_pool=()\nlb_trash=()\nlb_lockdir=\n";
    s += kill_fn(p.os);
    s += "\n";
    s += LOCK_FN;
    s += "\n";
    s += &WORKER_BODY
        .replace("@EXEC@", &exec_cmd(p.os, p.low_cpu_priority))
        .replace("@SETUP_FAILED@", &SETUP_FAILED.to_string())
        .replace("@GC_AT@", &(3 * POOL).to_string())
        .replace(
            "@POOL_SEQ@",
            &(1..=POOL)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        );
    s
}

/// The last line ends in `exit` so that bash never runs what is left on
/// stdin as commands once the loop is over.
///
/// The worker keeps a pool of empty work dirs (one `mkdir` per POOL jobs) and
/// removes finished ones in batches (`lb_gc`), so a job itself costs one fork.
/// `lb_job` returns the job's exit code; it never exits the worker. A
/// cancelled or timed-out job (the cancel flag is set) reports 143 on every
/// OS: on Windows the killed process tree's own code is 0 or 1.
const WORKER_BODY: &str = r#"lb_unlock() { [ -n "$lb_lockdir" ] && rmdir "$lb_lockdir" 2>/dev/null; lb_lockdir=; }
lb_fail() { echo "loadbearer: $*"; lb_unlock; return @SETUP_FAILED@; }
lb_mkpool() {
  local lb_i
  for lb_i in @POOL_SEQ@; do lb_n=$((lb_n+1)); lb_pool+=("$lb_base/work/$lb_wid.$lb_n"); done
  mkdir -p "$lb_run" "${lb_pool[@]}"
}
lb_gc() {
  [ "${#lb_trash[@]}" -gt 0 ] && rm -rf "${lb_trash[@]}"
  lb_trash=()
}
lb_setup() {
  lb_cache="$lb_base/cache/$lb_key.git"
  mkdir -p "$lb_base/cache" || { lb_fail "cannot create cache dir"; return; }
  lb_lock "$lb_cache.lock" || { lb_fail "timed out waiting for cache lock"; return; }
  lb_lockdir="$lb_cache.lock"
  if [ -d "$lb_cache" ]; then
    git -C "$lb_cache" fetch -q --prune origin || { lb_fail "git fetch failed for $lb_repo"; return; }
  else
    rm -rf "$lb_cache.tmp"
    git clone -q --mirror "$lb_repo" "$lb_cache.tmp" || { lb_fail "git clone failed for $lb_repo"; return; }
    git -C "$lb_cache.tmp" config gc.auto 0
    mv "$lb_cache.tmp" "$lb_cache" || { lb_fail "cannot move mirror into place"; return; }
  fi
  git clone -q --shared --no-checkout "$lb_cache" "$lb_work/src" || { lb_fail "git clone from cache failed"; return; }
  lb_unlock
  lb_cd="$lb_work/src"
  git -C "$lb_cd" -c advice.detachedHead=false checkout -q --detach "$lb_rev" 2>/dev/null ||
    git -C "$lb_cd" -c advice.detachedHead=false checkout -q --detach "origin/$lb_rev" ||
    { lb_fail "revision $lb_rev not found"; return; }
}
lb_job() {
  lb_pidfile="$lb_run/$lb_id.pid"
  lb_cancel="$lb_run/$lb_id.cancel"
  printf '\036LB-START\n'
  [ "${#lb_pool[@]}" -gt 0 ] || lb_mkpool
  lb_work=${lb_pool[0]}
  lb_pool=("${lb_pool[@]:1}")
  lb_trash+=("$lb_work" "$lb_pidfile" "$lb_cancel")
  [ -d "$lb_work" ] || mkdir -p "$lb_work" "$lb_run" || { lb_fail "cannot create $lb_work"; return; }
  [ -e "$lb_cancel" ] && return 143
  lb_cd=$lb_work
  if [ -n "$lb_repo" ]; then
    lb_setup </dev/null || return
  fi
  set -m
  (
    cd "$lb_cd" || { echo "loadbearer: cannot cd to $lb_cd"; exit @SETUP_FAILED@; }
    export LB_JOB_ID="$lb_id" LB_HOST="$lb_host" LB_SHARD="$lb_shard" LB_SHARDS="$lb_shards" LB_CPUS="$lb_cpus"
    eval "$lb_env"
    @EXEC@
  ) </dev/null &
  lb_pid=$!
  set +m
  echo "$lb_pid" > "$lb_pidfile"
  [ -e "$lb_cancel" ] && lb_kill "$lb_pid"
  wait "$lb_pid"
  lb_rc=$?
  [ -e "$lb_cancel" ] && lb_rc=143
  : > "$lb_pidfile"
  kill -KILL -- "-$lb_pid" 2>/dev/null
  return "$lb_rc"
}
lb_mkpool 2>/dev/null
find "$lb_run" "$lb_base/work" -mindepth 1 -maxdepth 1 \( -name '*.cancel' -o -type d -empty \) -mmin +1440 -delete 2>/dev/null
printf '\036LB-READY\n'
while IFS= read -r lb_line; do
  case "$lb_line" in
    "LB1 "*" #LB1") ;;
    *) printf '\036LB-BADLINE\n'; break ;;
  esac
  lb_op=
  eval "${lb_line#LB1 }"
  case "$lb_op" in
    run)
      lb_job
      printf '\036LB-EXIT %d\n' "$?"
      [ "${#lb_trash[@]}" -ge @GC_AT@ ] && lb_gc
      printf '\036LB-READY\n'
      ;;
    gc) lb_gc; printf '\036LB-READY\n' ;;
    ping) printf '\036LB-PONG %s\n' "$lb_arg" ;;
  esac
done
rm -rf "${lb_trash[@]}" "${lb_pool[@]}"
}
main 2>&1; exit
"#;

fn line(body: &str) -> String {
    format!("LB1 {body} #LB1\n")
}

/// The line that makes a worker run one job. One line of printable ASCII.
pub fn job_line(p: &JobLine) -> String {
    let mut env = String::new();
    for (k, v) in p.env {
        env += &format!("export {k}={}\n", ansi_quote(v));
    }
    let key = p.repo.map(repo_key).unwrap_or_default(); // path-safe by construction
    line(&format!(
        "lb_op=run lb_id={} lb_shard={} lb_shards={} lb_cpus={} lb_env={} lb_repo={} lb_rev={} lb_key={} lb_cmd={}",
        ansi_quote(p.job_id),
        p.shard,
        p.shards.max(1),
        p.cpus.max(1),
        ansi_quote(&env),
        ansi_quote(p.repo.unwrap_or("")),
        ansi_quote(p.rev.unwrap_or("HEAD")),
        ansi_quote(&key),
        ansi_quote(p.command),
    ))
}

/// Asks a worker to answer with a `LB-PONG <nonce>` marker.
pub fn ping_line(nonce: &str) -> String {
    line(&format!("lb_op=ping lb_arg={}", ansi_quote(nonce)))
}

/// Asks a worker to delete the work dirs of its finished jobs.
pub fn gc_line() -> String {
    line("lb_op=gc")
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    /// The worker is set up, or done tidying after a job, and waiting for a line.
    Ready,
    /// The worker took a job line.
    Start,
    Exit(i32),
    Pong(String),
    /// The worker read something that isn't one of our lines and gave up.
    BadLine,
}

/// Split one line of worker output into the user-visible bytes and an optional
/// marker. Markers may follow output that didn't end in a newline.
pub fn split_marker(line: &[u8]) -> (&[u8], Option<Marker>) {
    let Some(pos) = line.iter().position(|b| *b == MARK) else {
        return (line, None);
    };
    let rest = String::from_utf8_lossy(&line[pos + 1..]);
    let rest = rest.trim();
    let marker = if rest == "LB-START" {
        Some(Marker::Start)
    } else if rest == "LB-READY" {
        Some(Marker::Ready)
    } else if rest == "LB-BADLINE" {
        Some(Marker::BadLine)
    } else if let Some(code) = rest.strip_prefix("LB-EXIT ") {
        code.trim().parse().ok().map(Marker::Exit)
    } else {
        rest.strip_prefix("LB-PONG ")
            .map(|n| Marker::Pong(n.trim().to_string()))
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

    /// Start a worker in `base`, feed it `lines`, close stdin and return
    /// everything it printed.
    fn run_worker(base: &str, lines: &[String]) -> String {
        run_worker_with(Os::Linux, true, base, lines)
    }

    fn run_worker_with(os: Os, low_cpu_priority: bool, base: &str, lines: &[String]) -> String {
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os,
            base_dir: base,
            wid: "w1",
            low_cpu_priority,
        });
        assert!(script.starts_with("main() {\n"));
        assert!(script.is_ascii());
        for l in lines {
            assert!(l.is_ascii() && l.ends_with('\n') && l.matches('\n').count() == 1);
            script += l;
        }
        run_bash(&script)
    }

    fn job<'a>(id: &'a str, command: &'a str) -> JobLine<'a> {
        JobLine {
            job_id: id,
            command,
            shards: 1,
            ..Default::default()
        }
    }

    fn markers(out: &str) -> Vec<Marker> {
        out.lines()
            .filter_map(|l| split_marker(l.as_bytes()).1)
            .collect()
    }

    fn exit_codes(out: &str) -> Vec<i32> {
        markers(out)
            .into_iter()
            .filter_map(|m| match m {
                Marker::Exit(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    fn base(dir: &tempfile::TempDir) -> String {
        dir.path().to_str().unwrap().to_string()
    }

    fn entries(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_path("~/.lb"), "\"$HOME\"/$'.lb'");
        assert_eq!(sh_path("/x y"), "$'/x y'");
        assert_eq!(ansi_quote("a'b\\c\nd\te\0"), r"$'a\'b\\c\nd\te'");
        assert_eq!(ansi_quote("é1"), r"$'\xc3\xa91'");
        // Bash turns every quoted string back into the same bytes.
        for s in [
            "it's \"q\" $HOME `x` \\n",
            "caf\u{e9} \u{2713}\r\n\ttab",
            "",
            "\u{1}a1",
        ] {
            let out = run_bash(&format!("printf %s {}", ansi_quote(s)));
            assert_eq!(out, s);
        }
    }

    #[test]
    fn marker_parsing() {
        assert_eq!(
            split_marker(b"\x1eLB-START\n"),
            (&b""[..], Some(Marker::Start))
        );
        assert_eq!(
            split_marker(b"partial\x1eLB-EXIT 3\n"),
            (&b"partial"[..], Some(Marker::Exit(3)))
        );
        assert_eq!(split_marker(b"\x1eLB-READY\r\n").1, Some(Marker::Ready));
        assert_eq!(
            split_marker(b"\x1eLB-PONG abc\n").1,
            Some(Marker::Pong("abc".into()))
        );
        assert_eq!(split_marker(b"\x1eLB-BADLINE\n").1, Some(Marker::BadLine));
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
        let env = vec![(
            "GREETING".to_string(),
            "it's \"quoted\" $HOME \u{e9}\nline2".to_string(),
        )];
        let out = run_worker(
            &b,
            &[job_line(&JobLine {
                job_id: "t1",
                command: "echo \"$LB_HOST $LB_JOB_ID $LB_SHARD/$LB_SHARDS cpus=$LB_CPUS $GREETING\"; pwd; read x && echo stdin-leak; touch made-here; exit 7",
                env: &env,
                shard: 2,
                shards: 5,
                cpus: 3,
                ..Default::default()
            })],
        );
        assert!(
            out.contains("h1 t1 2/5 cpus=3 it's \"quoted\" $HOME \u{e9}\nline2"),
            "{out}"
        );
        assert!(out.contains(&format!("{b}/work/w1.1\n")), "{out}");
        assert!(
            !out.contains("stdin-leak"),
            "command must not see the worker's stdin"
        );
        assert_eq!(
            markers(&out),
            vec![Marker::Ready, Marker::Start, Marker::Exit(7), Marker::Ready]
        );
        assert_eq!(entries(&dir.path().join("work")), 0, "work dirs removed");
        assert_eq!(entries(&dir.path().join("run")), 0, "pidfile removed");
    }

    #[test]
    fn worker_runs_many_jobs_in_fresh_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let mut lines = vec![ping_line("n0nce")];
        // More jobs than one pool of work dirs, so the pool is refilled.
        for i in 0..11 {
            let id = format!("j{i}");
            lines.push(job_line(&job(
                &id,
                "ls | wc -l; echo $LB_JOB_ID > f; X=leak; cd /; exit $((${#LB_JOB_ID} + 1))",
            )));
        }
        lines.push(job_line(&job("last", "echo \"x=${X:-unset}\"; pwd")));
        lines.push(gc_line());
        let out = run_worker(&b, &lines);
        let m = markers(&out);
        assert_eq!(m[0], Marker::Ready);
        assert_eq!(m[1], Marker::Pong("n0nce".into()));
        let mut codes = vec![3; 10];
        codes.extend([4, 0]);
        assert_eq!(exit_codes(&out), codes, "{out}");
        // Every job starts in an empty dir and can't change the next one's.
        let text: Vec<&str> = out.lines().filter(|l| !l.starts_with('\x1e')).collect();
        assert_eq!(text[..11], vec!["0"; 11][..], "{out}");
        assert_eq!(text[11], "x=unset");
        assert_eq!(text[12], format!("{b}/work/w1.12"));
        assert_eq!(entries(&dir.path().join("work")), 0);
        assert_eq!(entries(&dir.path().join("run")), 0);
    }

    #[test]
    fn worker_stops_on_a_line_that_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_worker(
            &base(&dir),
            &["echo pwned\n".to_string(), job_line(&job("a", "echo ran"))],
        );
        assert_eq!(markers(&out), vec![Marker::Ready, Marker::BadLine]);
        assert!(!out.contains("pwned") && !out.contains("ran"), "{out}");
        // Nothing left on stdin is run as a command either.
        let out = run_worker(
            &base(&dir),
            &["junk\n".to_string(), "echo pwned\n".to_string()],
        );
        assert!(!out.contains("pwned"), "{out}");
    }

    #[test]
    fn background_processes_die_with_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let out = run_worker(
            &base(&dir),
            &[
                job_line(&job("bg", "(sleep 20; echo late) & echo first")),
                job_line(&job("next", "echo second")),
            ],
        );
        assert!(start.elapsed().as_secs() < 10, "waited for the straggler");
        assert!(out.contains("first") && out.contains("second"), "{out}");
        assert!(!out.contains("late"), "{out}");
        assert_eq!(exit_codes(&out), vec![0, 0]);
    }

    #[test]
    fn pending_cancel_skips_command() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let out = run_bash(&cancel_script(Os::Linux, &b, "c1", true));
        assert!(out.contains("lb-cancel nothing running"));
        let out = run_worker(&b, &[job_line(&job("c1", "echo ran"))]);
        assert!(!out.contains("ran"));
        assert_eq!(exit_codes(&out), vec![143]);
        assert!(!dir.path().join("run/c1.cancel").exists());
        // Cleanup mode leaves no flag behind.
        run_bash(&cancel_script(Os::Linux, &b, "c2", false));
        assert!(!dir.path().join("run/c2.cancel").exists());
    }

    #[test]
    fn cancel_kills_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let lines = vec![
            job_line(&job("k1", "sleep 30 & sleep 30; echo survived")),
            job_line(&job("k2", "echo after")),
        ];
        let b2 = b.clone();
        let canceller = std::thread::spawn(move || {
            let pid = dir_wait(&format!("{b2}/run/k1.pid"));
            assert!(!pid.is_empty());
            run_bash(&cancel_script(Os::Linux, &b2, "k1", true))
        });
        let start = std::time::Instant::now();
        let out = run_worker(&b, &lines);
        let cancel_out = canceller.join().unwrap();
        assert!(cancel_out.contains("lb-cancel signalled"), "{cancel_out}");
        assert!(start.elapsed().as_secs() < 15);
        assert!(!out.contains("survived"));
        // The worker itself survives a cancelled job.
        assert!(out.contains("after"), "{out}");
        assert_eq!(exit_codes(&out), vec![143, 0]);
        assert_eq!(entries(&dir.path().join("work")), 0);
    }

    /// Prints the job's niceness, a child's, and whether the job process is
    /// still the one in the pidfile (cancel kills that process group).
    const PRIO_CMD: &str = "echo \"nice=$(nice) child=$(sh -c nice) io=$(ionice -p $BASHPID 2>&1)\"; \
        p=$(cat \"$PIDFILE\"); [ \"$p\" = \"$BASHPID\" ] && echo same-pid; \
        [ \"$(ps -o pgid= -p $BASHPID | tr -d ' ')\" = \"$p\" ] && echo own-group; exit 7";

    fn prio_job(base: &str, id: &str, os: Os, low_cpu_priority: bool) -> String {
        let env = vec![("PIDFILE".to_string(), format!("{base}/run/{id}.pid"))];
        run_worker_with(
            os,
            low_cpu_priority,
            base,
            &[job_line(&JobLine {
                env: &env,
                ..job(id, PRIO_CMD)
            })],
        )
    }

    fn nice_of(out: &str, key: &str) -> i32 {
        let v = out.split(&format!("{key}=")).nth(1).expect(out);
        v.split_whitespace().next().unwrap().parse().expect(out)
    }

    #[test]
    fn jobs_run_at_low_priority() {
        let base_nice: i32 = String::from_utf8(Command::new("nice").output().unwrap().stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let want = (NICE as i32).max(base_nice);
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        // Windows (Git Bash) execs `nice bash -c`; the same script runs here.
        for os in [Os::Linux, Os::Windows] {
            let out = prio_job(&b, "p1", os, true);
            assert!(nice_of(&out, "nice") >= want, "{os:?} {out}");
            assert!(nice_of(&out, "child") >= want, "{os:?} {out}");
            assert!(
                out.contains("same-pid") && out.contains("own-group"),
                "{os:?} {out}"
            );
            assert_eq!(exit_codes(&out), vec![7], "{os:?} {out}");
        }
        let out = prio_job(&b, "p2", Os::Linux, true);
        if Command::new("ionice").arg("-p").arg("1").output().is_ok() {
            assert!(out.contains("io=best-effort: prio 7"), "{out}");
        }
        // Turned off, jobs keep the worker's priority.
        for os in [Os::Linux, Os::Windows] {
            let out = prio_job(&b, "p3", os, false);
            assert_eq!(nice_of(&out, "nice"), base_nice, "{os:?} {out}");
            assert!(
                out.contains("same-pid") && out.contains("own-group"),
                "{out}"
            );
            assert_eq!(exit_codes(&out), vec![7]);
        }
    }

    #[test]
    fn cancel_kills_low_priority_children() {
        // The Windows-style exec path, cancelled with the Linux kill.
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os: Os::Windows,
            base_dir: &b,
            wid: "w1",
            low_cpu_priority: true,
        })
        .replace(kill_fn(Os::Windows), kill_fn(Os::Linux));
        // Exits 0 when killed, like a taskkilled tree on Windows can: the
        // cancel still reports 143.
        script += &job_line(&job(
            "k1",
            "trap 'exit 0' TERM; sleep 30 & sleep 30; echo survived",
        ));
        script += &job_line(&job("k2", "echo after"));
        let b2 = b.clone();
        let canceller = std::thread::spawn(move || {
            assert!(!dir_wait(&format!("{b2}/run/k1.pid")).is_empty());
            std::thread::sleep(std::time::Duration::from_millis(200));
            run_bash(&cancel_script(Os::Linux, &b2, "k1", true))
        });
        let start = std::time::Instant::now();
        let out = run_bash(&script);
        assert!(canceller.join().unwrap().contains("lb-cancel signalled"));
        assert!(start.elapsed().as_secs() < 15);
        assert!(!out.contains("survived") && out.contains("after"), "{out}");
        assert_eq!(exit_codes(&out), vec![143, 0]);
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
        let line = |rev: Option<&'static str>| {
            job_line(&JobLine {
                job_id: "r1",
                command: "cat f; echo",
                repo: Some(r),
                rev,
                shards: 1,
                ..Default::default()
            })
        };
        // One worker checks out four revisions in a row.
        let first: &'static str = Box::leak(first.into_boxed_str());
        let out = run_worker(
            &b,
            &[
                line(None),
                line(Some("feature")),
                line(Some(first)),
                line(Some("nope")),
            ],
        );
        let text: Vec<&str> = out.lines().filter(|l| !l.starts_with('\x1e')).collect();
        assert_eq!(text[..3], ["one", "two", "one"], "{out}");
        assert!(out.contains("loadbearer: revision nope not found"), "{out}");
        assert_eq!(exit_codes(&out), vec![0, 0, 0, SETUP_FAILED], "{out}");
        assert!(dir.path().join("lb/cache").read_dir().unwrap().count() == 1);
        assert_eq!(entries(&dir.path().join("lb/work")), 0);
    }
}
