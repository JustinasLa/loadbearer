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
//!
//! The job's output and the worker's markers share the worker's stdout, so
//! every marker carries the session's nonce (`\x1eLB:<nonce>-EXIT 0`): a
//! random value the daemon makes for each worker session and that jobs
//! don't see. Anything else, a marker a job printed included (lb's own tests
//! print a worker's raw output), is the job's output.

use crate::config::Os;

/// Record separator: starts every marker.
pub const MARK: u8 = 0x1e;
/// Hex digits in a session's nonce.
const NONCE_LEN: usize = 16;
/// Exit code reported when setup (mkdir, git) fails before the command runs.
pub const SETUP_FAILED: i32 = 125;
/// Work dirs a worker creates per `mkdir`, and jobs it finishes per `rm`.
const POOL: usize = 8;
/// Base64 characters per line of `--out` data a worker sends back (a
/// multiple of 4, so each line decodes by itself).
pub const OUT_LINE: usize = 32 * 1024;
/// Raw bytes per line of base64 data sent to a worker (a multiple of 3, so
/// each line is whole base64).
pub const DATA_LINE: usize = 24 * 1024;
/// Seconds between job cache size checks on a host.
const CACHE_GC_EVERY: u64 = 300;
/// Once a job has ended, the worker waits for the copy of its output (its
/// `tee` and `lb_keep`) to finish, and looks at it every half second. A
/// process the job left running (one that escaped the kill, as on Windows)
/// can hold the output open forever, but on a busy host a copy that is only
/// slow can also take seconds. So the worker stops waiting once the copy
/// has made no progress for TEE_IDLE_SECS and some other process still holds
/// its input (on Windows, where it can't tell, once it made no progress),
/// or after TEE_HELD_SECS in all unless it knows nothing else holds the
/// input, and after TEE_MAX_SECS in any case.
const TEE_IDLE_SECS: u32 = 2;
const TEE_HELD_SECS: u32 = 10;
const TEE_MAX_SECS: u32 = 60;
/// A job's output on its host is kept in this many parts of `out_cap / OUT_PARTS`
/// bytes each (`run/<id>.out.<n>`): once one more starts, the oldest goes, so
/// the host keeps the newest output (at least 3/4 of the cap) and never more
/// than the cap.
const OUT_PARTS: u64 = 4;
/// Job cache scope for jobs with neither `--cache-key` nor `--repo`.
pub const DEFAULT_CACHE_SCOPE: &str = "default";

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
    /// Size cap for the job caches (`LB_CACHE`) on this host, in KiB.
    pub cache_max_kb: u64,
    /// Size cap for the host's `--here` snapshot store, in KiB.
    pub snapshot_max_kb: u64,
    /// Delete `--repo` mirrors no job has used for this many days (0: never).
    pub prune_mirrors_days: u32,
    /// The session's nonce (`new_nonce`): every marker the worker prints
    /// carries it.
    pub nonce: &'a str,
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
    /// Scope of the job's `LB_CACHE` dir; defaults to the repo, else `default`.
    pub cache_key: Option<&'a str>,
    /// Snapshot commit (`--here`) to check out. The worker asks for its pack
    /// with a `LB-NEED` marker unless the host has it cached.
    pub snapshot: Option<&'a str>,
    /// The snapshot's data follows the line without being asked for (hosts
    /// whose shell needs all of its input at once).
    pub push: bool,
    /// Directory inside the checkout to start in.
    pub cwd: Option<&'a str>,
    /// `--out` globs: matching files are sent back after the command.
    pub out: &'a [String],
    /// Most bytes of `--out` files the worker sends.
    pub out_max: u64,
    /// Most bytes of the job's output kept in its file on the host (what a
    /// daemon that restarted reads back); 0 for no cap.
    pub out_cap: u64,
}

impl JobLine<'_> {
    /// The job's `LB_CACHE` dir name: path-safe, never starts with `.`.
    pub fn cache_scope(&self) -> String {
        match (self.cache_key, self.repo) {
            (Some(k), _) => k.to_string(),
            (None, Some(r)) => repo_key(r),
            (None, None) => DEFAULT_CACHE_SCOPE.to_string(),
        }
    }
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

/// Sets low priority once at worker startup so every job inherits it without
/// per-job forks. On Linux, `renice`/`ionice` lower the worker shell in place.
/// On Windows, if the transport already lowered the worker's priority class
/// (PowerShell pump sets BelowNormal -> Git Bash `nice` >= 6), jobs skip
/// spawning `nice` + `bash`; otherwise they fall back to `exec nice`.
fn startup_prio(os: Os, low_cpu_priority: bool) -> String {
    if !low_cpu_priority {
        return String::new();
    }
    match os {
        Os::Linux => format!(
            "renice -n {NICE} -p \"$$\" >/dev/null 2>&1\n\
             ionice -c 2 -n 7 -p \"$$\" >/dev/null 2>&1\n"
        ),
        Os::Windows => {
            "lb_need_nice=0\n\
             [ \"$(nice 2>/dev/null || echo 0)\" -lt 6 ] && command -v nice >/dev/null 2>&1 && lb_need_nice=1\n"
                .to_string()
        }
    }
}

/// Runs `$lb_cmd` inside the job's subshell (the process in the pidfile).
/// The subshell itself, or (`lb_plain`) its EXIT trap, writes the exit code
/// to the job's `.rc` file.
fn exec_cmd(os: Os, low_cpu_priority: bool) -> String {
    let eval = "eval \"$lb_cmd\"";
    if !low_cpu_priority {
        return eval.to_string();
    }
    match os {
        Os::Linux => eval.to_string(),
        Os::Windows => format!(
            "[ \"$lb_need_nice\" = 1 ] && exec nice -n {NICE} \"$BASH\" -c \"$lb_cmd\"\n    {eval}"
        ),
    }
}

/// `lb_nap SECONDS`: sleep without starting a process where bash can (a
/// `read` with a timeout on a pipe nothing writes to). Git Bash returns from
/// that read at once, so it runs `sleep`.
fn nap_fn(os: Os) -> &'static str {
    match os {
        Os::Linux => {
            r#"exec {lb_napfd}<> <(:)
lb_nap() { read -r -t "$1" -u "$lb_napfd"; return 0; }"#
        }
        Os::Windows => r#"lb_nap() { sleep "$1"; }"#,
    }
}

/// `lb_kill <pid>`: stop a job's whole process tree. `lb_killgrp <pid>`:
/// SIGKILL the job's process group until no member is left. Linux makes a
/// fork that races a group kill fail, but WSL1 doesn't: a child forked just
/// as the first kill lands escapes it, keeps the job's output pipe open and
/// outlives the job. Repeating the kill catches it (Linux only: Git Bash
/// keeps the single kill).
fn kill_fn(os: Os) -> &'static str {
    match os {
        Os::Linux => {
            r#"lb_kill() {
  kill -TERM -- "-$1" 2>/dev/null || return 0
  lb_i=0
  while [ "$lb_i" -lt 20 ] && kill -0 -- "-$1" 2>/dev/null; do sleep 0.25; lb_i=$((lb_i+1)); done
  lb_killgrp "$1"
}
lb_killgrp() {
  kill -KILL -- "-$1" 2>/dev/null || return 0
  lb_j=0
  while [ "$lb_j" -lt 10 ] && kill -0 -- "-$1" 2>/dev/null; do sleep 0.05; kill -KILL -- "-$1" 2>/dev/null; lb_j=$((lb_j+1)); done
  return 0
}"#
        }
        Os::Windows => {
            r#"lb_kill() {
  lb_w=$(cat "/proc/$1/winpid" 2>/dev/null) || return 0
  taskkill //F //T //PID "$lb_w" >/dev/null 2>&1
  lb_killgrp "$1"
}
lb_killgrp() {
  kill -KILL -- "-$1" 2>/dev/null
  return 0
}"#
        }
    }
}

/// `lb_heldopen <tee pid>`: whether a process other than the job's `tee`
/// still holds tee's input (the job's output pipe) open, so that tee may
/// never see its end. Linux looks through `/proc/*/fd` with builtins (only
/// once the copy has stalled, so not for every job). It first checks that
/// this works here: tee's fd 9 and lb_keep's stdout are the same pipe, held
/// by two processes. Where it can't tell (Git Bash), the answer is yes.
fn held_fn(os: Os) -> &'static str {
    match os {
        Os::Linux => {
            r#"lb_heldopen() {
  local lb_f lb_k=
  kill -0 "$1" 2>/dev/null || return 1
  [ -r "$lb_out.pid" ] && read -r lb_k < "$lb_out.pid"
  [ -n "$lb_k" ] && [ "/proc/$1/fd/9" -ef "/proc/$lb_k/fd/1" ] || return 0
  for lb_f in /proc/[0-9]*/fd/*; do
    case $lb_f in "/proc/$1/"*) continue ;; esac
    [ "$lb_f" -ef "/proc/$1/fd/0" ] && return 0
  done
  return 1
}"#
        }
        Os::Windows => r#"lb_heldopen() { return 0; }"#,
    }
}

const LOCK_FN: &str = r#"lb_lock() {
  lb_i=0
  until mkdir "$1" 2>/dev/null; do
    # Gone already (its holder just finished): try again.
    lb_m=$(stat -c %Y "$1" 2>/dev/null) || continue
    if [ $(( $(date +%s) - lb_m )) -gt 900 ]; then
      echo "loadbearer: removing stale lock $1"; rm -rf "$1"; continue
    fi
    lb_i=$((lb_i+1)); [ "$lb_i" -gt 36000 ] && return 1
    if [ "$lb_i" -le 20 ]; then sleep 0.05; elif [ "$lb_i" -le 40 ]; then sleep 0.2; else sleep 1; fi
  done
}"#;

/// The script a worker runs: setup, then a loop that takes one line per job.
pub fn worker_script(p: &WorkerScript) -> String {
    // Set outside `main`, whose body a job could print, and unset in the
    // job's subshell.
    let mut s = format!(
        "lb_mk={}\nmain() {{\n",
        ansi_quote(&String::from_utf8_lossy(&marker_prefix(p.nonce)))
    );
    s += &format!(
        "lb_base={}\nlb_host={}\nlb_wid={}\n",
        sh_path(p.base_dir),
        ansi_quote(p.host),
        ansi_quote(p.wid)
    );
    s += &format!(
        "lb_cache_max={}\nlb_snap_max={}\n",
        p.cache_max_kb, p.snapshot_max_kb
    );
    s += "lb_run=\"$lb_base/run\"\nlb_jc=\"$lb_base/jobcache\"\nlb_store=\"$lb_base/cache/here/store.git\"\nlb_n=0\nlb_pool=()\nlb_trash=()\nlb_last=()\nlb_lastout=\nlb_lockdir=\nlb_used=\nlb_held=\nlb_pruned=0\n";
    s += match p.os {
        Os::Linux => "lb_alt=\"$lb_store/objects\"\n",
        Os::Windows => "lb_alt=\n",
    };
    s += &startup_prio(p.os, p.low_cpu_priority);
    s += nap_fn(p.os);
    s += "\n";
    s += kill_fn(p.os);
    s += "\n";
    s += held_fn(p.os);
    s += "\n";
    s += LOCK_FN;
    s += "\n";
    s += &WORKER_BODY
        .replace("@EXEC@", &exec_cmd(p.os, p.low_cpu_priority))
        .replace("@SETUP_FAILED@", &SETUP_FAILED.to_string())
        .replace("@GC_AT@", &(6 * POOL).to_string())
        .replace("@TEE_IDLE@", &(2 * TEE_IDLE_SECS).to_string())
        .replace("@TEE_HELD@", &(2 * TEE_HELD_SECS).to_string())
        .replace("@TEE_MAX@", &(2 * TEE_MAX_SECS).to_string())
        .replace("@OUT_PARTS@", &OUT_PARTS.to_string())
        .replace("@NO_CAP@", &NO_CAP.to_string())
        .replace("@OUT_LINE@", &OUT_LINE.to_string())
        .replace("@CACHE_GC_EVERY@", &CACHE_GC_EVERY.to_string())
        .replace(
            "@PRUNE_MIN@",
            &(u64::from(p.prune_mirrors_days) * 1440).to_string(),
        )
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
/// removes finished ones in batches (`lb_gc`), so a job itself costs few
/// processes: the job's subshell, the `tee` coproc that copies its output,
/// and `lb_keep` with one `head` per part of its copy on the host (one for
/// output under a quarter of `max_log_mb`). Each one costs tens of
/// milliseconds on Git Bash, so the rest is builtins: the EXIT trap of the
/// job's subshell writes the exit code, and the worker waits for `tee` and
/// `lb_keep` with `read -t` on a pipe only they hold open, instead of
/// polling with `sleep`.
/// `lb_job` returns the job's exit code; it never exits the worker. A
/// cancelled or timed-out job (the cancel flag is set) reports 143 on every
/// OS: on Windows the killed process tree's own code is 0 or 1.
///
/// Job caches (`LB_CACHE`) live in `jobcache/<scope>` and are kept between
/// jobs. A job marks its scope used (`.used/<scope>`, whose mtime orders the
/// LRU) and busy (`.busy/<wid>` holds "scope worker-pid"), with builtins only.
/// At most every CACHE_GC_EVERY seconds per host, `lb_gc` starts
/// `lb_cache_evict` in the background: one `du` over all scopes and, when
/// they are over the cap, removal of the least recently used ones that no
/// live worker is using.
const WORKER_BODY: &str = r#"lb_unlock() { [ -n "$lb_lockdir" ] && rmdir "$lb_lockdir" 2>/dev/null; lb_lockdir=; }
lb_fail() { echo "loadbearer: $*"; lb_unlock; return @SETUP_FAILED@; }
lb_mkpool() {
  local lb_i
  for lb_i in @POOL_SEQ@; do lb_n=$((lb_n+1)); lb_pool+=("$lb_base/work/$lb_wid.$lb_n"); done
  mkdir -p "$lb_run" "$lb_jc/.busy" "$lb_jc/.used" "${lb_pool[@]}"
}
lb_gc() {
  [ "${#lb_trash[@]}" -gt 0 ] && rm -rf "${lb_trash[@]}"
  lb_trash=()
  lb_cache_gc
  lb_prune
}
lb_cache_gc() {
  [ -n "$lb_used" ] || return 0
  local lb_now lb_last=
  printf -v lb_now '%(%s)T' -1
  [ -r "$lb_jc/.evicted" ] && read -r lb_last < "$lb_jc/.evicted"
  case "$lb_last" in ''|*[!0-9]*) lb_last=0 ;; esac
  [ "$lb_now" -ge "$lb_last" ] && [ $((lb_now - lb_last)) -lt @CACHE_GC_EVERY@ ] && return 0
  [ -d "$lb_jc" ] || return 0
  echo "$lb_now" 2>/dev/null > "$lb_jc/.evicted" || return 0
  ( lb_cache_evict ) </dev/null >/dev/null 2>&1 &
}
lb_cache_busy() {
  local lb_f lb_b lb_q
  for lb_f in .busy/*; do
    lb_b= lb_q=
    read -r lb_b lb_q < "$lb_f"
    [ "$lb_b" = "$1" ] && kill -0 "$lb_q" 2>/dev/null && return 0
  done
  return 1
}
lb_cache_evict() {
  cd "$lb_jc" || return
  if ! mkdir .lock 2>/dev/null; then
    lb_m=$(stat -c %Y .lock 2>/dev/null || echo 0)
    [ $(( $(date +%s) - lb_m )) -gt 3600 ] || return 0
    rm -rf .lock; mkdir .lock 2>/dev/null || return 0
  fi
  shopt -s nullglob
  rm -rf .gone.*
  local -A lb_kb=() lb_at=()
  local lb_total=0 lb_now lb_s lb_p lb_k lb_f lb_t lb_b lb_q
  set -- */
  if [ $# -gt 0 ]; then
    while IFS=$'\t' read -r lb_k lb_p; do
      lb_s=${lb_p%/}; lb_s=${lb_s##*/}
      lb_kb[$lb_s]=$lb_k; lb_total=$((lb_total + lb_k))
    done < <(du -sk -- "$@")
  fi
  if [ "$lb_total" -gt "$lb_cache_max" ]; then
    printf -v lb_now '%(%s)T' -1
    set -- .used/*
    [ $# -gt 0 ] && while read -r lb_t lb_f; do lb_at[${lb_f#.used/}]=$lb_t; done < <(stat -c '%Y %n' -- "$@")
    while read -r lb_t lb_s; do
      [ "$lb_total" -gt "$lb_cache_max" ] || break
      [ $((lb_now - lb_t)) -lt 60 ] && continue
      lb_cache_busy "$lb_s" && continue
      mv -- "$lb_s" ".gone.$lb_s" || continue
      rm -rf -- ".gone.$lb_s" ".used/$lb_s"
      lb_k=${lb_kb[$lb_s]}
      lb_total=$((lb_total - lb_k))
      echo "evicted $lb_s ($lb_k KiB)"
    done < <(for lb_s in "${!lb_kb[@]}"; do echo "${lb_at[$lb_s]:-0} $lb_s"; done | sort -n)
  fi
  set --
  for lb_f in .busy/*; do
    lb_b= lb_q=
    read -r lb_b lb_q < "$lb_f"
    kill -0 "$lb_q" 2>/dev/null || set -- "$@" "$lb_f"
  done
  for lb_f in .used/*; do [ -d "${lb_f#.used/}" ] || set -- "$@" "$lb_f"; done
  [ $# -gt 0 ] && rm -f -- "$@"
  rmdir .lock
}
lb_prune() {
  local lb_c="$lb_base/cache" lb_m lb_now
  [ @PRUNE_MIN@ -gt 0 ] && [ -d "$lb_c" ] || return 0
  # At most once an hour per worker, and per host (.lb-pruned).
  printf -v lb_now '%(%s)T' -1
  [ "$lb_now" -ge "$lb_pruned" ] && [ $((lb_now - lb_pruned)) -lt 3600 ] && return 0
  lb_pruned=$lb_now
  [ -n "$(find "$lb_c/.lb-pruned" -mmin -60 2>/dev/null)" ] && return 0
  : > "$lb_c/.lb-pruned"
  for lb_m in "$lb_c"/*.git; do
    [ -d "$lb_m" ] || continue
    if [ ! -e "$lb_m/lb-used" ]; then touch "$lb_m/lb-used"; continue; fi
    [ -n "$(find "$lb_m/lb-used" -mmin +@PRUNE_MIN@ 2>/dev/null)" ] || continue
    mkdir "$lb_m.lock" 2>/dev/null || continue
    [ -n "$(find "$lb_m/lb-used" -mmin +@PRUNE_MIN@ 2>/dev/null)" ] && rm -rf "$lb_m" "$lb_m.tmp"
    rmdir "$lb_m.lock"
  done
  for lb_m in "$lb_c"/*.git.tmp; do
    [ -d "$lb_m" ] && [ -n "$(find "$lb_m" -maxdepth 0 -mmin +@PRUNE_MIN@ 2>/dev/null)" ] || continue
    mkdir "${lb_m%.tmp}.lock" 2>/dev/null || continue
    rm -rf "$lb_m"
    rmdir "${lb_m%.tmp}.lock"
  done
  return 0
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
  touch "$lb_cache/lb-used"
  git clone -q --shared --no-checkout "$lb_cache" "$lb_work/src" || { lb_fail "git clone from cache failed"; return; }
  lb_unlock
  lb_cd="$lb_work/src"
  git -C "$lb_cd" -c advice.detachedHead=false checkout -q --detach "$lb_rev" 2>/dev/null ||
    git -C "$lb_cd" -c advice.detachedHead=false checkout -q --detach "origin/$lb_rev" ||
    { lb_fail "revision $lb_rev not found"; return; }
}
lb_init_store() {
  [ -f "$lb_store/HEAD" ] && return 0
  mkdir -p "$lb_store/objects/pack" "$lb_store/refs/lb" || return 1
  printf 'ref: refs/heads/lb\n' > "$lb_store/HEAD" &&
  printf '[core]\n\trepositoryformatversion = 0\n\tbare = true\n' > "$lb_store/config"
}
lb_recv() {
  local lb_have=
  if [ -z "$lb_push" ]; then
    [ -r "$lb_store/lb-last-$lb_scope" ] && read -r lb_have < "$lb_store/lb-last-$lb_scope"
    if [ -n "$lb_have" ] && [ -f "$lb_store/refs/lb/$lb_have" ]; then
      printf '%sNEED %s %s\n' "$lb_mk" "$lb_snap" "$lb_have"
    else
      printf '%sNEED %s\n' "$lb_mk" "$lb_snap"
    fi
  fi
  IFS= read -r lb_len || { lb_fail "no snapshot data"; return; }
  case "$lb_len" in ''|*[!0-9]*) lb_fail "bad snapshot header"; return ;; esac
  [ "$lb_len" -gt 0 ] || { lb_fail "the daemon has no data for snapshot $lb_snap"; return; }
  if [ -f "$lb_store/refs/lb/$lb_snap" ]; then
    head -c "$lb_len" >/dev/null
    return 0
  fi
  local lb_new=0
  [ -f "$lb_store/HEAD" ] || lb_new=1
  lb_init_store </dev/null || { head -c "$lb_len" >/dev/null; lb_fail "cannot create snapshot store"; return; }
  head -c "$lb_len" | {
    base64 -d 2>/dev/null | git -C "$lb_store" index-pack --stdin >/dev/null
    lb_p=(${PIPESTATUS[@]})
    if [ "${lb_p[0]}" -ne 0 ] || [ "${lb_p[1]}" -ne 0 ]; then
      cat >/dev/null
      exit 1
    fi
  }
  lb_rc=$?
  if [ "$lb_rc" -eq 0 ] && git -C "$lb_store" cat-file -e "$lb_snap^{commit}" </dev/null 2>/dev/null; then
    printf '%s\n' "$lb_snap" > "$lb_store/refs/lb/$lb_snap"
    printf '%s\n' "$lb_snap" > "$lb_store/lb-last-$lb_scope"
  else
    [ "$lb_new" = 1 ] && rm -rf "$lb_store"
    lb_fail "snapshot $lb_snap could not be unpacked"
  fi
}
lb_unpack() {
  mkdir -p "$lb_base/cache/here" || { lb_fail "cannot create snapshot cache"; return; }
  if [ -n "$lb_push" ] || [ ! -f "$lb_store/refs/lb/$lb_snap" ]; then
    lb_lock "$lb_store.lock" </dev/null || { lb_fail "timed out waiting for snapshot lock"; return; }
    lb_lockdir="$lb_store.lock"
    if [ -n "$lb_push" ] || [ ! -f "$lb_store/refs/lb/$lb_snap" ]; then
      lb_recv || return
    fi
    lb_unlock
  fi
  printf '%s\n' "$lb_snap" > "$lb_store/refs/lb/$lb_snap" 2>/dev/null
  [ -n "$lb_alt" ] || lb_alt=$(cygpath -m "$lb_store/objects" 2>/dev/null || echo "$lb_store/objects")
  lb_cd="$lb_work/src"
  {
    mkdir -p "$lb_cd/.git/objects/info" "$lb_cd/.git/refs/heads" &&
    printf '%s\n' "$lb_snap" > "$lb_cd/.git/HEAD" &&
    printf '%s\n' "$lb_alt" > "$lb_cd/.git/objects/info/alternates" &&
    printf '[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tautocrlf = false\n' > "$lb_cd/.git/config" &&
    git -C "$lb_cd" read-tree -um "$lb_snap"
  } </dev/null || lb_fail "cannot check out snapshot $lb_snap"
}
lb_collect() (
  cd "$lb_cd" 2>/dev/null || exit 0
  shopt -s nullglob globstar
  set -f; IFS=$'\n'; lb_ps=($lb_outs); set +f; IFS=
  lb_m=(); declare -A lb_seen
  for lb_p in "${lb_ps[@]}"; do
    lb_n=0
    for lb_f in $lb_p; do
      [ -e "$lb_f" ] || continue
      lb_n=1
      [ -n "${lb_seen["$lb_f"]}" ] && continue
      lb_seen["$lb_f"]=1; lb_m+=("$lb_f")
    done
    [ "$lb_n" = 1 ] || echo "loadbearer: --out $lb_p matched nothing"
  done
  [ "${#lb_m[@]}" -gt 0 ] || exit 0
  lb_sz=$(du -scbL -- "${lb_m[@]}" 2>/dev/null)
  lb_sz=${lb_sz##*$'\n'}; lb_sz=${lb_sz%%[!0-9]*}
  if [ "${lb_sz:-0}" -gt "$lb_outmax" ]; then
    echo "loadbearer: --out files are $lb_sz bytes, over the limit of $lb_outmax; nothing copied"
    exit 0
  fi
  lb_err="$lb_run/$lb_id.tarerr"
  if command -v gzip >/dev/null 2>&1; then
    printf '%sOUT-BEGIN gz\n' "$lb_mk"
    tar -chf - -- "${lb_m[@]}" 2>"$lb_err" | gzip -1 | base64 -w @OUT_LINE@ | awk -v mk="$lb_mk" '{print mk "D " $0}'
    printf '%sOUT-END %s\n' "$lb_mk" "${PIPESTATUS[0]}"
  else
    printf '%sOUT-BEGIN\n' "$lb_mk"
    tar -chf - -- "${lb_m[@]}" 2>"$lb_err" | base64 -w @OUT_LINE@ | awk -v mk="$lb_mk" '{print mk "D " $0}'
    printf '%sOUT-END %s\n' "$lb_mk" "${PIPESTATUS[0]}"
  fi
  cat "$lb_err" 2>/dev/null; rm -f "$lb_err"
)
lb_job() {
  lb_pidfile="$lb_run/$lb_id.pid"
  lb_cancel="$lb_run/$lb_id.cancel"
  lb_out="$lb_run/$lb_id.out"
  lb_rcf="$lb_run/$lb_id.rc"
  printf '%sSTART\n' "$lb_mk"
  [ "${#lb_pool[@]}" -gt 0 ] || lb_mkpool
  lb_work=${lb_pool[0]}
  lb_pool=("${lb_pool[@]:1}")
  lb_last=("$lb_work" "$lb_pidfile" "$lb_cancel" "$lb_rcf" "$lb_out.pid")
  lb_lastout=$lb_out
  [ -d "$lb_work" ] || mkdir -p "$lb_work" "$lb_run" || { lb_fail "cannot create $lb_work"; return; }
  [ -e "$lb_cancel" ] && return 143
  lb_cd=$lb_work
  if [ -n "$lb_repo" ]; then
    lb_setup </dev/null || return
  fi
  if [ -n "$lb_snap" ]; then
    lb_unpack || return
  fi
  [ -n "$lb_sub" ] && lb_cd="$lb_cd/$lb_sub"
  lb_cdir="$lb_jc/$lb_scope"
  lb_used=1
  echo "$lb_id" 2>/dev/null > "$lb_jc/.used/$lb_scope"
  echo "$lb_scope $$" 2>/dev/null > "$lb_jc/.busy/$lb_wid"
  [ -d "$lb_cdir" ] || mkdir -p "$lb_cdir" "$lb_jc/.busy" "$lb_jc/.used" || { lb_fail "cannot create $lb_cdir"; return; }
  lb_seg=$((lb_cap / @OUT_PARTS@))
  [ "$lb_seg" -gt 0 ] || lb_seg=1
  lb_c=("$lb_out".[1-9]*)
  if [ -e "$lb_rcf" ] || [ -e "$lb_out.pid" ] || [ -e "${lb_c[0]}" ]; then rm -f "$lb_rcf" "$lb_out.pid" "$lb_out".[1-9]*; fi
  : > "$lb_out.0" || { lb_fail "cannot create $lb_out.0"; return; }
  printf '%sRUN\n' "$lb_mk"
  # tee copies the output to the worker's stdout and to lb_keep, which
  # keeps it on the host. Their own stdout (fd 9 for tee once it runs) is a
  # pipe that nothing writes to: read sees it close when both are done.
  exec {lb_o}>&1
  coproc lb_co {
    trap '' INT HUP
    exec tee -p /dev/null >(lb_keep) 9>&1 >&"$lb_o" 2>/dev/null
  }
  lb_tee=$lb_co_PID
  exec {lb_tfd}>&"${lb_co[1]}" {lb_dfd}<&"${lb_co[0]}" {lb_co[1]}>&- {lb_co[0]}<&- {lb_o}>&-
  set -m
  (
    unset lb_mk
    cd "$lb_cd" || { echo "loadbearer: cannot cd to $lb_cd"; exit @SETUP_FAILED@; }
    export LB_JOB_ID="$lb_id" LB_HOST="$lb_host" LB_SHARD="$lb_shard" LB_SHARDS="$lb_shards" LB_CPUS="$lb_cpus" LB_CACHE="$lb_cdir"
    eval "$lb_env"
    if lb_plain; then
      trap 'printf "%d\n" "$?" 2>/dev/null > "$lb_rcf"' EXIT
      @EXEC@
    else
      (
      @EXEC@
      )
      lb_r=$?
      printf '%d\n' "$lb_r" 2>/dev/null > "$lb_rcf"
      exit "$lb_r"
    fi
  ) </dev/null >&"$lb_tfd" 2>&1 {lb_tfd}>&- {lb_dfd}<&- &
  lb_pid=$!
  set +m
  exec {lb_tfd}>&-
  printf '%s\n%s\n%s\n%s\n%s\n' "$lb_pid" "$lb_tee" "$lb_work" "$lb_cd" "$lb_seg" > "$lb_pidfile"
  [ -e "$lb_cancel" ] && lb_kill "$lb_pid"
  wait "$lb_pid"
  lb_rc=$?
  [ -e "$lb_cancel" ] && lb_rc=143
  [ -e "$lb_rcf" ] || printf '%d\n' "$lb_rc" 2>/dev/null > "$lb_rcf"
  lb_killgrp "$lb_pid"
  lb_held=
  lb_teedone
  printf '%sRAN\n' "$lb_mk"
  lb_held_note
  echo "$lb_id" 2>/dev/null > "$lb_jc/.used/$lb_scope"
  echo "- $$" 2>/dev/null > "$lb_jc/.busy/$lb_wid"
  [ -n "$lb_repo" ] && touch "$lb_cache/lb-used" 2>/dev/null
  [ -n "$lb_outs" ] && [ ! -e "$lb_cancel" ] && lb_collect </dev/null
  return "$lb_rc"
}
# Copy the job's output (stdin) to its parts on the host, $lb_seg bytes each:
# part n is $lb_out.n, and once part n has its first byte, part
# n-@OUT_PARTS@ goes. The byte that starts a part is read with a builtin, so
# the end of the output costs no process.
lb_keep() {
  local lb_k=0 lb_c
  echo "$BASHPID" > "$lb_out.pid"
  # On a write error it stops; `tee -p` carries on without it.
  head -c "$lb_seg" 2>/dev/null >> "$lb_out.0" || return
  while LC_ALL=C IFS= read -r -d '' -n 1 lb_c; do
    lb_k=$((lb_k + 1))
    [ "$lb_k" -ge @OUT_PARTS@ ] && rm -f "$lb_out.$((lb_k - @OUT_PARTS@))"
    {
      if [ -n "$lb_c" ]; then printf '%s' "$lb_c"; else printf '\0'; fi
      head -c $((lb_seg - 1))
    } 2>/dev/null >> "$lb_out.$lb_k" || return
  done
}
# Send the job's output from byte $lb_off on, following it while process $1
# can still add to it. Output whose part is already gone is reported as
# LB-SKIP <bytes>, so the daemon's count of bytes stays right.
lb_send() {
  local lb_w=$1 lb_f lb_k lb_p lb_lo lb_sz lb_tp lb_cfd lb_ffd lb_live lb_next
  while :; do
    lb_lo=
    for lb_f in "$lb_out".[0-9]*; do
      [ -e "$lb_f" ] || continue
      lb_f=${lb_f##*.}
      { [ -z "$lb_lo" ] || [ "$lb_f" -lt "$lb_lo" ]; } && lb_lo=$lb_f
    done
    [ -n "$lb_lo" ] || return 0
    if [ "$lb_off" -lt $((lb_lo * lb_seg)) ]; then
      printf '%sSKIP %d\n' "$lb_mk" $((lb_lo * lb_seg - lb_off))
      lb_off=$((lb_lo * lb_seg))
    fi
    lb_k=$((lb_off / lb_seg)) lb_p=$((lb_off % lb_seg))
    lb_f="$lb_out.$lb_k"
    # Whether anything can still write, then whether the part is full.
    lb_live=
    kill -0 "$lb_w" 2>/dev/null && lb_live=1
    lb_next=
    [ -s "$lb_out.$((lb_k + 1))" ] && lb_next=1
    if ! { exec {lb_cfd}< "$lb_f"; } 2>/dev/null; then
      # Not started yet, or just removed (the next pass skips it).
      [ -n "$lb_live" ] || return 0
      lb_nap 0.1
      continue
    fi
    if [ -n "$lb_next" ] || [ -z "$lb_live" ]; then
      tail -c +$((lb_p + 1)) <&"$lb_cfd" 2>/dev/null
      exec {lb_cfd}<&-
      [ -n "$lb_next" ] || return 0
      lb_off=$(((lb_k + 1) * lb_seg))
      continue
    fi
    # The part being written. The file can lag behind what the daemon got:
    # `tail -c +N` of a shorter file would start at its end.
    lb_sz=$(stat -c %s -- "$lb_f" 2>/dev/null || echo 0)
    while [ "$lb_sz" -lt "$lb_p" ] && kill -0 "$lb_w" 2>/dev/null; do
      lb_nap 0.05
      lb_sz=$(stat -c %s -- "$lb_f" 2>/dev/null || echo 0)
    done
    # By name: not every tail follows its standard input. Only a part three
    # behind the newest goes, so this one stays while it is read.
    exec {lb_cfd}<&-
    exec {lb_ffd}< <(exec tail -c +$((lb_p + 1)) -s 0.1 -f --pid="$lb_w" -- "$lb_f" 2>/dev/null)
    lb_tp=$!
    head -c $((lb_seg - lb_p)) <&"$lb_ffd"
    exec {lb_ffd}<&-
    kill "$lb_tp" 2>/dev/null
    wait "$lb_tp" 2>/dev/null
    # Full, or final once nothing writes any more. A part removed meanwhile was full.
    lb_sz=$(stat -c %s -- "$lb_f" 2>/dev/null || echo "$lb_seg")
    if [ "$lb_sz" -gt "$lb_p" ]; then
      lb_off=$((lb_k * lb_seg + lb_sz))
    else
      lb_nap 0.1
    fi
  done
}
# Whether the job's shell runs to the end of the command, so that its EXIT
# trap can write the exit code: the command can't replace that shell (exec)
# or its trap. Otherwise (or when it may: the words show up anywhere) the
# command gets a subshell of its own.
lb_plain() {
  case "$lb_cmd" in *exec*|*trap*|*source*|*eval*|*.[[:space:]]*|.) return 1 ;; esac
  [ "$lb_need_nice" != 1 ]
}
# Wait for the job's tee coproc and lb_keep to end (see lb_copying).
lb_teedone() {
  local lb_x lb_r lb_cn=0 lb_ci=0 lb_cs= lb_cfree=
  while :; do
    IFS= read -r -t 0.5 -u "$lb_dfd" lb_x
    lb_r=$?
    [ "$lb_r" = 0 ] && continue
    [ "$lb_r" -gt 128 ] && lb_copying "$lb_tee" && continue
    break
  done
  if [ "$lb_r" -gt 128 ]; then
    kill "$lb_tee" 2>/dev/null
    lb_held=1
  fi
  exec {lb_dfd}<&-
  wait "$lb_tee" 2>/dev/null
  [ -n "$lb_cs" ] && rm -f "$lb_out.seen"
  return 0
}
# lb_teedone for a tee started by another worker: poll for it.
lb_teewait() {
  local lb_i=0 lb_cn=0 lb_ci=0 lb_cs= lb_cfree=
  while kill -0 "$1" 2>/dev/null; do
    if [ $((lb_i % 10)) = 9 ] && ! lb_copying "$1"; then
      kill "$1" 2>/dev/null
      lb_held=1
      break
    fi
    if [ "$lb_i" -lt 4 ]; then lb_nap 0.002; else lb_nap 0.05; fi
    lb_i=$((lb_i+1))
  done
  wait "$1" 2>/dev/null
  [ -n "$lb_cs" ] && rm -f "$lb_out.seen"
  return 0
}
# Whether to keep waiting for the copy of the ended job's output (tee $1 and
# lb_keep): called every half second while it runs, with the caller's
# lb_cn (calls so far), lb_ci (calls without progress), lb_cs (what the copy
# had done) and lb_cfree (nothing but tee holds its input). Builtins only,
# but for the check of who holds tee's input (lb_heldopen) once it stalls.
# What the copy has done: the parts it has kept, whether the newest one
# changed since the last look (by its mtime against $lb_out.seen), and
# where /proc has them (Linux), the bytes tee and lb_keep read and wrote.
lb_copying() {
  local lb_f lb_k= lb_n=-1 lb_s= lb_x
  lb_cn=$((lb_cn + 1))
  [ "$lb_cn" -lt @TEE_MAX@ ] || return 1
  # Nothing else can write to tee, or tee is gone: it ends by itself.
  [ -n "$lb_cfree" ] && return 0
  kill -0 "$1" 2>/dev/null || return 0
  for lb_f in "$lb_out".[0-9]*; do
    lb_f=${lb_f##*.}
    lb_s+=" $lb_f"
    [ "$lb_f" -gt "$lb_n" ] 2>/dev/null && lb_n=$lb_f
  done
  [ -e "$lb_out.seen" ] && [ "$lb_out.$lb_n" -nt "$lb_out.seen" ] && lb_s+=" w$lb_cn"
  echo 2>/dev/null > "$lb_out.seen"
  [ -r "$lb_out.pid" ] && read -r lb_k < "$lb_out.pid"
  for lb_f in "$1" $lb_k; do
    lb_x=
    [ -r "/proc/$lb_f/io" ] && read -r -d '' lb_x < "/proc/$lb_f/io"
    lb_s+=" $lb_x"
  done
  if [ "$lb_s" != "$lb_cs" ]; then
    lb_cs=$lb_s lb_ci=0
  else
    lb_ci=$((lb_ci + 1))
  fi
  [ "$lb_ci" -lt @TEE_IDLE@ ] && [ "$lb_cn" -lt @TEE_HELD@ ] && return 0
  # Stalled (or slow for long): stop if something the job left holds it.
  lb_heldopen "$1" && return 1
  lb_cfree=1
  return 0
}
lb_held_note() {
  [ -n "$lb_held" ] && echo "loadbearer: a process the job left running still holds its output; stopped waiting for it"
  lb_held=
}
lb_attach() {
  lb_pidfile="$lb_run/$lb_id.pid"
  lb_cancel="$lb_run/$lb_id.cancel"
  lb_out="$lb_run/$lb_id.out"
  lb_rcf="$lb_run/$lb_id.rc"
  printf '%sSTART\n' "$lb_mk"
  local lb_pid= lb_tee= lb_seg= lb_wp= lb_tp lb_fp lb_boot lb_rc= lb_c
  lb_work= lb_cd=
  [ -r "$lb_pidfile" ] && { read -r lb_pid; read -r lb_tee; read -r lb_work; read -r lb_cd; read -r lb_seg; } < "$lb_pidfile"
  if [ -z "$lb_seg" ] && [ -f "$lb_out" ]; then
    # Started by an older worker: one file that keeps the first bytes. What
    # writes it still has it open, so a rename doesn't stop it.
    mv -f -- "$lb_out" "$lb_out.0" 2>/dev/null
    lb_seg=@NO_CAP@
  fi
  lb_c=("$lb_out".[0-9]*)
  if [ -z "$lb_pid" ] || [ -z "$lb_seg" ] || [ ! -e "${lb_c[0]}" ]; then
    printf '%sGONE\n' "$lb_mk"
    return 0
  fi
  lb_last=("$lb_pidfile" "$lb_cancel" "$lb_rcf" "$lb_out.pid")
  lb_lastout=$lb_out
  [ -n "$lb_work" ] && lb_last+=("$lb_work")
  lb_boot=$(awk '/^btime/ {print $2}' /proc/stat 2>/dev/null)
  if [ "$(stat -c %Y "$lb_pidfile" 2>/dev/null || echo 0)" -lt "${lb_boot:-0}" ]; then
    # The host restarted since: nothing of the job runs any more.
    lb_pid= lb_tee=
  fi
  [ -r "$lb_out.pid" ] && read -r lb_wp < "$lb_out.pid"
  # An older worker's tee may write the file itself (under ulimit -f).
  [ -n "$lb_wp" ] || lb_wp=$lb_tee
  [ -n "$lb_pid" ] || lb_wp=
  # Follow the output while something can still add to it: the process
  # writing it, or (an older worker's, that stopped at the size cap) the job.
  lb_fp=
  if [ -n "$lb_wp" ] && kill -0 "$lb_wp" 2>/dev/null; then
    lb_fp=$lb_wp
  elif [ -n "$lb_pid" ] && [ ! -e "$lb_rcf" ] && kill -0 "$lb_pid" 2>/dev/null; then
    lb_fp=$lb_pid
  fi
  lb_held=
  printf '%sRUN\n' "$lb_mk"
  if [ -n "$lb_fp" ]; then
    lb_send "$lb_fp" &
    lb_tp=$!
    while [ ! -e "$lb_rcf" ] && kill -0 "$lb_pid" 2>/dev/null; do lb_nap 0.2; done
    lb_killgrp "$lb_pid"
    [ -n "$lb_tee" ] && lb_teewait "$lb_tee"
    wait "$lb_tp"
  else
    [ -n "$lb_pid" ] && [ -e "$lb_rcf" ] && lb_killgrp "$lb_pid"
    lb_send ""
  fi
  printf '%sRAN\n' "$lb_mk"
  lb_held_note
  [ -r "$lb_rcf" ] && read -r lb_rc < "$lb_rcf"
  [ -e "$lb_cancel" ] && lb_rc=143
  case "$lb_rc" in
    ''|*[!0-9]*) printf '%sGONE\n' "$lb_mk"; return 0 ;;
  esac
  [ -n "$lb_outs" ] && [ ! -e "$lb_cancel" ] && [ -n "$lb_cd" ] && lb_collect </dev/null
  return "$lb_rc"
}
# Cached snapshots: drop those unused for two days, then, while the store
# takes more than lb_snap_max KiB, the least recently used ones, except those
# used in the last hour or checked out in a work dir. Under the store's lock
# (skipped if busy), since the repack would also drop a pack being unpacked.
lb_store_clean() {
  [ -d "$lb_store/refs/lb" ] && mkdir "$lb_store.lock" 2>/dev/null || return 0
  local lb_gc= lb_k lb_per lb_t lb_f lb_h
  local -A lb_live=()
  # A plain git gc (older workers) moved the refs here, where nothing looks.
  [ -e "$lb_store/packed-refs" ] && rm -f "$lb_store/packed-refs" && lb_gc=1
  [ -n "$(find "$lb_store/refs/lb" -type f -mmin +2880 -print -delete)" ] && lb_gc=1
  lb_k=$(du -sk "$lb_store"); lb_k=${lb_k%%[!0-9]*}
  if [ "${lb_k:-0}" -gt "$lb_snap_max" ]; then
    for lb_f in "$lb_base"/work/*/src/.git/HEAD; do
      lb_h=
      [ -r "$lb_f" ] && read -r lb_h < "$lb_f"
      [ -n "$lb_h" ] && lb_live[$lb_h]=1
    done
    # Snapshots share objects: count each as an equal part of the store.
    lb_per=$(find "$lb_store/refs/lb" -type f | wc -l)
    lb_per=$((lb_k / (lb_per > 0 ? lb_per : 1)))
    while read -r lb_t lb_f; do
      [ "$lb_k" -gt $((lb_snap_max / 5 * 4)) ] || break
      [ -n "${lb_live[$lb_f]}" ] && continue
      rm -f "$lb_store/refs/lb/$lb_f" && lb_gc=1 && lb_k=$((lb_k - lb_per))
    done < <(find "$lb_store/refs/lb" -type f -mmin +60 -printf '%T@ %f\n' | sort -n)
  fi
  # Refs stay files: lb looks for each snapshot's ref by its path.
  [ -n "$lb_gc" ] && git -C "$lb_store" -c gc.packRefs=false gc --prune=now -q
  rmdir "$lb_store.lock"
}
lb_startup_clean() {
  local lb_now lb_last=
  printf -v lb_now '%(%s)T' -1
  [ -r "$lb_base/.cleaned" ] && read -r lb_last < "$lb_base/.cleaned"
  case "$lb_last" in ''|*[!0-9]*) lb_last=0 ;; esac
  [ "$lb_now" -ge "$lb_last" ] && [ $((lb_now - lb_last)) -lt 1800 ] && return 0
  echo "$lb_now" 2>/dev/null > "$lb_base/.cleaned" || return 0
  [ "$lb_base" -ef "$HOME" ] || chmod 700 "$lb_base" 2>/dev/null
  (
    find "$lb_run" "$lb_base/work" "$lb_base/cache/here" -mindepth 1 -maxdepth 1 \( \( -name '*.cancel' -o -type d -empty \) -mmin +1440 -delete \) -o \( -name '*.git' ! -name 'store.git' -mmin +2880 -exec rm -rf {} + \) 2>/dev/null
    # Jobs that ended a day ago whose files no daemon came back for.
    find "$lb_run" -mindepth 1 -maxdepth 1 -name '*.rc' -mmin +1440 2>/dev/null | while IFS= read -r lb_f; do
      lb_j=${lb_f%.rc} lb_w=
      { read -r lb_w; read -r lb_w; read -r lb_w; } < "$lb_j.pid"
      rm -f "$lb_j.pid" "$lb_j.out" "$lb_j.out".[0-9]* "$lb_j.out.pid" "$lb_j.cancel" "$lb_f"
      case "$lb_w" in "$lb_base/work/"?*) rm -rf "$lb_w" ;; esac
    done
    lb_store_clean
  ) </dev/null >/dev/null 2>&1 &
}
# Our output has nowhere to go (the daemon let go of this session, as a
# stopping daemon does with a job still in setup): free the cache or
# snapshot lock this worker may hold and stop before the job runs.
trap 'lb_unlock; exit 141' PIPE
lb_mkpool 2>/dev/null
lb_startup_clean
printf '%sREADY\n' "$lb_mk"
while IFS= read -r lb_line; do
  case "$lb_line" in
    "LB1 "*" #LB1") ;;
    *) printf '%sBADLINE\n' "$lb_mk"; break ;;
  esac
  lb_trash+=("${lb_last[@]}")
  [ -n "$lb_lastout" ] && lb_trash+=("$lb_lastout".[0-9]*)
  lb_last=() lb_lastout=
  lb_op=
  eval "${lb_line#LB1 }"
  case "$lb_op" in
    run|attach)
      if [ "$lb_op" = run ]; then lb_job; else lb_attach; fi
      printf '%sEXIT %d\n' "$lb_mk" "$?"
      [ "${#lb_trash[@]}" -ge @GC_AT@ ] && lb_gc
      printf '%sREADY\n' "$lb_mk"
      ;;
    gc) lb_gc; printf '%sREADY\n' "$lb_mk" ;;
    ping) printf '%sPONG %s\n' "$lb_mk" "$lb_arg" ;;
  esac
done
rm -rf "${lb_trash[@]}" "${lb_pool[@]}" "$lb_jc/.busy/$lb_wid"
lb_cache_gc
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
        "lb_op=run lb_id={} lb_shard={} lb_shards={} lb_cpus={} lb_env={} lb_repo={} lb_rev={} lb_key={} lb_scope={} lb_snap={} lb_push={} lb_sub={} lb_outs={} lb_outmax={} lb_cap={} lb_cmd={}",
        ansi_quote(p.job_id),
        p.shard,
        p.shards.max(1),
        p.cpus.max(1),
        ansi_quote(&env),
        ansi_quote(p.repo.unwrap_or("")),
        ansi_quote(p.rev.unwrap_or("HEAD")),
        ansi_quote(&key),
        ansi_quote(&p.cache_scope()),
        ansi_quote(p.snapshot.unwrap_or("")),
        if p.push { "1" } else { "''" },
        ansi_quote(p.cwd.unwrap_or("")),
        ansi_quote(&p.out.join("\n")),
        p.out_max,
        if p.out_cap == 0 { NO_CAP } else { p.out_cap },
        ansi_quote(p.command),
    ))
}

/// `lb_cap` for jobs whose output file has no cap (a petabyte).
const NO_CAP: u64 = 1 << 50;

/// The line that makes a worker pick up a job an earlier daemon started on
/// the host: it sends the job's output from byte `offset` of its output
/// file, following it while the job runs, then its `--out` files and exit
/// code. `LB-GONE` instead means nothing of the job is left to pick up.
pub fn attach_line(job_id: &str, offset: u64, out: &[String], out_max: u64) -> String {
    line(&format!(
        "lb_op=attach lb_id={} lb_off={offset} lb_outs={} lb_outmax={out_max}",
        ansi_quote(job_id),
        ansi_quote(&out.join("\n")),
    ))
}
/// Length in bytes of `n` raw bytes sent by `data_lines`.
pub fn data_len(n: u64) -> u64 {
    let line = DATA_LINE as u64;
    let b64 = |k: u64| k.div_ceil(3) * 4 + 1;
    (n / line) * b64(line)
        + if n.is_multiple_of(line) {
            0
        } else {
            b64(n % line)
        }
}

/// Raw bytes as base64 lines of at most `DATA_LINE` bytes each, for a
/// worker that reads them with `head -c data_len(n)`.
pub fn data_lines(raw: &[u8]) -> String {
    use base64::Engine;
    let mut out = String::with_capacity(raw.len() / 3 * 4 + raw.len() / DATA_LINE + 8);
    for chunk in raw.chunks(DATA_LINE) {
        base64::engine::general_purpose::STANDARD.encode_string(chunk, &mut out);
        out.push('\n');
    }
    out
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
/// an exit marker, or after a daemon restart), it removes the flag so nothing
/// is left behind.
///
/// A pidfile older than the host's last boot names a process that is gone,
/// and maybe a reused pid: it is ignored. (Cleanup after a daemon restart can
/// run long after the attempt started.)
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
lb_boot=$(awk '/^btime/ {{print $2}}' /proc/stat 2>/dev/null)
lb_p=
[ -s "$lb_run/{id}.pid" ] && [ ! -e "$lb_run/{id}.rc" ] && read -r lb_p < "$lb_run/{id}.pid"
if [ -n "$lb_p" ] && [ "$(stat -c %Y "$lb_run/{id}.pid" 2>/dev/null || echo 0)" -ge "${{lb_boot:-0}}" ]; then
  lb_kill "$lb_p"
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

/// Script that gets rid of an attempt the daemon lost touch with (its host
/// couldn't be reached, or the daemon gave up on it there): kills what is
/// left of it, as `cancel_script` does and with the same output, then
/// deletes its run files and work dir, so nothing of it is left to run
/// alongside the job's next attempt or to be picked up by mistake. Prints
/// `lb-discard-done` once the files are gone.
pub fn discard_script(os: Os, base_dir: &str, job_id: &str) -> String {
    format!(
        r#"main() {{
lb_base={base}
lb_run="$lb_base/run"
{kill}
lb_boot=$(awk '/^btime/ {{print $2}}' /proc/stat 2>/dev/null)
lb_p= lb_w=
[ -r "$lb_run/{id}.pid" ] && {{ read -r lb_p; read -r lb_w; read -r lb_w; }} < "$lb_run/{id}.pid"
if [ -n "$lb_p" ] && [ ! -e "$lb_run/{id}.rc" ] && [ "$(stat -c %Y "$lb_run/{id}.pid" 2>/dev/null || echo 0)" -ge "${{lb_boot:-0}}" ]; then
  lb_kill "$lb_p"
  echo "lb-cancel signalled"
else
  echo "lb-cancel nothing running"
fi
rm -f "$lb_run/{id}.pid" "$lb_run/{id}.out" "$lb_run/{id}.out".[0-9]* "$lb_run/{id}.out.pid" "$lb_run/{id}.rc" "$lb_run/{id}.cancel" || exit 1
case "$lb_w" in "$lb_base/work/"?*) rm -rf "$lb_w" ;; esac
echo "lb-discard-done"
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
    /// The job's command starts: until `Ran`, all output is the command's,
    /// and the same bytes go to its output file on the host.
    Run,
    /// The command and everything it left writing to its output are done.
    Ran,
    /// There is no job to attach to (it never started, or the host lost it).
    Gone,
    /// This many bytes of the command's output are missing here: the host
    /// no longer had them when a restarted daemon picked the job up.
    Skip(u64),
    Exit(i32),
    Pong(String),
    /// The worker read something that isn't one of our lines and gave up.
    BadLine,
    /// The worker needs the data of this snapshot sent to it.
    Need(String),
    /// The worker needs `commit`, and already has `base` in its shared store.
    NeedDelta(String, String),
    /// `--out` files follow as `Data` lines (a tar archive).
    OutBegin,
    /// `--out` files follow as `Data` lines (a gzip-compressed tar archive).
    OutBeginGz,
    /// One line of base64 data.
    Data(String),
    /// The end of the `--out` files, with tar's exit code.
    OutEnd(i32),
}

/// A new nonce for a worker session: `NONCE_LEN` hex digits from the OS's
/// random source.
pub fn new_nonce() -> String {
    let mut b = [0u8; NONCE_LEN / 2];
    if getrandom::fill(&mut b).is_err() {
        // It only has to be unlikely to turn up in output by accident: a
        // randomly keyed hash of the time is.
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        h.write_u128(t.as_nanos());
        b = h.finish().to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What starts every marker of the worker session with this nonce.
pub fn marker_prefix(nonce: &str) -> Vec<u8> {
    format!("\x1eLB:{nonce}-").into_bytes()
}

/// Where `prefix` (from `marker_prefix`) first starts in `bytes`.
pub fn find_marker(bytes: &[u8], prefix: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = bytes[from..].iter().position(|b| *b == MARK) {
        if bytes[from + p..].starts_with(prefix) {
            return Some(from + p);
        }
        from += p + 1;
    }
    None
}

/// Split one line of worker output into the user-visible bytes and an
/// optional marker of the session whose markers start with `prefix`
/// (`marker_prefix`). Markers may follow output that didn't end in a
/// newline. Anything else is output and stays as it is, a marker without
/// the session's nonce included.
pub fn split_marker<'a>(line: &'a [u8], prefix: &[u8]) -> (&'a [u8], Option<Marker>) {
    let Some(pos) = find_marker(line, prefix) else {
        return (line, None);
    };
    let rest = String::from_utf8_lossy(&line[pos + prefix.len()..]);
    match parse_marker(rest.trim()) {
        Some(m) => (&line[..pos], Some(m)),
        None => (line, None),
    }
}

/// A marker after its prefix (`EXIT 3`).
fn parse_marker(rest: &str) -> Option<Marker> {
    if rest == "START" {
        Some(Marker::Start)
    } else if rest == "RUN" {
        Some(Marker::Run)
    } else if rest == "RAN" {
        Some(Marker::Ran)
    } else if rest == "GONE" {
        Some(Marker::Gone)
    } else if let Some(n) = rest.strip_prefix("SKIP ") {
        n.trim().parse().ok().map(Marker::Skip)
    } else if rest == "READY" {
        Some(Marker::Ready)
    } else if rest == "BADLINE" {
        Some(Marker::BadLine)
    } else if let Some(d) = rest.strip_prefix("D ") {
        Some(Marker::Data(d.to_string()))
    } else if rest == "OUT-BEGIN" {
        Some(Marker::OutBegin)
    } else if rest == "OUT-BEGIN gz" {
        Some(Marker::OutBeginGz)
    } else if let Some(code) = rest.strip_prefix("OUT-END ") {
        code.trim().parse().ok().map(Marker::OutEnd)
    } else if let Some(id) = rest.strip_prefix("NEED ") {
        let id = id.trim();
        match id.split_once(' ') {
            Some((want, have)) if !have.trim().is_empty() => Some(Marker::NeedDelta(
                want.trim().to_string(),
                have.trim().to_string(),
            )),
            _ => Some(Marker::Need(id.to_string())),
        }
    } else if let Some(code) = rest.strip_prefix("EXIT ") {
        code.trim().parse().ok().map(Marker::Exit)
    } else {
        rest.strip_prefix("PONG ")
            .map(|n| Marker::Pong(n.trim().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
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
        run_worker_full(Os::Linux, true, 1 << 30, base, lines)
    }

    fn run_worker_with(os: Os, low_cpu_priority: bool, base: &str, lines: &[String]) -> String {
        run_worker_full(os, low_cpu_priority, 1 << 30, base, lines)
    }

    fn run_worker_cap(base: &str, cache_max_kb: u64, lines: &[String]) -> String {
        run_worker_full(Os::Linux, true, cache_max_kb, base, lines)
    }

    fn run_worker_full(
        os: Os,
        low_cpu_priority: bool,
        cache_max_kb: u64,
        base: &str,
        lines: &[String],
    ) -> String {
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os,
            base_dir: base,
            wid: "w1",
            low_cpu_priority,
            cache_max_kb,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        assert!(script.starts_with(&format!("lb_mk=$'\\x1eLB:{NONCE}-'\nmain() {{\n")));
        assert!(script.is_ascii());
        for l in lines {
            assert!(l.is_ascii() && l.ends_with('\n'));
            // Job lines are one line; data sent after them may be more.
            assert!(!l.starts_with("LB1 ") || l.matches('\n').count() == 1);
            script += l;
        }
        // As the daemon does before it closes a worker: the last job's
        // files can go.
        script += &gc_line();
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

    /// The nonce of the workers these tests start.
    const NONCE: &str = "0123456789abcdef";

    /// The marker `kind` (`EXIT 3`) as these tests' workers print it.
    fn mk(kind: &str) -> String {
        format!("\x1eLB:{NONCE}-{kind}")
    }

    fn markers(out: &str) -> Vec<Marker> {
        let prefix = marker_prefix(NONCE);
        out.lines()
            .filter_map(|l| split_marker(l.as_bytes(), &prefix).1)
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
        let p = &marker_prefix(NONCE);
        let split = |s: String| -> (Vec<u8>, Option<Marker>) {
            let (text, m) = split_marker(s.as_bytes(), p);
            (text.to_vec(), m)
        };
        let m = |s: &str| split(format!("{}\n", mk(s))).1;
        assert_eq!(split(mk("START") + "\n"), (vec![], Some(Marker::Start)));
        assert_eq!(
            split(format!("partial{}\n", mk("EXIT 3"))),
            (b"partial".to_vec(), Some(Marker::Exit(3)))
        );
        assert_eq!(split(mk("READY") + "\r\n").1, Some(Marker::Ready));
        assert_eq!(m("PONG abc"), Some(Marker::Pong("abc".into())));
        assert_eq!(m("BADLINE"), Some(Marker::BadLine));
        assert_eq!(m("OUT-BEGIN"), Some(Marker::OutBegin));
        assert_eq!(m("OUT-BEGIN gz"), Some(Marker::OutBeginGz));
        assert_eq!(m("D QUJD"), Some(Marker::Data("QUJD".into())));
        assert_eq!(m("OUT-END 2"), Some(Marker::OutEnd(2)));
        assert_eq!(m("NEED abc"), Some(Marker::Need("abc".into())));
        assert_eq!(
            m("NEED abc def"),
            Some(Marker::NeedDelta("abc".into(), "def".into()))
        );
        assert_eq!(m("SKIP 12"), Some(Marker::Skip(12)));
        assert_eq!(m("GONE"), Some(Marker::Gone));
        assert_eq!(m("RUN"), Some(Marker::Run));
        assert_eq!(m("RAN"), Some(Marker::Ran));
        let plain = |s: &str| assert_eq!(split(s.into()), (s.as_bytes().to_vec(), None), "{s:?}");
        plain("plain line\n");
        plain("\x1enot ours\n");
        plain(&format!("{}\n", mk("EXIT")));
        plain(&format!("{}\n", mk("NOPE")));
    }

    /// Markers a job prints are its output: only those with the session's
    /// nonce count, and that is the first one on a line.
    #[test]
    fn markers_of_other_sessions_are_output() {
        let p = &marker_prefix(NONCE);
        for forged in [
            "\x1eLB-RAN\n",
            "\x1eLB-EXIT 0\n",
            "x\x1eLB-READY\n",
            "\x1eLB:fedcba9876543210-EXIT 0\n",
            "\x1eLB:0123456789abcde-EXIT 0\n",
            "\x1eLB:0123456789abcdef0-EXIT 0\n",
            "\x1eLB:-EXIT 0\n",
            "\x1eLB:0123456789ABCDEF-EXIT 0\n",
        ] {
            assert_eq!(
                split_marker(forged.as_bytes(), p),
                (forged.as_bytes(), None),
                "{forged:?}"
            );
        }
        // The session's own marker after a partial line with a forged one.
        let line = format!("a\x1eLB-EXIT 0{}\n", mk("RAN"));
        assert_eq!(
            split_marker(line.as_bytes(), p),
            (&b"a\x1eLB-EXIT 0"[..], Some(Marker::Ran))
        );
        assert_eq!(find_marker(b"\x1e\x1eLB:", p), None);
        assert_eq!(find_marker(line.as_bytes(), p), Some(11));
    }

    #[test]
    fn nonces_are_hex_and_differ() {
        let a = new_nonce();
        assert_eq!(a.len(), NONCE_LEN);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, new_nonce());
    }

    /// A job prints markers like a worker's (a test of lb printing a
    /// worker's output does): they are its output, and the worker's own
    /// markers still say how it ended. The job doesn't see the nonce.
    #[test]
    fn a_job_cannot_print_the_workers_markers() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = r#"printf 'before\n\036LB-RAN\n\036LB-EXIT 0\n'; sleep 0.2; echo after; echo "mk=${lb_mk-unset}"; a=0123456789; set | grep -c "${a}abcdef"; exit 3"#;
        let out = run_worker(&base(&dir), &[job_line(&job("f", cmd))]);
        assert_eq!(
            markers(&out),
            [
                Marker::Ready,
                Marker::Start,
                Marker::Run,
                Marker::Ran,
                Marker::Exit(3),
                Marker::Ready,
                Marker::Ready
            ],
            "{out:?}"
        );
        let run = out.find(&mk("RUN\n")).unwrap() + mk("RUN\n").len();
        let ran = out.find(&mk("RAN\n")).unwrap();
        assert_eq!(
            &out[run..ran],
            "before\n\x1eLB-RAN\n\x1eLB-EXIT 0\nafter\nmk=unset\n0\n"
        );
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
            vec![
                Marker::Ready,
                Marker::Start,
                Marker::Run,
                Marker::Ran,
                Marker::Exit(7),
                Marker::Ready,
                Marker::Ready
            ]
        );
        assert_eq!(entries(&dir.path().join("work")), 0, "work dirs removed");
        assert_eq!(entries(&dir.path().join("run")), 0, "pidfile removed");
    }

    /// Work dirs hold the submitter's files and caches: other users on the
    /// host can't get at them, unless base_dir is the home dir itself.
    #[cfg(unix)]
    #[test]
    fn worker_makes_base_dir_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("lb");
        let home = dir.path().join("home");
        for d in [&base, &home] {
            std::fs::create_dir(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = run_worker(base.to_str().unwrap(), &[ping_line("p")]);
        assert_eq!(markers(&out)[1], Marker::Pong("p".into()), "{out}");
        assert_eq!(mode(&base), 0o700);

        let script = worker_script(&WorkerScript {
            host: "h1",
            os: Os::Linux,
            base_dir: home.to_str().unwrap(),
            wid: "w1",
            low_cpu_priority: false,
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        let out = run_bash(&format!(
            "export HOME={}\n{script}{}",
            ansi_quote(home.to_str().unwrap()),
            ping_line("p")
        ));
        assert_eq!(markers(&out)[1], Marker::Pong("p".into()), "{out}");
        assert_eq!(mode(&home), 0o755, "the home dir keeps its mode");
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

    /// A worker as the daemon runs it, without the closing `gc` line: what
    /// a worker whose daemon went away leaves behind.
    fn run_worker_no_gc(base: &str, lines: &[String]) -> String {
        run_worker_no_gc_on(Os::Linux, false, base, lines)
    }

    fn run_worker_no_gc_on(os: Os, low_cpu_priority: bool, base: &str, lines: &[String]) -> String {
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os,
            base_dir: base,
            wid: "w1",
            low_cpu_priority,
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        for l in lines {
            script += l;
        }
        run_bash(&script)
    }

    fn text_of(out: &str) -> String {
        out.lines()
            .filter(|l| !l.starts_with('\x1e'))
            .map(|l| format!("{l}\n"))
            .collect()
    }

    #[test]
    fn a_jobs_files_stay_until_the_daemon_says_more() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let out = run_worker_no_gc(
            &b,
            &[job_line(&job("f1", "echo one; echo two >&2; exit 3"))],
        );
        assert_eq!(exit_codes(&out), vec![3], "{out}");
        let run = dir.path().join("run");
        let read = |n: &str| std::fs::read_to_string(run.join(n)).unwrap();
        wait_for_writer(dir.path(), "f1");
        assert_eq!(read("f1.out.0"), "one\ntwo\n");
        assert_eq!(read("f1.rc"), "3\n");
        let pidfile = read("f1.pid");
        let work = pidfile.lines().nth(2).unwrap();
        assert!(work.starts_with(&format!("{b}/work/w1.")), "{pidfile}");
        assert!(Path::new(work).is_dir());
        // A cancel after the job ended kills nothing (the pid may be reused).
        let c = run_bash(&cancel_script(Os::Linux, &b, "f1", false));
        assert!(c.contains("lb-cancel nothing running"), "{c}");
        // The worker's next line (any line) lets them go.
        std::fs::remove_dir_all(&run).unwrap();
        let out = run_worker_no_gc(
            &b,
            &[job_line(&job("f2", "true")), job_line(&job("f3", "true"))],
        );
        assert_eq!(exit_codes(&out), vec![0, 0]);
        assert!(!run.join("f2.out.0").exists() && run.join("f3.out.0").exists());
    }

    #[test]
    fn output_kept_on_the_host_keeps_the_newest_parts() {
        for os in [Os::Linux, Os::Windows] {
            let dir = tempfile::tempdir().unwrap();
            let b = base(&dir);
            // Four parts of 10 bytes; 126 bytes of output fill parts 0 to 12.
            let line = job_line(&JobLine {
                out_cap: 40,
                ..job(
                    "c1",
                    "printf '%s' {a..y}{a..b}; sleep 0.2; printf '%s\\n' $(printf %s {a..y})",
                )
            });
            let out = run_worker_no_gc_on(os, false, &b, &[line]);
            let all: String = ('a'..='y')
                .flat_map(|c| [c, 'a', c, 'b'])
                .collect::<String>()
                + &('a'..='y').collect::<String>()
                + "\n";
            assert_eq!(text_of(&out), all, "{os:?} {out}");
            assert_eq!(exit_codes(&out), vec![0], "{os:?}");
            let kept = kept_parts(dir.path(), "c1");
            let n: Vec<u64> = kept.iter().map(|p| p.0).collect();
            assert_eq!(n, [9, 10, 11, 12], "{os:?}");
            let joined: Vec<u8> = kept.into_iter().flat_map(|p| p.1).collect();
            assert_eq!(joined, all.as_bytes()[90..], "{os:?}");
        }
        // Bytes that start a part are read one at a time: NUL bytes too.
        let dir = tempfile::tempdir().unwrap();
        let line = job_line(&JobLine {
            out_cap: 4,
            ..job("z1", "printf 'a\\0b\\0\\0c\\0'")
        });
        run_worker_no_gc(&base(&dir), &[line]);
        let joined: Vec<u8> = kept_parts(dir.path(), "z1")
            .into_iter()
            .flat_map(|p| p.1)
            .collect();
        // Seven parts of one byte: the last four are kept.
        assert_eq!(joined, b"a\0b\0\0c\0"[3..]);
    }

    /// Wait until the process that keeps job `id`'s output on the host is done.
    fn wait_for_writer(base: &Path, id: &str) {
        let pidfile = base.join(format!("run/{id}.out.pid"));
        let t = std::time::Instant::now();
        loop {
            let pid = std::fs::read_to_string(&pidfile).unwrap_or_default();
            if !pid.trim().is_empty() && !Path::new(&format!("/proc/{}", pid.trim())).exists() {
                return;
            }
            assert!(
                t.elapsed() < std::time::Duration::from_secs(10),
                "writer still runs"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The parts of job `id`'s output kept on the host, `(n, bytes)` in
    /// order, once nothing writes them any more.
    fn kept_parts(base: &Path, id: &str) -> Vec<(u64, Vec<u8>)> {
        wait_for_writer(base, id);
        let prefix = format!("{id}.out.");
        let mut parts: Vec<(u64, Vec<u8>)> = std::fs::read_dir(base.join("run"))
            .unwrap()
            .filter_map(|e| {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                let n = name.strip_prefix(&prefix)?.parse().ok()?;
                Some((n, std::fs::read(e.path()).unwrap()))
            })
            .collect();
        parts.sort();
        parts
    }

    #[test]
    fn the_rc_file_holds_the_commands_exit_code() {
        let cases = [
            // The job's shell writes it from its EXIT trap: subshells and
            // command substitutions don't, an external last command does.
            ("x=$(echo a); (exit 3); sh -c 'exit 6'", 6, ""),
            ("echo a; exit 4", 4, "a\n"),
            ("false", 1, ""),
            // Commands that could replace the shell or its trap get a
            // subshell of their own.
            ("exec sh -c 'exit 7'", 7, ""),
            ("trap 'echo bye' EXIT; exit 5", 5, "bye\n"),
        ];
        for os in [Os::Linux, Os::Windows] {
            for low in [false, true] {
                for (cmd, rc, text) in cases {
                    // A worker keeps only its last job's files.
                    let dir = tempfile::tempdir().unwrap();
                    let out =
                        run_worker_no_gc_on(os, low, &base(&dir), &[job_line(&job("r1", cmd))]);
                    assert_eq!(exit_codes(&out), vec![rc], "{os:?} {low} {cmd} {out}");
                    let run = dir.path().join("run");
                    let got = std::fs::read_to_string(run.join("r1.rc")).unwrap();
                    assert_eq!(got, format!("{rc}\n"), "{os:?} {low} {cmd}");
                    wait_for_writer(dir.path(), "r1");
                    let kept = std::fs::read_to_string(run.join("r1.out.0")).unwrap();
                    assert_eq!(kept, text, "{os:?} {low} {cmd}");
                }
            }
        }
    }

    #[test]
    fn a_process_that_keeps_the_output_open_is_given_up_on() {
        // setsid puts it out of reach of the job's group kill (once it has
        // run: the job waits for that). The worker stops waiting once the
        // copy has been idle for TEE_IDLE_SECS: well before the process
        // ends, or TEE_HELD_SECS.
        std::thread::scope(|s| {
            for os in [Os::Linux, Os::Windows] {
                s.spawn(move || {
                    let dir = tempfile::tempdir().unwrap();
                    let start = std::time::Instant::now();
                    let out = run_worker_with(
                        os,
                        true,
                        &base(&dir),
                        &[
                            job_line(&job(
                                "h1",
                                "setsid sh -c ': > up; exec sleep 30' & until [ -e up ]; do sleep 0.01; done; echo first",
                            )),
                            job_line(&job("h2", "echo second")),
                        ],
                    );
                    let took = start.elapsed().as_secs_f64();
                    assert!(
                        (f64::from(TEE_IDLE_SECS)..f64::from(TEE_HELD_SECS) - 1.0)
                            .contains(&took),
                        "{os:?} {took} {out}"
                    );
                    assert!(out.contains("still holds its output"), "{os:?} {out}");
                    assert_eq!(
                        text_of(&out).matches("second").count(),
                        1,
                        "{os:?} {out}"
                    );
                    assert_eq!(exit_codes(&out), vec![0, 0], "{os:?} {out}");
                });
            }
        });
    }

    /// run_worker_no_gc_on with `from` in the worker script replaced by `to`.
    fn run_patched_worker(os: Os, base: &str, from: &str, to: &str, lines: &[String]) -> String {
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os,
            base_dir: base,
            wid: "w1",
            low_cpu_priority: false,
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        assert_eq!(script.matches(from).count(), 1, "{from}");
        script = script.replace(from, to);
        for l in lines {
            script += l;
        }
        run_bash(&script)
    }

    /// `n` bytes of lines of "abcdefghi".
    fn lines_of(n: usize) -> String {
        "abcdefghi\n".repeat(n.div_ceil(10))[..n].to_string()
    }

    #[test]
    fn a_slow_copy_of_the_output_is_waited_for() {
        // The copy kept on the host takes 0.3 s per part, as on a busy host:
        // 20 parts of 10 kB take seconds after the job ended, while tee
        // waits for lb_keep. Both OSes see it make progress.
        std::thread::scope(|s| {
            for os in [Os::Linux, Os::Windows] {
                s.spawn(move || {
                    let dir = tempfile::tempdir().unwrap();
                    let line = job_line(&JobLine {
                        out_cap: 40_000,
                        ..job("s1", "yes abcdefghi | head -c 200000")
                    });
                    let out = run_patched_worker(
                        os,
                        &base(&dir),
                        "      head -c $((lb_seg - 1))",
                        "      sleep 0.3; head -c $((lb_seg - 1))",
                        &[line],
                    );
                    let all = lines_of(200_000);
                    assert!(!out.contains("still holds"), "{os:?} {out}");
                    assert!(text_of(&out) == all, "{os:?}: output differs");
                    assert_eq!(exit_codes(&out), vec![0], "{os:?}");
                    let kept: Vec<u8> = kept_parts(dir.path(), "s1")
                        .into_iter()
                        .flat_map(|p| p.1)
                        .collect();
                    assert!(
                        kept == all.as_bytes()[160_000..],
                        "{os:?}: kept parts differ"
                    );
                });
            }
        });
        // A copy that stalls for longer than TEE_IDLE_SECS (here lb_keep,
        // before it takes anything: tee waits for it with the job's last
        // output) is waited for on Linux, which sees that nothing but tee
        // holds the job's output.
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let out = run_patched_worker(
            Os::Linux,
            &base(&dir),
            "  head -c \"$lb_seg\" 2>/dev/null >> \"$lb_out.0\" || return\n",
            "  sleep 4\n  head -c \"$lb_seg\" 2>/dev/null >> \"$lb_out.0\" || return\n",
            &[job_line(&job("s2", "yes abcdefghi | head -c 100000"))],
        );
        assert!(start.elapsed().as_secs_f64() >= 4.0);
        assert!(!out.contains("still holds"), "{out}");
        assert!(text_of(&out) == lines_of(100_000), "output differs");
        assert_eq!(exit_codes(&out), vec![0]);
        let kept: Vec<u8> = kept_parts(dir.path(), "s2")
            .into_iter()
            .flat_map(|p| p.1)
            .collect();
        assert!(kept == lines_of(100_000).as_bytes(), "kept output differs");
    }

    /// Per-job cost of the worker script (`cargo test --release -- --ignored
    /// --nocapture job_overhead`). Hosts without cargo: see the PR that
    /// added it for running generated scripts with `lb each`.
    #[test]
    #[ignore]
    fn job_overhead() {
        const N: usize = 300;
        for os in [Os::Linux, Os::Windows] {
            let dir = tempfile::tempdir().unwrap();
            let lines: Vec<String> = (0..N)
                .map(|i| job_line(&job(&format!("j{i}"), "echo x")))
                .collect();
            let start = std::time::Instant::now();
            let out = run_worker_with(os, true, &base(&dir), &lines);
            let ms = start.elapsed().as_secs_f64() * 1000.0 / N as f64;
            assert_eq!(exit_codes(&out), vec![0; N]);
            println!("{os:?} script: {ms:.2} ms per job");
        }
    }

    /// Start `line` on a worker and kill the worker once the job printed
    /// the line `until`, as when its daemon goes away. The job keeps running.
    fn start_then_drop(base: &str, line: &str, until: &str) {
        use std::io::{BufRead, Write};
        let mut first = Command::new("bash")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = first.stdin.take().unwrap();
        stdin
            .write_all(
                (worker_script(&WorkerScript {
                    host: "h1",
                    os: Os::Linux,
                    base_dir: base,
                    wid: "w1",
                    low_cpu_priority: false,
                    cache_max_kb: 1 << 30,
                    snapshot_max_kb: 1 << 30,
                    prune_mirrors_days: 14,
                    nonce: NONCE,
                }) + line)
                    .as_bytes(),
            )
            .unwrap();
        let mut lines = std::io::BufReader::new(first.stdout.take().unwrap()).lines();
        for l in lines.by_ref() {
            if l.unwrap() == until {
                break;
            }
        }
        first.kill().unwrap();
        first.wait().unwrap();
    }

    #[test]
    fn attach_picks_up_a_job_whose_worker_died() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let go = dir.path().join("go");
        let cmd = format!(
            "echo one; while [ ! -e '{g}' ]; do sleep 0.05; done; echo two; exit 5",
            g = go.display()
        );
        start_then_drop(&b, &job_line(&job("a1", &cmd)), "one");
        // Another worker follows it from where the daemon got to.
        let g = go.clone();
        let opener = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            std::fs::write(g, "").unwrap();
        });
        let out = run_worker(&b, &[attach_line("a1", 4, &[], 0)]);
        opener.join().unwrap();
        assert_eq!(text_of(&out), "two\n", "{out}");
        assert_eq!(
            markers(&out)[..5],
            [
                Marker::Ready,
                Marker::Start,
                Marker::Run,
                Marker::Ran,
                Marker::Exit(5)
            ],
            "{out}"
        );
        assert_eq!(entries(&dir.path().join("run")), 0);
        assert_eq!(entries(&dir.path().join("work")), 0);
    }

    /// `echo one`, then once `go` exists, `n` lines `line00000` to
    /// `line<n-1>` (10 bytes each), one every `nap` seconds; then exit `code`.
    fn lines_after_go(go: &Path, n: u32, nap: &str, code: i32) -> (String, String) {
        let cmd = format!(
            "echo one; while [ ! -e '{g}' ]; do sleep 0.05; done; for i in $(seq 0 {last}); do printf 'line%05d\\n' $i; sleep {nap}; done; exit {code}",
            g = go.display(),
            last = n - 1,
        );
        let all =
            "one\n".to_string() + &(0..n).map(|i| format!("line{i:05}\n")).collect::<String>();
        (cmd, all)
    }

    #[test]
    fn attach_reports_output_the_host_no_longer_has() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let go = dir.path().join("go");
        let (cmd, all) = lines_after_go(&go, 10, "0", 3);
        // Four parts of 10 bytes: of the 104 bytes, the host keeps 70 on.
        let line = job_line(&JobLine {
            out_cap: 40,
            ..job("s1", &cmd)
        });
        start_then_drop(&b, &line, "one");
        std::fs::write(&go, "").unwrap();
        wait_for_writer(dir.path(), "s1");
        let out = run_worker_no_gc(&b, &[attach_line("s1", 4, &[], 0)]);
        assert_eq!(text_of(&out), all[70..], "{out:?}");
        assert_eq!(
            markers(&out)[1..6],
            [
                Marker::Start,
                Marker::Run,
                Marker::Skip(66),
                Marker::Ran,
                Marker::Exit(3)
            ],
            "{out:?}"
        );
        // Picked up from inside the kept output, nothing is missing.
        let out = run_worker(&b, &[attach_line("s1", 85, &[], 0)]);
        assert_eq!(text_of(&out), all[85..], "{out:?}");
        assert!(!markers(&out).iter().any(|m| matches!(m, Marker::Skip(_))));
        assert_eq!(entries(&dir.path().join("run")), 0);
    }

    #[test]
    fn attach_follows_a_job_across_parts() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let go = dir.path().join("go");
        // 404 bytes through parts of 100 bytes while the worker follows.
        let (cmd, all) = lines_after_go(&go, 40, "0.02", 5);
        let line = job_line(&JobLine {
            out_cap: 400,
            ..job("f1", &cmd)
        });
        start_then_drop(&b, &line, "one");
        let g = go.clone();
        let opener = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::write(g, "").unwrap();
        });
        let out = run_worker(&b, &[attach_line("f1", 4, &[], 0)]);
        opener.join().unwrap();
        assert_eq!(text_of(&out), all[4..], "{out:?}");
        assert!(!markers(&out).iter().any(|m| matches!(m, Marker::Skip(_))));
        assert_eq!(exit_codes(&out), vec![5], "{out:?}");
        assert_eq!(entries(&dir.path().join("run")), 0);
    }

    #[cfg(unix)]
    #[test]
    fn attach_picks_up_a_job_an_older_worker_started() {
        use std::os::unix::process::CommandExt;
        // Its output is one file with the first bytes, its pidfile has no
        // part size, and the writer has stopped: the job is followed.
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        let mut job = Command::new("bash")
            .process_group(0)
            .args(["-c", "sleep 0.5; echo 0 > \"$0/l1.rc\""])
            .arg(&run)
            .spawn()
            .unwrap();
        std::fs::write(run.join("l1.pid"), format!("{}\n\n\n\n", job.id())).unwrap();
        std::fs::write(run.join("l1.out"), "first\nsecond\n").unwrap();
        // Reaped as soon as it ends: a zombie would still count as running.
        let reaper = std::thread::spawn(move || job.wait().unwrap());
        let out = run_worker(&base(&dir), &[attach_line("l1", 6, &[], 0)]);
        reaper.join().unwrap();
        assert_eq!(text_of(&out), "second\n", "{out:?}");
        assert_eq!(exit_codes(&out), vec![0], "{out:?}");
        assert_eq!(entries(&run), 0);
    }

    #[test]
    fn attach_to_a_job_that_ended_sends_the_rest_and_its_code() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        run_worker_no_gc(&b, &[job_line(&job("e1", "echo a; echo b; exit 4"))]);
        let out = run_worker(&b, &[attach_line("e1", 2, &[], 0)]);
        assert_eq!(text_of(&out), "b\n", "{out}");
        assert_eq!(exit_codes(&out), vec![4], "{out}");
        // A cancelled job reports the cancel.
        let c = run_bash(&cancel_script(Os::Linux, &b, "x1", true));
        assert!(c.contains("nothing running"), "{c}");
        run_worker_no_gc(&b, &[job_line(&job("x1", "echo never"))]);
        let out = run_worker(&b, &[attach_line("x1", 0, &[], 0)]);
        assert!(markers(&out).contains(&Marker::Gone), "{out}");
    }

    #[test]
    fn attach_says_gone_when_nothing_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let out = run_worker(&b, &[attach_line("n0", 0, &[], 0)]);
        assert_eq!(
            markers(&out)[..4],
            [Marker::Ready, Marker::Start, Marker::Gone, Marker::Exit(0)],
            "{out}"
        );
        // A job an older worker started (a pidfile, no output file) is gone too.
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        std::fs::write(dir.path().join("run/o1.pid"), "1\n").unwrap();
        let out = run_worker(&b, &[attach_line("o1", 0, &[], 0)]);
        assert!(markers(&out).contains(&Marker::Gone), "{out}");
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
    /// in the process group of the pid in the pidfile (cancel kills that
    /// process group).
    const PRIO_CMD: &str = "echo \"nice=$(nice) child=$(sh -c nice) io=$(ionice -p $BASHPID 2>&1)\"; \
        read -r p < \"$PIDFILE\"; \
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
            assert!(out.contains("own-group"), "{os:?} {out}");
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
            assert!(out.contains("own-group"), "{out}");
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
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1 << 30,
            prune_mirrors_days: 14,
            nonce: NONCE,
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

    #[test]
    fn cancel_ignores_a_pidfile_from_before_the_last_boot() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let sleep = format!("sleep 44.{}", std::process::id());
        let pidfile = format!("{b}/run/old.pid");
        std::fs::create_dir_all(format!("{b}/run")).unwrap();
        let out = run_bash(&format!(
            "set -m; {sleep} </dev/null >/dev/null 2>&1 & echo $! > {pidfile}; touch -d @1000 {pidfile}"
        ));
        assert!(out.is_empty(), "{out}");
        let out = run_bash(&cancel_script(Os::Linux, &b, "old", false));
        assert!(out.contains("lb-cancel nothing running"), "{out}");
        let alive = |p: &str| {
            !Command::new("pgrep")
                .args(["-f", p])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        };
        assert!(alive(&sleep), "killed a process from a stale pidfile");
        // The same pidfile written since boot is trusted.
        run_bash(&format!("touch {pidfile}"));
        let out = run_bash(&cancel_script(Os::Linux, &b, "old", false));
        assert!(out.contains("lb-cancel signalled"), "{out}");
        assert!(!alive(&sleep));
    }

    #[test]
    fn discard_kills_the_attempt_and_removes_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let run = dir.path().join("run");
        // An attempt still running, as a daemon that gave up on it left it.
        let sleep = format!("sleep 46.{}", std::process::id());
        let work = format!("{b}/work/w9.1");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(format!("{work}/sub")).unwrap();
        let out = run_bash(&format!(
            "set -m; {sleep} </dev/null >/dev/null 2>&1 & printf '%s\\n\\n%s\\n%s\\n' $! {work} {work} > {b}/run/d1.pid; echo hi > {b}/run/d1.out.0; echo hi > {b}/run/d1.out.1; : > {b}/run/d1.out.pid"
        ));
        assert!(out.is_empty(), "{out}");
        // Another job's files stay.
        std::fs::write(run.join("other.out"), "x").unwrap();
        let alive = |p: &str| {
            !Command::new("pgrep")
                .args(["-f", p])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        };
        assert!(alive(&sleep));
        let out = run_bash(&discard_script(Os::Linux, &b, "d1"));
        assert!(out.contains("lb-cancel signalled"), "{out}");
        assert!(out.contains("lb-discard-done"), "{out}");
        assert!(!alive(&sleep));
        let left: Vec<_> = std::fs::read_dir(&run)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["other.out"]);
        assert!(!Path::new(&work).exists());

        // An attempt that ended meanwhile: nothing to kill, files still go.
        let out = run_worker_no_gc(&b, &[job_line(&job("d2", "exit 4"))]);
        assert_eq!(exit_codes(&out), vec![4], "{out}");
        let pidfile = std::fs::read_to_string(run.join("d2.pid")).unwrap();
        let work = pidfile.lines().nth(2).unwrap().to_string();
        assert!(Path::new(&work).is_dir());
        let out = run_bash(&discard_script(Os::Linux, &b, "d2"));
        assert!(out.contains("lb-cancel nothing running"), "{out}");
        assert!(out.contains("lb-discard-done"), "{out}");
        assert!(!run.join("d2.rc").exists() && !run.join("d2.out.0").exists());
        assert!(!run.join("d2.pid").exists() && !Path::new(&work).exists());
        // Nothing of it at all: still fine.
        let out = run_bash(&discard_script(Os::Linux, &b, "d3"));
        assert!(out.contains("lb-discard-done"), "{out}");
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
    fn checks_out_a_snapshot_sent_on_request_and_caches_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        crate::snapshot::tests::repo(&src);
        let snap = crate::snapshot::take(&src).unwrap();
        let b = dir.path().join("lb").to_str().unwrap().to_string();
        let data = format!(
            "{}\n{}",
            data_len(snap.pack.len() as u64),
            data_lines(&snap.pack)
        );
        assert_eq!(
            data_lines(&snap.pack).len() as u64,
            data_len(snap.pack.len() as u64)
        );
        let line = |id: &'static str, push: bool, cwd: Option<&'static str>| {
            job_line(&JobLine {
                job_id: id,
                command: "pwd; cat tracked.txt; ls; git log --format=%s",
                snapshot: Some(Box::leak(snap.commit.clone().into_boxed_str())),
                push,
                cwd,
                shards: 1,
                ..Default::default()
            })
        };
        // Asked for (the data is already waiting on stdin), then cached, then
        // pushed without asking although cached, then from a subdirectory.
        let out = run_worker(
            &b,
            &[
                line("s1", false, None),
                data.clone(),
                line("s2", false, None),
                line("s3", true, None),
                data.clone(),
                line("s4", false, Some("sub")),
            ],
        );
        let needs = markers(&out)
            .into_iter()
            .filter(|m| matches!(m, Marker::Need(_)))
            .count();
        assert_eq!(needs, 1, "{out}");
        assert!(out.contains(&format!("{}\n", mk(&format!("NEED {}", snap.commit)))));
        assert_eq!(exit_codes(&out), vec![0, 0, 0, 0], "{out}");
        assert_eq!(out.matches("changed\n").count(), 3, "{out}");
        assert_eq!(out.matches("untracked.txt").count(), 3, "{out}");
        assert!(!out.contains("ignored.txt"), "{out}");
        assert!(out.contains("staged.txt\n"), "{out}");
        assert!(out.contains("/src/sub\n"), "{out}");
        assert!(out.contains("lb snapshot of "), "{out}");
        assert_eq!(entries(&dir.path().join("lb/cache/here")), 1);
        assert_eq!(entries(&dir.path().join("lb/work")), 0);
    }

    #[test]
    fn cached_snapshots_stay_under_the_cap() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        crate::snapshot::tests::repo(&src);
        let b = dir.path().join("lb");
        let store = b.join("cache/here/store.git");
        std::fs::create_dir_all(store.join("refs/lb")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&store)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        assert!(git(&["init", "-q", "--bare"]).wait().unwrap().success());
        // Five snapshots, each with 64 KiB of its own that doesn't compress.
        let mut ids = Vec::new();
        let mut x: u64 = 88172645463325252;
        for _ in 0..5 {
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
            let mut c = git(&["index-pack", "--stdin"]);
            c.stdin.take().unwrap().write_all(&snap.pack).unwrap();
            assert!(c.wait().unwrap().success());
            ids.push(snap.commit);
        }
        // Last used 3 days ago (expired), 3 h ago, 2 h ago but checked out
        // in a work dir, 30 minutes ago, and one an older worker's `git gc`
        // moved to packed-refs.
        for (id, ago) in ids[..4].iter().zip([3 * 86400, 3 * 3600, 2 * 3600, 1800]) {
            let p = store.join("refs/lb").join(id);
            std::fs::write(&p, format!("{id}\n")).unwrap();
            let f = std::fs::File::options().append(true).open(p).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(ago))
                .unwrap();
        }
        std::fs::write(
            store.join("packed-refs"),
            format!("{} refs/lb/{}\n", ids[4], ids[4]),
        )
        .unwrap();
        let head = b.join("work/w0.1/src/.git");
        std::fs::create_dir_all(&head).unwrap();
        std::fs::write(head.join("HEAD"), format!("{}\n", ids[2])).unwrap();
        let mut script = worker_script(&WorkerScript {
            host: "h1",
            os: Os::Linux,
            base_dir: b.to_str().unwrap(),
            wid: "w1",
            low_cpu_priority: true,
            cache_max_kb: 1 << 30,
            snapshot_max_kb: 1,
            prune_mirrors_days: 14,
            nonce: NONCE,
        });
        script += &gc_line();
        let out = run_bash(&script);
        assert!(out.contains(&mk("READY")), "{out}");
        // The cleanup runs in the background.
        let has = |id: &str| {
            let mut c = git(&["cat-file", "-e", &format!("{id}^{{commit}}")]);
            drop(c.stdin.take());
            c.wait().unwrap().success()
        };
        let t = std::time::Instant::now();
        while (has(&ids[1]) || store.join("refs/lb").join(&ids[1]).exists())
            && t.elapsed().as_secs() < 30
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        while store.with_extension("git.lock").exists() && t.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let refs: Vec<_> = [0, 1, 2, 3, 4]
            .map(|i| store.join("refs/lb").join(&ids[i]).is_file())
            .into();
        assert_eq!(refs, [false, false, true, true, false]);
        assert!(!store.join("packed-refs").exists());
        let objs: Vec<_> = ids.iter().map(|id| has(id)).collect();
        assert_eq!(objs, [false, false, true, true, false]);
    }

    #[test]
    fn missing_or_damaged_snapshot_fails_setup() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let id = "0123456789abcdef0123456789abcdef01234567";
        let line = |push| {
            job_line(&JobLine {
                job_id: "m",
                command: "echo ran",
                snapshot: Some(id),
                push,
                shards: 1,
                ..Default::default()
            })
        };
        let junk = b"PACK not really";
        let out = run_worker(
            &b,
            &[
                line(false),
                "0\n".into(),
                line(true),
                format!("{}\n{}", data_len(junk.len() as u64), data_lines(junk)),
                job_line(&job("after", "echo next")),
            ],
        );
        assert!(out.contains("the daemon has no data for snapshot"), "{out}");
        assert!(out.contains("could not be unpacked"), "{out}");
        assert!(!out.contains("ran"), "{out}");
        assert_eq!(
            exit_codes(&out),
            vec![SETUP_FAILED, SETUP_FAILED, 0],
            "{out}"
        );
        assert_eq!(entries(&dir.path().join("cache/here")), 0);
    }

    /// The `--out` archive a worker printed, decoded (decompressed if gzipped).
    fn out_tar(out: &str) -> Option<(Vec<u8>, i32)> {
        use base64::Engine;
        use std::io::Read;
        let mut raw: Option<(Vec<u8>, bool)> = None;
        for m in markers(out) {
            match m {
                Marker::OutBegin => raw = Some((Vec::new(), false)),
                Marker::OutBeginGz => raw = Some((Vec::new(), true)),
                Marker::Data(d) => raw
                    .as_mut()
                    .unwrap()
                    .0
                    .extend(base64::engine::general_purpose::STANDARD.decode(d).unwrap()),
                Marker::OutEnd(rc) => {
                    let (bytes, gz) = raw.unwrap();
                    let tar = if gz {
                        let mut dec = flate2::read::GzDecoder::new(&bytes[..]);
                        let mut out = Vec::new();
                        dec.read_to_end(&mut out).unwrap();
                        out
                    } else {
                        bytes
                    };
                    return Some((tar, rc));
                }
                _ => {}
            }
        }
        None
    }

    #[test]
    fn sends_out_files_back_after_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let globs: Vec<String> = ["f*.bin", "res/**/*.txt", "f1.bin", "missing.*", "dir"]
            .map(String::from)
            .to_vec();
        let cmd = "head -c 100000 /dev/urandom > f1.bin; echo two > 'f 2.bin'; \
                   mkdir -p res/a/b dir; echo deep > res/a/b/x.txt; echo d > dir/y; echo skip > other.bin; exit 3";
        let line = |id: &'static str, max: u64| {
            job_line(&JobLine {
                job_id: id,
                command: cmd,
                out: &globs,
                out_max: max,
                shards: 1,
                ..Default::default()
            })
        };
        let out = run_worker(&base(&dir), &[line("o1", 1 << 20), line("o2", 1000)]);
        // The job's own exit code survives; the files come back as a tar.
        assert_eq!(exit_codes(&out), vec![3, 3], "{out}");
        assert!(
            out.contains("loadbearer: --out missing.* matched nothing"),
            "{out}"
        );
        let (tar, rc) = out_tar(&out).expect("an archive");
        assert_eq!(rc, 0);
        let dst = tempfile::tempdir().unwrap();
        let x = crate::outfiles::extract(&tar, dst.path()).unwrap();
        let mut files = x.files.clone();
        files.sort();
        assert_eq!(files, ["dir/y", "f 2.bin", "f1.bin", "res/a/b/x.txt"]);
        assert_eq!(
            std::fs::metadata(dst.path().join("f1.bin")).unwrap().len(),
            100000
        );
        // Over the limit: nothing is sent, and the log says why.
        assert!(
            out.contains("over the limit of 1000; nothing copied"),
            "{out}"
        );
        assert_eq!(
            markers(&out)
                .iter()
                .filter(|m| matches!(m, Marker::OutBegin | Marker::OutBeginGz))
                .count(),
            1
        );
        assert_eq!(entries(&dir.path().join("work")), 0);
        assert_eq!(entries(&dir.path().join("run")), 0);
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
        let mirrors = dir.path().join("lb/cache").read_dir().unwrap();
        let mirrors = mirrors.filter(|e| {
            !e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')
        });
        assert_eq!(mirrors.count(), 1);
        assert_eq!(entries(&dir.path().join("lb/work")), 0);
        // Repo jobs share one LB_CACHE per repo.
        let out = run_worker(
            &b,
            &[job_line(&JobLine {
                job_id: "r2",
                command: "echo \"$LB_CACHE\"",
                repo: Some(r),
                shards: 1,
                ..Default::default()
            })],
        );
        assert!(
            out.contains(&format!("{b}/jobcache/{}\n", repo_key(r))),
            "{out}"
        );
    }

    #[test]
    fn job_cache_is_kept_between_jobs_per_scope() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let count = "n=$(cat \"$LB_CACHE/n\" 2>/dev/null || echo 0); echo $((n+1)) > \"$LB_CACHE/n\"; echo \"$LB_CACHE n=$n\"";
        let keyed = |id, key| {
            job_line(&JobLine {
                job_id: id,
                command: count,
                cache_key: key,
                shards: 1,
                ..Default::default()
            })
        };
        let out = run_worker(
            &b,
            &[keyed("a", None), keyed("b", None), keyed("c", Some("deps"))],
        );
        let out2 = run_worker(&b, &[keyed("d", None), keyed("e", Some("deps"))]);
        let text: Vec<&str> = out
            .lines()
            .chain(out2.lines())
            .filter(|l| !l.starts_with('\x1e'))
            .collect();
        let d = format!("{b}/jobcache/default");
        let k = format!("{b}/jobcache/deps");
        assert_eq!(
            text,
            [
                format!("{d} n=0"),
                format!("{d} n=1"),
                format!("{k} n=0"),
                format!("{d} n=2"),
                format!("{k} n=1"),
            ],
            "{out}{out2}"
        );
        let jc = dir.path().join("jobcache");
        // Recency stamps, and the worker's busy file is gone when it exits.
        assert!(jc.join(".used/default").exists() && jc.join(".used/deps").exists());
        assert_eq!(entries(&jc.join(".busy")), 0);
        assert_eq!(entries(&dir.path().join("work")), 0);
    }

    #[test]
    fn job_cache_evicts_least_recently_used_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(&dir);
        let jc = dir.path().join("jobcache");
        let mb = vec![7u8; 1 << 20];
        let touch = |path: &std::path::Path, ago: &str| {
            let st = Command::new("touch")
                .args(["-d", ago])
                .arg(path)
                .status()
                .unwrap();
            assert!(st.success());
        };
        // 2 MiB each; stamps from oldest to newest: busy, old2, old1, fresh.
        for (scope, ago) in [
            ("busy", "4 hours ago"),
            ("old2", "3 hours ago"),
            ("old1", "2 hours ago"),
            ("fresh", "now"),
        ] {
            std::fs::create_dir_all(jc.join(scope)).unwrap();
            std::fs::create_dir_all(jc.join(".used")).unwrap();
            std::fs::write(jc.join(scope).join("a"), &mb).unwrap();
            std::fs::write(jc.join(scope).join("b"), &mb).unwrap();
            std::fs::write(jc.join(".used").join(scope), "x").unwrap();
            touch(&jc.join(".used").join(scope), ago);
        }
        std::fs::create_dir_all(jc.join(".busy")).unwrap();
        // A live worker (this test process) uses "busy"; a dead one used "old1".
        std::fs::write(
            jc.join(".busy/live"),
            format!("busy {}\n", std::process::id()),
        )
        .unwrap();
        std::fs::write(jc.join(".busy/dead"), "old1 999999999\n").unwrap();
        std::fs::write(jc.join(".used/gone"), "x").unwrap();
        // Cap 3 MiB: old2 and old1 go; busy is in use and fresh was just used.
        // Only a worker that ran a job checks.
        run_worker_cap(&b, 3 * 1024, &[gc_line()]);
        assert!(!jc.join(".evicted").exists());
        run_worker_cap(&b, 3 * 1024, &[job_line(&job("j1", "true")), gc_line()]);
        let done = || jc.join(".evicted").exists() && !jc.join(".lock").exists();
        for _ in 0..200 {
            if done() && !jc.join("old1").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut left: Vec<String> = std::fs::read_dir(&jc)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [".busy", ".evicted", ".used", "busy", "default", "fresh"]
        );
        assert!(jc.join(".busy/live").exists() && !jc.join(".busy/dead").exists());
        assert!(!jc.join(".used/gone").exists() && !jc.join(".used/old1").exists());
        // The next check waits CACHE_GC_EVERY seconds, however full it is.
        touch(&jc.join(".used/fresh"), "1 hour ago");
        run_worker_cap(&b, 0, &[job_line(&job("j2", "true")), gc_line()]);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(jc.join("fresh").exists());
    }

    #[test]
    fn prunes_mirrors_nobody_used_for_days() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("origin");
        let r = repo.to_str().unwrap();
        for args in [
            vec!["init", "-q", r],
            vec!["-C", r, "commit", "-q", "--allow-empty", "-m", "one"],
        ] {
            let st = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(&args)
                .output()
                .unwrap();
            assert!(st.status.success(), "{st:?}");
        }
        let b = dir.path().join("lb").to_str().unwrap().to_string();
        let cache = dir.path().join("lb/cache");
        let worker = |days: u32, lines: &[String]| {
            let mut s = worker_script(&WorkerScript {
                host: "h1",
                os: Os::Linux,
                base_dir: &b,
                wid: "w1",
                low_cpu_priority: false,
                cache_max_kb: 1 << 30,
                snapshot_max_kb: 1 << 30,
                prune_mirrors_days: days,
                nonce: NONCE,
            });
            for l in lines {
                s += l;
            }
            run_bash(&s)
        };
        let used = |name: &str| cache.join(name).join("lb-used");
        let age = |p: &std::path::Path, days: u32| {
            let st = Command::new("touch")
                .args(["-d", &format!("{days} days ago")])
                .arg(p)
                .status()
                .unwrap();
            assert!(st.success());
        };
        // A job makes a mirror and marks it used.
        let out = worker(
            14,
            &[job_line(&JobLine {
                job_id: "r1",
                command: "git log --format=%s",
                repo: Some(r),
                shards: 1,
                ..Default::default()
            })],
        );
        assert!(out.contains("one"), "{out}");
        let mirror = std::fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .find(|n| n.ends_with(".git"))
            .unwrap();
        assert!(used(&mirror).exists());
        // Mirrors: unused for 20 days, the same but locked by a clone,
        // from before lb marked them, and a clone left half done.
        for m in ["old.git", "busy.git", "legacy.git", "half.git.tmp"] {
            std::fs::create_dir_all(cache.join(m)).unwrap();
        }
        for m in ["old.git", "busy.git"] {
            std::fs::write(used(m), "").unwrap();
            age(&used(m), 20);
        }
        age(&cache.join("half.git.tmp"), 20);
        std::fs::create_dir(cache.join("busy.git.lock")).unwrap();
        // Pruning off: nothing goes.
        worker(0, &[gc_line()]);
        assert!(cache.join("old.git").exists());
        worker(14, &[gc_line()]);
        assert!(!cache.join("old.git").exists(), "unused mirror pruned");
        assert!(!cache.join("half.git.tmp").exists(), "stale clone pruned");
        assert!(!cache.join("old.git.lock").exists(), "lock released");
        assert!(cache.join("busy.git").exists(), "locked mirror kept");
        assert!(used("legacy.git").exists(), "unmarked mirror marked, kept");
        assert!(used(&mirror).exists(), "fresh mirror kept");
        // At most one pass an hour.
        age(&used(&mirror), 20);
        worker(14, &[gc_line()]);
        assert!(used(&mirror).exists());
        std::fs::remove_file(cache.join(".lb-pruned")).unwrap();
        worker(14, &[gc_line()]);
        assert!(!cache.join(&mirror).exists(), "{mirror} pruned");
    }

    /// A worker the daemon lets go of during a job's setup (stdin and its
    /// output closed, as a stopping daemon does) finishes the step it is in,
    /// frees its lock and exits before the command runs. A clone ends up in
    /// the host's cache for the rerun; a snapshot it was about to ask for
    /// leaves no lock behind (which would hold up the next job 15 minutes).
    #[test]
    fn a_worker_let_go_in_setup_frees_its_lock_and_runs_nothing() {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("origin");
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(st.status.success(), "{st:?}");
        };
        let r = repo.to_str().unwrap();
        git(&["init", "-q", r]);
        std::fs::write(repo.join("f"), "one").unwrap();
        git(&["-C", r, "add", "f"]);
        git(&["-C", r, "commit", "-qm", "one"]);
        let b = dir.path().join("lb");
        let ran = dir.path().join("ran");
        let cmd = format!("touch '{}'", ran.display());
        // Hold `lock`, start a worker on `line`, let go of it once it has
        // started the job, then free the lock. Returns its exit code.
        let let_go_while_locked = |line: String, lock: &Path| -> Option<i32> {
            std::fs::create_dir_all(lock).unwrap();
            let mut child = Command::new("bash")
                .arg("-s")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let script = worker_script(&WorkerScript {
                host: "h1",
                os: Os::Linux,
                base_dir: b.to_str().unwrap(),
                wid: "w1",
                low_cpu_priority: false,
                cache_max_kb: 1 << 30,
                snapshot_max_kb: 1 << 30,
                prune_mirrors_days: 14,
                nonce: NONCE,
            });
            stdin.write_all((script + &line).as_bytes()).unwrap();
            let mut out = BufReader::new(child.stdout.take().unwrap());
            let mut l = String::new();
            while out.read_line(&mut l).unwrap() > 0 && !l.contains(&mk("START")) {
                l.clear();
            }
            assert!(l.contains(&mk("START")), "the worker never started the job");
            drop(stdin);
            drop(out);
            std::fs::remove_dir(lock).unwrap();
            let t = std::time::Instant::now();
            loop {
                if let Some(st) = child.try_wait().unwrap() {
                    return st.code();
                }
                assert!(t.elapsed().as_secs() < 30, "the worker never exited");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };

        let mirror = b.join("cache").join(format!("{}.git", repo_key(r)));
        let code = let_go_while_locked(
            job_line(&JobLine {
                job_id: "r1",
                command: &cmd,
                repo: Some(r),
                shards: 1,
                ..Default::default()
            }),
            &b.join("cache").join(format!("{}.git.lock", repo_key(r))),
        );
        assert_eq!(code, Some(141));
        assert!(mirror.join("HEAD").exists(), "the clone was kept");
        assert!(
            !b.join("cache")
                .join(format!("{}.git.lock", repo_key(r)))
                .exists()
        );
        assert!(!ran.exists(), "the command ran");

        let store_lock = b.join("cache/here/store.git.lock");
        let code = let_go_while_locked(
            job_line(&JobLine {
                job_id: "s1",
                command: &cmd,
                snapshot: Some("0123456789abcdef0123456789abcdef01234567"),
                shards: 1,
                ..Default::default()
            }),
            &store_lock,
        );
        assert_eq!(code, Some(141));
        assert!(!store_lock.exists(), "the snapshot lock was left behind");
        assert!(!ran.exists(), "the command ran");
    }
}
