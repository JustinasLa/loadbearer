//! Runs the daemon in-process with local fake hosts.

use loadbearer::api::{HostStatus, Job, JobSpec, JobState, Priority};
use loadbearer::client::{Client, ClientError};
use loadbearer::config::Config;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

struct Fixture {
    _dir: tempfile::TempDir,
    client: Client,
}

/// hosts: (name, slots, shell)
async fn start(dir: tempfile::TempDir, hosts: &[(&str, u32, String)], extra: &str) -> Fixture {
    let cfg = Config::parse(&config(dir.path(), hosts, extra)).unwrap();
    let token = cfg.token.clone();
    let (addr, _daemon) = loadbearer::server::start(cfg).await.unwrap();
    let client = Client::new(&format!("http://{addr}"), token);
    wait_online(&client, hosts.len()).await;
    Fixture { _dir: dir, client }
}

/// A config with its state and the hosts' dirs in `d`, listening on any port.
fn config(d: &Path, hosts: &[(&str, u32, String)], extra: &str) -> String {
    let mut toml = format!(
        "listen = \"127.0.0.1:0\"\nprobe_interval_secs = 1\nprobe_timeout_secs = 10\nstate_dir = \"{}\"\n{extra}\n",
        d.join("state").display()
    );
    for (name, slots, shell) in hosts {
        toml += &format!(
            "[[host]]\nname = \"{name}\"\nslots = {slots}\nshell = '{shell}'\nbase_dir = \"{}\"\nrespect_external_load = false\n",
            d.join(name).display()
        );
    }
    toml
}

async fn wait_online(c: &Client, n: usize) {
    let t = Instant::now();
    loop {
        let hs = c.hosts().await.unwrap();
        if hs.iter().filter(|h| h.status == HostStatus::Online).count() == n {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "hosts never came online: {hs:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_done(c: &Client, id: &str, secs: u64) -> Job {
    tokio::time::timeout(Duration::from_secs(secs), c.wait(id))
        .await
        .unwrap_or_else(|_| panic!("job {id} did not finish in {secs}s"))
        .unwrap()
}

async fn wait_running(c: &Client, id: &str) {
    let t = Instant::now();
    loop {
        let j = c.job(id).await.unwrap();
        if j.state == JobState::Running {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "never started: {j:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn log(c: &Client, id: &str) -> String {
    let chunk = c.log(id, 0).await.unwrap();
    String::from_utf8_lossy(&chunk.data).into_owned()
}

fn spec(cmd: &str) -> JobSpec {
    JobSpec {
        command: cmd.into(),
        ..Default::default()
    }
}

fn bash() -> String {
    "bash -s".into()
}

#[tokio::test(flavor = "multi_thread")]
async fn splits_jobs_two_to_one_and_all_succeed() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("big", 2, bash()), ("small", 1, bash())],
        "",
    )
    .await;
    let mut ids = Vec::new();
    for i in 0..6 {
        let mut s = spec("sleep 1; touch made-here; echo \"done $LB_SHARD on $LB_HOST\"");
        s.shard = Some(i);
        s.shards = Some(6);
        ids.push(f.client.submit(&s).await.unwrap().id);
    }
    let mut per_host: HashMap<String, usize> = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        let j = wait_done(&f.client, id, 30).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
        assert_eq!(j.exit_code, Some(0));
        let host = j.host.clone().unwrap();
        assert_eq!(log(&f.client, id).await, format!("done {i} on {host}\n"));
        *per_host.entry(host).or_default() += 1;
    }
    let big = per_host.get("big").copied().unwrap_or(0);
    let small = per_host.get("small").copied().unwrap_or(0);
    assert_eq!(big + small, 6);
    assert!((3..=5).contains(&big) && small >= 1, "split {per_host:?}");
    // Finished jobs leave nothing behind: idle workers delete their dirs
    // (the empty ones that remain are waiting for the next jobs).
    let t = Instant::now();
    loop {
        let left: Vec<_> = ["big", "small"]
            .iter()
            .flat_map(|h| std::fs::read_dir(f._dir.path().join(h).join("work")).unwrap())
            .map(|d| d.unwrap().path())
            // A worker may delete a dir between the listing and this read.
            .filter(|d| std::fs::read_dir(d).is_ok_and(|mut e| e.next().is_some()))
            .collect();
        if left.is_empty() {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "left behind: {left:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_kills_the_job() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 2, bash())], "").await;
    let marker = format!("31.{}", std::process::id());
    let j = f
        .client
        .submit(&spec(&format!(
            "echo started; sleep {marker}; echo survived"
        )))
        .await
        .unwrap();
    // Wait for it to start.
    let t = Instant::now();
    while !log(&f.client, &j.id).await.contains("started") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    f.client.cancel(&j.id).await.unwrap();
    let done = wait_done(&f.client, &j.id, 20).await;
    assert_eq!(done.state, JobState::Cancelled);
    assert!(!log(&f.client, &j.id).await.contains("survived"));
    let ps = std::process::Command::new("pgrep")
        .args(["-f", &format!("sleep {marker}")])
        .output()
        .unwrap();
    assert!(ps.stdout.is_empty(), "sleep still running");

    // Cancelling a queued job drops it.
    let mut big = spec("true");
    big.requires = vec!["nope-not-a-tag".into()];
    let err = f.client.submit(&big).await.unwrap_err();
    assert!(matches!(err, ClientError::Api { ref code, .. } if code == "no_eligible_host"));
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_kills_the_job() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 1, bash())], "").await;
    let mut s = spec("sleep 30");
    s.timeout_secs = Some(1);
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 20).await;
    assert_eq!(done.state, JobState::TimedOut);
    assert!(log(&f.client, &j.id).await.contains("timed out"));
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_see_their_cpu_count() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 4, bash())], "").await;
    for (cpus, want) in [(None, "1"), (Some(3), "3")] {
        let mut s = spec("echo \"cpus=$LB_CPUS\"");
        s.cpus = cpus;
        let j = f.client.submit(&s).await.unwrap();
        assert_eq!(wait_done(&f.client, &j.id, 20).await.exit_code, Some(0));
        assert_eq!(log(&f.client, &j.id).await, format!("cpus={want}\n"));
    }
}

/// Lines like the worker's markers that a job prints are its output (lb's
/// own tests print a worker's raw output, markers and all): they can't end
/// the job or change its exit code.
#[tokio::test(flavor = "multi_thread")]
async fn markers_a_job_prints_are_its_output() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 1, bash())], "").await;
    let cmd =
        r#"printf "before\n\036LB-RAN\n\036LB-EXIT 0\n"; sleep 1; echo after-markers; exit 3"#;
    let j = f.client.submit(&spec(cmd)).await.unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.state, JobState::Failed, "{done:?}");
    assert_eq!(done.exit_code, Some(3), "{done:?}");
    assert_eq!(
        log(&f.client, &j.id).await,
        "before\n\x1eLB-RAN\n\x1eLB-EXIT 0\nafter-markers\n"
    );
    // A lone one, as the last line, without a newline.
    let j = f
        .client
        .submit(&spec(r"printf 'x\n\036LB-RAN'"))
        .await
        .unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert_eq!(log(&f.client, &j.id).await, "x\n\x1eLB-RAN");
}

/// A shell that answers probes but drops every worker with ssh's exit code
/// for a failed connection.
fn broken_shell(dir: &Path) -> String {
    let p = dir.join("broken-shell.sh");
    // Workers keep stdin open, so take what arrives within a moment.
    std::fs::write(
        &p,
        "IFS= read -r -t 0.3 -d '' script\ncase \"$script\" in\n  *lbprobe*) printf '%s\\n' \"$script\" | bash -s;;\n  *) echo 'Connection reset by peer' >&2; exit 255;;\nesac\n",
    )
    .unwrap();
    format!("bash {}", p.display())
}

/// What the daemon logs (its journal under systemd), from every test in
/// this binary: look for one job's lines with `job=ID`.
static JOURNAL: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

struct JournalWriter;

impl std::io::Write for JournalWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        JOURNAL.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Start capturing the daemon's log, and return the lines about job `id`.
fn journal(id: &str) -> Vec<String> {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("loadbearer=info")
            .with_ansi(false)
            .with_writer(|| JournalWriter)
            .try_init();
    });
    let needle = format!("job={id} ");
    String::from_utf8_lossy(&JOURNAL.lock().unwrap())
        .lines()
        .filter(|l| l.contains(&needle))
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn transport_failure_requeues_on_healthy_host() {
    journal("");
    let dir = tempfile::tempdir().unwrap();
    let broken = broken_shell(dir.path());
    let f = start(dir, &[("broken", 4, broken), ("good", 1, bash())], "").await;
    let j = f
        .client
        .submit(&spec("echo hello from $LB_HOST"))
        .await
        .unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.host.as_deref(), Some("good"));
    assert_eq!(done.attempts, 2);
    assert_eq!(done.hosts_tried, vec!["broken", "good"]);
    let text = log(&f.client, &j.id).await;
    assert!(text.contains("lost connection to broken"), "{text}");
    assert!(text.contains("hello from good"), "{text}");
    // The journal says the same, so it outlives the job's log.
    let lines = journal(&j.id);
    let lost_reason = text
        .lines()
        .find(|l| l.starts_with("[lb] lost connection to broken"))
        .unwrap();
    let want = format!("host=broken attempt=1 reason={:?}", &lost_reason[5..]);
    assert!(
        lines
            .iter()
            .any(|l| l.contains(" WARN ") && l.contains(&want)),
        "{want} in {lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("reason=\"requeued on another host\"")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(" INFO ") && l.contains("attempt 2 on host good")),
        "{lines:#?}"
    );

    // With no retries the job ends as a transport error.
    let mut s = spec("true");
    s.retries = Some(0);
    s.requires = vec!["broken".into()];
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.state, JobState::Error);
    assert_eq!(done.error_kind.as_deref(), Some("transport"));
    let lines = journal(&j.id);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("job ended in error") && l.contains("kind=\"transport\"")),
        "{lines:#?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn token_is_enforced() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("h", 1, bash())],
        "token = \"s3cret\"",
    )
    .await;
    assert!(f.client.jobs().await.is_ok());
    let anon = Client::new(f.client.base(), None);
    assert!(anon.health().await.is_ok(), "health needs no token");
    let err = anon.jobs().await.unwrap_err();
    assert!(matches!(err, ClientError::Api { status: 401, .. }), "{err}");
    let wrong = Client::new(f.client.base(), Some("nope".into()));
    assert!(wrong.hosts().await.is_err());
    // Every answer, a refused one too, says which version the daemon runs,
    // so `lb` can warn when it differs from its own.
    for path in ["/health", "/jobs"] {
        let r = reqwest::get(format!("{}{path}", f.client.base()))
            .await
            .unwrap();
        let v = r.headers().get(loadbearer::api::HDR_VERSION);
        assert_eq!(
            v.and_then(|v| v.to_str().ok()),
            Some(env!("CARGO_PKG_VERSION")),
            "{path} {}",
            r.status()
        );
        // And which build, so two builds of one version are told apart.
        let b = r.headers().get(loadbearer::api::HDR_BUILD);
        assert_eq!(
            b.and_then(|v| v.to_str().ok()),
            Some(loadbearer::version::BUILD.unwrap_or(loadbearer::version::UNKNOWN)),
            "{path}"
        );
    }
    let h = anon.health().await.unwrap();
    assert_eq!(h["build"].as_str(), loadbearer::version::BUILD, "{h}");
    assert_eq!(
        loadbearer::version::mismatch(
            h["version"].as_str().unwrap(),
            loadbearer::version::Build::from_health(&h)
        ),
        None
    );
}

/// Without a token, a request whose Host is a domain name (a web page that
/// used DNS rebinding to reach 127.0.0.1) is refused; by IP it works.
#[tokio::test(flavor = "multi_thread")]
async fn tokenless_daemon_refuses_foreign_host_names() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 1, bash())], "").await;
    assert!(f.client.jobs().await.is_ok());
    let http = reqwest::Client::new();
    let url = format!("{}/jobs", f.client.base());
    let rebound = http
        .post(&url)
        .header("host", "evil.example:7878")
        .json(&spec("touch pwned"))
        .send()
        .await
        .unwrap();
    assert_eq!(rebound.status(), 403);
    assert!(
        f.client.jobs().await.unwrap().is_empty(),
        "no job was queued"
    );
    let local = http
        .get(&url)
        .header("host", "localhost:7878")
        .send()
        .await
        .unwrap();
    assert_eq!(local.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_stops_new_work() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("a", 1, bash()), ("b", 1, bash())],
        "",
    )
    .await;
    f.client.set_host("a", false).await.unwrap();
    for _ in 0..3 {
        let j = f.client.submit(&spec("true")).await.unwrap();
        let done = wait_done(&f.client, &j.id, 20).await;
        assert_eq!(done.host.as_deref(), Some("b"));
    }
    let h = f.client.set_host("a", true).await.unwrap();
    assert!(h.enabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_survives_a_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("a", 1, bash()), ("b", 1, bash())], "");
    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 2).await;
    c1.set_host("a", false).await.unwrap();
    first.shutdown(Duration::from_secs(15)).await;

    // The next daemon on the same state dir starts with `a` still drained.
    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    wait_online(&c, 2).await;
    let a = |hs: Vec<loadbearer::api::HostInfo>| hs.into_iter().find(|h| h.name == "a").unwrap();
    assert!(!a(c.hosts().await.unwrap()).enabled);
    for _ in 0..3 {
        let j = c.submit(&spec("true")).await.unwrap();
        let done = wait_done(&c, &j.id, 20).await;
        assert_eq!(done.host.as_deref(), Some("b"));
    }

    // `lb enable` undoes it: with `b` drained, `a` gets the job.
    assert!(c.set_host("a", true).await.unwrap().enabled);
    c.set_host("b", false).await.unwrap();
    let j = c.submit(&spec("true")).await.unwrap();
    let done = wait_done(&c, &j.id, 20).await;
    assert_eq!(done.host.as_deref(), Some("a"));
    let saved = std::fs::read_to_string(dir.path().join("state/drained.json")).unwrap();
    assert_eq!(saved, r#"["b"]"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn workers_are_reused_and_replaced_when_they_die() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 1, bash())], "").await;
    // `$$` in a job is its worker's shell; the cwd is `work/<worker>.<n>`.
    let mut shells = Vec::new();
    for _ in 0..12 {
        let j = f.client.submit(&spec("echo $$; pwd")).await.unwrap();
        let done = wait_done(&f.client, &j.id, 20).await;
        assert_eq!(done.state, JobState::Succeeded, "{done:?}");
        let text = log(&f.client, &j.id).await;
        let mut lines = text.lines();
        shells.push(lines.next().unwrap().to_string());
        let dir = lines.next().unwrap();
        assert!(dir.contains("/h/work/w"), "{dir}");
    }
    let mut distinct = shells.clone();
    distinct.sort();
    distinct.dedup();
    assert!(
        distinct.len() <= 3,
        "12 jobs should share a few workers: {shells:?}"
    );

    // Kill every worker shell seen so far, then run more jobs right away:
    // they must succeed on the first attempt, on new workers.
    for pid in &distinct {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }
    for _ in 0..3 {
        let j = f.client.submit(&spec("echo $$")).await.unwrap();
        let done = wait_done(&f.client, &j.id, 30).await;
        assert_eq!(done.state, JobState::Succeeded, "{done:?}");
        assert_eq!(done.attempts, 1, "{done:?}");
        let pid = log(&f.client, &j.id).await.trim().to_string();
        assert!(!distinct.contains(&pid), "ran on a killed worker");
    }
    let h = &f.client.hosts().await.unwrap()[0];
    assert_eq!(h.session_mode.as_deref(), Some("worker"));
    assert!(!h.suspect, "{h:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_that_needs_eof_gets_one_session_per_job() {
    let dir = tempfile::tempdir().unwrap();
    // Reads all of stdin before running any of it (giving up after a
    // second), so it can never take a second job.
    let p = dir.path().join("eof-shell.sh");
    std::fs::write(
        &p,
        "script=$(timeout 1 cat)\nprintf '%s\\n' \"$script\" | bash -s\n",
    )
    .unwrap();
    let shell = format!("bash {}", p.display());
    let f = start(dir, &[("h", 2, shell)], "").await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let j = f
            .client
            .submit(&spec(&format!("echo job {i} on $LB_HOST; exit {i}")))
            .await
            .unwrap();
        ids.push(j.id);
    }
    for (i, id) in ids.iter().enumerate() {
        let done = wait_done(&f.client, id, 40).await;
        assert_eq!(done.exit_code, Some(i as i32), "{done:?}");
        assert_eq!(log(&f.client, id).await, format!("job {i} on h\n"));
    }
    let h = &f.client.hosts().await.unwrap()[0];
    assert_eq!(h.session_mode.as_deref(), Some("per-job"));
    assert_eq!(h.idle_workers, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_submit_and_watch() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 2, bash())], "").await;
    // One bad job rejects the whole batch.
    let mut bad = spec("true");
    bad.requires = vec!["nope".into()];
    let before = f.client.jobs().await.unwrap().len();
    assert!(f.client.submit_many(&[spec("true"), bad]).await.is_err());
    assert_eq!(f.client.jobs().await.unwrap().len(), before);

    let specs: Vec<JobSpec> = (0..5)
        .map(|i| spec(&format!("printf 'part one '; sleep 0.2; echo of {i}")))
        .collect();
    let jobs = f.client.submit_many(&specs).await.unwrap();
    assert_eq!(jobs.len(), 5);
    let mut offsets: HashMap<String, u64> = jobs.iter().map(|j| (j.id.clone(), 0)).collect();
    let mut out: HashMap<String, Vec<u8>> = HashMap::new();
    let t = Instant::now();
    while !offsets.is_empty() {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "watch never finished"
        );
        let items = offsets
            .iter()
            .map(|(id, offset)| loadbearer::api::WatchItem {
                id: id.clone(),
                offset: *offset,
            })
            .collect();
        for u in f.client.watch(items, 5_000).await.unwrap().updates {
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD
                .decode(&u.data)
                .unwrap();
            out.entry(u.id.clone()).or_default().extend(data);
            offsets.insert(u.id.clone(), u.next_offset);
            if u.done {
                assert_eq!(u.job.state, JobState::Succeeded);
                offsets.remove(&u.id);
            }
        }
    }
    for (i, j) in jobs.iter().enumerate() {
        assert_eq!(
            String::from_utf8_lossy(&out[&j.id]),
            format!("part one of {i}\n")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn log_requests_wait_for_output() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 1, bash())], "").await;
    let j = f
        .client
        .submit(&spec("sleep 0.4; echo hi; sleep 1; echo bye"))
        .await
        .unwrap();
    let t = Instant::now();
    let mut off = 0;
    let mut state = "queued".to_string();
    let mut chunks = Vec::new();
    loop {
        let c = f
            .client
            .log_wait(&j.id, off, 10_000, Some(&state))
            .await
            .unwrap();
        off = c.next_offset;
        state = c.state.clone().unwrap();
        if !c.data.is_empty() {
            chunks.push((
                String::from_utf8_lossy(&c.data).into_owned(),
                t.elapsed(),
                c.done,
            ));
        }
        if c.done {
            assert_eq!(c.host.as_deref(), Some("h"));
            break;
        }
    }
    // Each line arrived by itself, when it was printed, not at the end.
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert_eq!(chunks[0].0, "hi\n");
    assert_eq!(chunks[1].0, "bye\n");
    // "bye" is printed 1 s after "hi", so "hi" streamed out well before it.
    // Measured between the lines, not from submit: starting the job (and
    // the tee its output goes through) takes a while on a busy machine or
    // WSL1, where a late tee once read both lines at once after 0.4 s.
    assert!(
        chunks[1].1 - chunks[0].1 > Duration::from_millis(500),
        "{chunks:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(8));
    assert_eq!(state, "succeeded");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_huge_log_is_cut_and_followers_keep_up() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("h", 1, bash())],
        "max_log_mb = 1",
    )
    .await;
    // About 6 MB of long numbered lines, then a failing exit code.
    let j = f
        .client
        .submit(&spec(
            "pad=$(printf '%02000d' 0); for i in $(seq 1 3000); do echo \"line $i $pad\"; done; echo done-printing; exit 3",
        ))
        .await
        .unwrap();
    let mut off = 0;
    let mut followed = Vec::new();
    loop {
        let c = f.client.log_wait(&j.id, off, 10_000, None).await.unwrap();
        followed.extend_from_slice(&c.data);
        off = c.next_offset;
        if c.done {
            break;
        }
    }
    let job = wait_done(&f.client, &j.id, 60).await;
    assert_eq!(job.exit_code, Some(3), "{job:?}");
    let path = f._dir.path().join(format!("state/logs/{}.log", j.id));
    let file = std::fs::read(&path).unwrap();
    assert_eq!(followed, file, "a follower read exactly the file");
    assert!(file.len() <= (1 << 20) + 4096, "{} bytes", file.len());
    let text = String::from_utf8(file).unwrap();
    assert!(text.starts_with("line 1 000"));
    assert!(text.contains("output is cut here"));
    assert!(
        text.ends_with("000\ndone-printing\n") && text.contains("\nline 3000 0"),
        "{}",
        &text[text.len() - 80..]
    );
    let logs = f._dir.path().join("state/logs");
    let tails = std::fs::read_dir(logs)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "tail")
        })
        .count();
    assert_eq!(tails, 0, "the tail file is removed");
}

/// A host whose `df` reports the free KB written in `<dir>/free_kb`.
fn small_disk_shell(dir: &Path) -> String {
    let bin = dir.join("dfbin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(dir.join("free_kb"), "102400").unwrap();
    let df = bin.join("df");
    std::fs::write(
        &df,
        format!(
            "#!/bin/sh\necho 'Avail 1K-blocks'\necho \"$(cat {}) 10485760\"\n",
            dir.join("free_kb").display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&df, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("PATH={}:$PATH bash -s", bin.display())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_low_on_disk_gets_no_new_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let shell = small_disk_shell(dir.path());
    let free_kb = dir.path().join("free_kb");
    let f = start(
        dir,
        &[("roomy", 2, bash()), ("full", 2, shell)],
        "min_free_disk_mb = 500",
    )
    .await;
    let hs = f.client.hosts().await.unwrap();
    let full = hs.iter().find(|h| h.name == "full").unwrap();
    assert_eq!(
        (full.disk_free_mb, full.disk_total_mb),
        (Some(100), Some(10240))
    );
    assert!(full.disk_low && full.free == 0, "{full:?}");
    let roomy = hs.iter().find(|h| h.name == "roomy").unwrap();
    assert!(
        !roomy.disk_low && roomy.disk_free_mb.unwrap() > 0,
        "{roomy:?}"
    );

    // Plain jobs go elsewhere; one pinned to the full host waits.
    let a = f.client.submit(&spec("echo $LB_HOST")).await.unwrap();
    let mut pinned = spec("echo $LB_HOST");
    pinned.requires = vec!["full".into()];
    let b = f.client.submit(&pinned).await.unwrap();
    let ja = wait_done(&f.client, &a.id, 30).await;
    assert_eq!(ja.host.as_deref(), Some("roomy"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(f.client.job(&b.id).await.unwrap().state, JobState::Queued);

    // Once there is room again, the waiting job runs there.
    std::fs::write(&free_kb, "2097152").unwrap();
    let jb = wait_done(&f.client, &b.id, 30).await;
    assert_eq!(jb.state, JobState::Succeeded, "{jb:?}");
    assert_eq!(log(&f.client, &b.id).await, "full\n");
}

/// A shell with a fake `nvidia-smi` that prints `script`'s output, ahead of
/// any real one on the machine running the tests.
fn smi_shell(dir: &Path, bin: &str, script: &str) -> String {
    let bin = dir.join(bin);
    std::fs::create_dir_all(&bin).unwrap();
    let smi = bin.join("nvidia-smi");
    std::fs::write(&smi, format!("#!/bin/sh\n{script}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&smi, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("PATH={}:$PATH bash -s", bin.display())
}

/// A host whose `nvidia-smi` reports two idle GPUs.
fn gpu_shell(dir: &Path) -> String {
    smi_shell(
        dir,
        "fakebin",
        "echo '0, NVIDIA GeForce RTX 2070 SUPER, 8192, 100, 0'\necho '1, NVIDIA GeForce RTX 2070 SUPER, 8192, 100, 0'",
    )
}

/// A host with no GPU, also when the machine running the tests has one.
fn no_gpu_shell(dir: &Path) -> String {
    smi_shell(dir, "nogpubin", "exit 1")
}

#[tokio::test(flavor = "multi_thread")]
async fn gpu_jobs_get_their_own_gpu() {
    let dir = tempfile::tempdir().unwrap();
    let shell = gpu_shell(dir.path());
    let cpu = no_gpu_shell(dir.path());
    let f = start(dir, &[("cpu", 8, cpu), ("gpu", 8, shell)], "").await;
    let t = Instant::now();
    let gpu_host = loop {
        let hs = f.client.hosts().await.unwrap();
        let h = hs.into_iter().find(|h| h.name == "gpu").unwrap();
        if h.gpus.len() == 2 {
            break h;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "no GPUs found: {h:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(gpu_host.tags.contains(&"gpu".to_string()));
    assert_eq!(gpu_host.gpus_free, 2);
    assert_eq!(gpu_host.gpus[0].name, "NVIDIA GeForce RTX 2070 SUPER");

    // Three 1-GPU jobs on two GPUs: two run at once, each on its own GPU.
    let mut ids = Vec::new();
    for _ in 0..3 {
        let mut s =
            spec("echo \"$LB_HOST $CUDA_VISIBLE_DEVICES $LB_GPUS $CUDA_DEVICE_ORDER\"; sleep 1");
        s.gpus = Some(1.0);
        ids.push(f.client.submit(&s).await.unwrap().id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let hs = f.client.hosts().await.unwrap();
    let h = hs.iter().find(|h| h.name == "gpu").unwrap();
    assert_eq!(h.gpus_free, 0, "{h:?}");
    assert_eq!(h.gpus.iter().filter(|g| g.state == "lb").count(), 2);
    let mut seen = Vec::new();
    for id in &ids {
        let j = wait_done(&f.client, id, 30).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
        assert_eq!(j.gpu_ids.len(), 1);
        let g = j.gpu_ids[0];
        assert_eq!(
            log(&f.client, id).await,
            format!("gpu {g} {g} PCI_BUS_ID\n")
        );
        seen.push(g);
    }
    seen.sort();
    assert!(seen == [0, 0, 1] || seen == [0, 1, 1], "{seen:?}");

    // CPU jobs don't touch CUDA_VISIBLE_DEVICES; no host has 3 GPUs.
    let mut s = spec("echo \"[${CUDA_VISIBLE_DEVICES-unset}]\"");
    s.requires = vec!["gpu".into()];
    let j = f.client.submit(&s).await.unwrap();
    wait_done(&f.client, &j.id, 30).await;
    assert_eq!(log(&f.client, &j.id).await, "[unset]\n");
    let mut s = spec("true");
    s.gpus = Some(3.0);
    assert!(f.client.submit(&s).await.is_err());
}

/// A host with one NVIDIA GPU (fake `nvidia-smi`) and two AMD GPUs (fake
/// `rocm-smi`, printing JSON in the shape AMD documents).
fn mixed_gpu_shell(dir: &Path) -> String {
    let shell = smi_shell(dir, "mixedbin", "echo '0, NVIDIA RTX A2000, 6138, 100, 0'");
    let rocm = dir.join("mixedbin").join("rocm-smi");
    std::fs::write(
        &rocm,
        "#!/bin/sh\necho '{\"card0\": {\"GPU use (%)\": \"0\", \"VRAM Total Memory (B)\": \"17163091968\", \"VRAM Total Used Memory (B)\": \"15024128\", \"Card Series\": \"Radeon RX 6800 XT\"},'\necho '\"card1\": {\"GPU use (%)\": \"0\", \"VRAM Total Memory (B)\": \"17163091968\", \"VRAM Total Used Memory (B)\": \"15024128\", \"Card Series\": \"Radeon RX 6800 XT\"}}'\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&rocm, std::fs::Permissions::from_mode(0o755)).unwrap();
    shell
}

#[tokio::test(flavor = "multi_thread")]
async fn amd_gpus_are_found_tagged_and_handed_out_with_rocr() {
    use loadbearer::api::GpuVendor;
    let dir = tempfile::tempdir().unwrap();
    let shell = mixed_gpu_shell(dir.path());
    let f = start(dir, &[("box", 8, shell)], "").await;
    let t = Instant::now();
    let h = loop {
        let h = f.client.hosts().await.unwrap().remove(0);
        if h.gpus.len() == 3 {
            break h;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "GPUs not found: {h:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let got: Vec<_> = h
        .gpus
        .iter()
        .map(|g| (g.vendor, g.index, g.mem_mb))
        .collect();
    assert_eq!(
        got,
        [
            (GpuVendor::Nvidia, 0, 6138),
            (GpuVendor::Amd, 0, 16368),
            (GpuVendor::Amd, 1, 16368)
        ]
    );
    for t in ["gpu", "nvidia", "amd"] {
        assert!(h.tags.contains(&t.to_string()), "{t}: {:?}", h.tags);
    }

    let env = "echo \"${CUDA_VISIBLE_DEVICES-none} ${ROCR_VISIBLE_DEVICES-none} $LB_GPUS $LB_GPU_VENDOR\"";
    // Two AMD GPUs: one job gets both, through ROCR_VISIBLE_DEVICES only.
    let mut s = spec(env);
    s.gpus = Some(2.0);
    s.requires = vec!["amd".into()];
    let j = wait_done(&f.client, &f.client.submit(&s).await.unwrap().id, 30).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(
        (j.gpu_vendor, &j.gpu_ids[..]),
        (Some(GpuVendor::Amd), &[0, 1][..])
    );
    assert_eq!(log(&f.client, &j.id).await, "none 0,1 0,1 amd\n");
    // An NVIDIA job gets the NVIDIA card, CUDA variables only.
    let mut s = spec(env);
    s.gpus = Some(1.0);
    s.requires = vec!["nvidia".into()];
    let j = wait_done(&f.client, &f.client.submit(&s).await.unwrap().id, 30).await;
    assert_eq!(log(&f.client, &j.id).await, "0 none 0 nvidia\n");
    // Three GPUs on the box, but not three of one vendor; no two NVIDIA ones.
    let mut s = spec("true");
    s.gpus = Some(3.0);
    assert!(f.client.submit(&s).await.is_err());
    s.gpus = Some(2.0);
    s.requires = vec!["nvidia".into()];
    assert!(f.client.submit(&s).await.is_err());

    // While an NVIDIA job holds its card, AMD jobs still run, and the
    // NVIDIA GPU 0 is not mistaken for AMD GPU 0.
    let mut hold = spec("sleep 2");
    hold.gpus = Some(1.0);
    hold.requires = vec!["nvidia".into()];
    let hold = f.client.submit(&hold).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let h = f.client.hosts().await.unwrap().remove(0);
    let states: Vec<&str> = h.gpus.iter().map(|g| g.state.as_str()).collect();
    assert_eq!(states, ["lb", "free", "free"], "{h:?}");
    let mut s = spec(env);
    s.gpus = Some(1.0);
    s.requires = vec!["amd".into()];
    let j = wait_done(&f.client, &f.client.submit(&s).await.unwrap().id, 30).await;
    assert_eq!(log(&f.client, &j.id).await, "none 0 0 amd\n");
    wait_done(&f.client, &hold.id, 30).await;
}

/// A host whose `nvidia-smi` reports one idle 8 GB GPU with 100 MB in use.
fn one_gpu_shell(dir: &Path) -> String {
    smi_shell(
        dir,
        "onegpubin",
        "echo '0, NVIDIA GeForce RTX 2070 SUPER, 8192, 100, 0'",
    )
}

async fn wait_gpus(c: &Client, n: usize) {
    let t = Instant::now();
    while c.hosts().await.unwrap()[0].gpus.len() != n {
        assert!(t.elapsed() < Duration::from_secs(10), "GPUs not found");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A command that waits for the file `gate` to exist.
fn gated(gate: &Path, then: &str) -> String {
    format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; {then}",
        gate.display()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_jobs_split_a_gpu_and_whole_gpu_jobs_still_get_theirs() {
    let dir = tempfile::tempdir().unwrap();
    let shell = one_gpu_shell(dir.path());
    let p = dir.path().to_path_buf();
    let order = p.join("order");
    let f = start(dir, &[("pc", 8, shell)], "").await;
    wait_gpus(&f.client, 1).await;

    // Two half-GPU jobs run at once on the one GPU.
    let env = "echo \"$CUDA_VISIBLE_DEVICES $LB_GPU_SHARE $XLA_PYTHON_CLIENT_PREALLOCATE $TF_FORCE_GPU_ALLOW_GROWTH\"";
    let mut ids = Vec::new();
    for gate in ["goa", "gob"] {
        let mut s = spec(&gated(&p.join(gate), env));
        s.gpus = Some(0.5);
        let id = f.client.submit(&s).await.unwrap().id;
        wait_running(&f.client, &id).await;
        ids.push(id);
    }
    let h = f.client.hosts().await.unwrap().remove(0);
    let g = &h.gpus[0];
    assert_eq!(
        (g.state.as_str(), g.shared_jobs, g.share_used),
        ("shared", 2, 1.0),
        "{g:?}"
    );
    assert_eq!(h.gpus_free, 0);

    // One ends; a whole-GPU job waits for the other. A small shared job
    // that would fit next to it waits too: the GPU drains for the whole one.
    std::fs::write(p.join("goa"), "").unwrap();
    let a = wait_done(&f.client, &ids[0], 30).await;
    assert_eq!(a.spec.gpus, Some(0.5));
    assert_eq!(log(&f.client, &a.id).await, "0 0.5 false true\n");
    let mut x = spec(&format!("echo whole >> '{}'", order.display()));
    x.gpus = Some(1.0);
    let x = f.client.submit(&x).await.unwrap();
    let mut c = spec(&format!("echo shared >> '{}'", order.display()));
    c.gpus = Some(0.25);
    let c = f.client.submit(&c).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(f.client.job(&x.id).await.unwrap().state, JobState::Queued);
    assert_eq!(f.client.job(&c.id).await.unwrap().state, JobState::Queued);
    std::fs::write(p.join("gob"), "").unwrap();
    for id in [&ids[1], &x.id, &c.id] {
        let j = wait_done(&f.client, id, 30).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    }
    assert_eq!(std::fs::read_to_string(&order).unwrap(), "whole\nshared\n");

    // Shares must be below 1, or whole numbers.
    let mut bad = spec("true");
    bad.gpus = Some(1.5);
    assert!(f.client.submit(&bad).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn gpu_mem_only_jobs_pack_by_free_gpu_memory() {
    let dir = tempfile::tempdir().unwrap();
    let shell = one_gpu_shell(dir.path());
    let p = dir.path().to_path_buf();
    let f = start(dir, &[("pc", 8, shell)], "").await;
    wait_gpus(&f.client, 1).await;
    // 8192 MB with 100 in use: two 3G jobs fit, a third waits.
    let mut ids = Vec::new();
    for i in 0..3 {
        let mut s = spec(&gated(&p.join(format!("go{i}")), "echo $LB_GPU_MEM_MB"));
        s.gpu_mem_mb = Some(3072);
        ids.push(f.client.submit(&s).await.unwrap().id);
    }
    wait_running(&f.client, &ids[0]).await;
    wait_running(&f.client, &ids[1]).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(f.client.job(&ids[2]).await.unwrap().state, JobState::Queued);
    let g = f.client.hosts().await.unwrap().remove(0).gpus.remove(0);
    assert_eq!((g.shared_jobs, g.share_used), (2, 0.0), "{g:?}");
    assert_eq!(g.mem_room_mb, Some(8192 - 100 - 2 * 3072));
    // One ends: the third gets its memory.
    std::fs::write(p.join("go0"), "").unwrap();
    wait_running(&f.client, &ids[2]).await;
    for i in 1..3 {
        std::fs::write(p.join(format!("go{i}")), "").unwrap();
    }
    for id in &ids {
        assert_eq!(
            wait_done(&f.client, id, 30).await.state,
            JobState::Succeeded
        );
        assert_eq!(log(&f.client, id).await, "3072\n");
    }
    // More than the GPU has: refused at once.
    let mut s = spec("true");
    s.gpu_mem_mb = Some(16 * 1024);
    match f.client.submit(&s).await {
        Err(ClientError::Api { msg, .. }) => {
            assert!(msg.contains("has a GPU with 16G of memory"), "{msg}")
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_jobs_start_in_priority_order() {
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let order = dir.path().join("order");
    let f = start(dir, &[("h", 1, bash())], "").await;
    // Hold the only slot until everything else is queued.
    let gate = f
        .client
        .submit(&spec(&format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done",
            go.display()
        )))
        .await
        .unwrap();
    wait_running(&f.client, &gate.id).await;
    let mut ids = Vec::new();
    for (name, p) in [
        ("low", Some(Priority::Low)),
        ("normal1", None),
        ("high", Some(Priority::High)),
        ("normal2", Some(Priority::Normal)),
    ] {
        let mut s = spec(&format!("echo {name} >> '{}'", order.display()));
        s.priority = p;
        ids.push(f.client.submit(&s).await.unwrap().id);
    }
    std::fs::write(&go, "").unwrap();
    for id in &ids {
        assert_eq!(
            wait_done(&f.client, id, 30).await.state,
            JobState::Succeeded
        );
    }
    assert_eq!(
        std::fs::read_to_string(&order).unwrap(),
        "high\nnormal1\nnormal2\nlow\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wide_job_is_not_starved_by_smaller_lower_priority_jobs() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("h", 4, bash()), ("small", 1, bash())],
        "",
    )
    .await;
    // Fill h; its slots free up one at a time.
    let mut fill = Vec::new();
    for i in 1..=4 {
        let mut s = spec(&format!("sleep {}", i as f64 * 0.5));
        s.requires = vec!["h".into()];
        fill.push(f.client.submit(&s).await.unwrap().id);
    }
    for id in &fill {
        wait_running(&f.client, id).await;
    }
    // A wide job that only fits h, then a stream of small low-priority jobs.
    let mut wide = spec("true");
    wide.cpus = Some(4);
    wide.priority = Some(Priority::High);
    let wide = f.client.submit(&wide).await.unwrap().id;
    let mut small = Vec::new();
    for _ in 0..8 {
        let mut s = spec("sleep 0.3");
        s.priority = Some(Priority::Low);
        small.push(f.client.submit(&s).await.unwrap().id);
    }
    let wide = wait_done(&f.client, &wide, 30).await;
    assert_eq!(wide.state, JobState::Succeeded);
    assert_eq!(wide.host.as_deref(), Some("h"));
    let wide_start = wide.started_at.unwrap();
    let mut before_on_small = 0;
    for id in &small {
        let j = wait_done(&f.client, id, 30).await;
        assert_eq!(j.state, JobState::Succeeded);
        let started = j.started_at.unwrap();
        match j.host.as_deref() {
            // h's freed slots were kept for the wide job...
            Some("h") => assert!(started >= wide_start, "{j:?} jumped ahead of {wide:?}"),
            // ...while the host it can't use kept working.
            _ if started < wide_start => before_on_small += 1,
            _ => {}
        }
    }
    assert!(before_on_small > 0, "small jobs waited needlessly");
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_on_path_become_tags() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("lbfaketool");
    std::fs::write(&tool, "#!/bin/sh\necho fake tool ran\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    // "withtool" has the tool on its job PATH; "dead" never answers a probe.
    let with_tool = format!("PATH={}:$PATH bash -s", bin.display());
    let f = start(
        dir,
        &[("withtool", 1, with_tool), ("plain", 1, bash())],
        "tools = ['lbfaketool', 'lbmissingtool']\n[[host]]\nname = 'dead'\nshell = 'exit 1'\n",
    )
    .await;
    let hs = f.client.hosts().await.unwrap();
    let get = |n: &str| hs.iter().find(|h| h.name == n).unwrap();
    assert_eq!(get("withtool").tools, ["lbfaketool"]);
    assert!(get("withtool").tags.contains(&"lbfaketool".to_string()));
    assert!(get("plain").tools.is_empty());
    assert!(!get("plain").tags.contains(&"lbfaketool".to_string()));

    // The job runs where the tool is, and finds it on its PATH.
    let mut s = spec("lbfaketool");
    s.requires = vec!["lbfaketool".into()];
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 20).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.host.as_deref(), Some("withtool"));
    assert_eq!(log(&f.client, &j.id).await, "fake tool ran\n");

    let no_host = |e: ClientError| matches!(e, ClientError::Api { ref code, .. } if code == "no_eligible_host");
    // A tool no probed host has: no eligible host.
    let mut s = spec("true");
    s.requires = vec!["lbmissingtool".into(), "withtool".into()];
    assert!(no_host(f.client.submit(&s).await.unwrap_err()));
    // A host not probed yet might have it, so the job waits for it...
    s.requires = vec!["lbmissingtool".into(), "dead".into()];
    let queued = f.client.submit(&s).await.unwrap();
    assert_eq!(queued.state, JobState::Queued);
    f.client.cancel(&queued.id).await.unwrap();
    // ...but not for a tag that isn't a tool the probe looks for.
    s.requires = vec!["nope-not-a-tag".into(), "dead".into()];
    assert!(no_host(f.client.submit(&s).await.unwrap_err()));
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread")]
async fn state_dir_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let state = d.join("state");
    // State left by an older version, created with a loose umask.
    std::fs::create_dir_all(state.join("logs")).unwrap();
    std::fs::write(state.join("jobs.json"), "[]").unwrap();
    std::fs::write(state.join("jobs.json.tmp"), "[]").unwrap();
    std::fs::write(state.join("logs/old.log"), "out").unwrap();
    for (p, m) in [
        (state.clone(), 0o755),
        (state.join("logs"), 0o775),
        (state.join("jobs.json"), 0o664),
        (state.join("jobs.json.tmp"), 0o644),
        (state.join("logs/old.log"), 0o644),
    ] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
    }
    assert_eq!(loadbearer::daemon::exposed_state_paths(&state).len(), 5);

    let toml = format!(
        "listen = \"127.0.0.1:0\"\nprobe_interval_secs = 1\nstate_dir = \"{}\"\n[[host]]\nname = \"h\"\nslots = 1\nshell = 'bash -s'\nbase_dir = \"{}\"\nrespect_external_load = false\n",
        state.display(),
        d.join("h").display()
    );
    let cfg = Config::parse(&toml).unwrap();
    let (addr, daemon) = loadbearer::server::start(cfg).await.unwrap();
    for (p, m) in [
        (state.clone(), 0o700),
        (state.join("logs"), 0o700),
        (state.join("mux"), 0o700),
        (state.join("jobs.json"), 0o600),
        (state.join("jobs.json.tmp"), 0o600),
        (state.join("logs/old.log"), 0o600),
    ] {
        assert_eq!(mode(&p), m, "{}", p.display());
    }

    let c = Client::new(&format!("http://{addr}"), None);
    wait_online(&c, 1).await;
    let id = c.submit(&spec("echo hi")).await.unwrap().id;
    assert_eq!(wait_done(&c, &id, 30).await.state, JobState::Succeeded);
    daemon.flush();
    assert_eq!(mode(&state.join("jobs.json")), 0o600);
    assert_eq!(mode(&state.join(format!("logs/{id}.log"))), 0o600);
    assert!(
        loadbearer::daemon::exposed_state_paths(&state).is_empty(),
        "{:?}",
        loadbearer::daemon::exposed_state_paths(&state)
    );
}

const SECRET: &str = "s3cr3t-Value-42";
/// Shell source that tests $TOKEN against SECRET without spelling it out.
const TOKEN_IS_SECRET: &str = r#"test "$TOKEN" = 's3cr3t-''Value-42'"#;

/// Every file under `dir` (recursively) that contains `needle`.
fn files_containing(dir: &Path, needle: &str) -> Vec<String> {
    let mut hits = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return hits;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            hits.extend(files_containing(&p, needle));
        } else if std::fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(needle)) {
            hits.push(p.display().to_string());
        }
    }
    hits
}

fn lb_cli(url: &str, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lb"))
        .arg("--url")
        .arg(url)
        .args(args)
        .env("LB_CONFIG", "/nonexistent/lb-config.toml")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_reach_the_job_and_nothing_else() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 2, bash())], "").await;
    let state = f._dir.path().join("state");
    let mut s = spec(&format!("{TOKEN_IS_SECRET} && echo match $PLAIN"));
    s.env.insert("PLAIN".into(), "plain".into());
    s.secrets.0.insert("TOKEN".into(), SECRET.into());

    let submitted = f.client.submit(&s).await.unwrap();
    let id = submitted.id.clone();
    let mut answers = vec![serde_json::to_string(&submitted).unwrap()];
    let done = wait_done(&f.client, &id, 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(log(&f.client, &id).await, "match plain\n");
    assert_eq!(done.spec.secrets.0["TOKEN"], "***");
    answers.push(serde_json::to_string(&done).unwrap());
    answers.push(serde_json::to_string(&f.client.job(&id).await.unwrap()).unwrap());
    answers.push(serde_json::to_string(&f.client.jobs().await.unwrap()).unwrap());
    let w = f
        .client
        .watch(
            vec![loadbearer::api::WatchItem {
                id: id.clone(),
                offset: 0,
            }],
            0,
        )
        .await
        .unwrap();
    answers.push(serde_json::to_string(&w).unwrap());
    for a in &answers {
        assert!(!a.contains(SECRET), "API answer leaks the secret: {a}");
        assert!(a.contains("TOKEN"), "{a}");
    }

    // The CLI: a secret from the caller's environment, and every view of it.
    let url = f.client.base().to_string();
    let (code, out) = lb_cli(
        &url,
        &[
            "run",
            "--secret",
            "TOKEN",
            "--",
            &format!("{TOKEN_IS_SECRET} && echo cli-match"),
        ],
        &[("TOKEN", SECRET)],
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("cli-match"), "{out}");
    let mut outputs = vec![out];
    for args in [
        vec!["status"],
        vec!["--json", "status"],
        vec!["status", &id],
        vec!["--json", "status", &id],
    ] {
        let (code, out) = lb_cli(&url, &args, &[]);
        assert_eq!(code, 0, "{args:?}: {out}");
        outputs.push(out);
    }
    assert!(outputs[3].contains("secrets: TOKEN=***"), "{}", outputs[3]);
    for o in &outputs {
        assert!(!o.contains(SECRET), "CLI output leaks the secret: {o}");
    }

    // On disk: history.jsonl (once the persister has run) and everything else.
    let t = Instant::now();
    while !std::fs::read_to_string(state.join("history.jsonl")).is_ok_and(|j| j.contains(&id)) {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "history.jsonl never written"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        files_containing(&state, SECRET).is_empty(),
        "{:?}",
        files_containing(&state, SECRET)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_jobs_with_secrets_fail_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let job = |id: &str, secrets: serde_json::Value| {
        serde_json::json!({
            "id": id, "spec": {"command": "echo ran", "secrets": secrets},
            "state": "queued", "host": null, "attempts": 0, "exit_code": null,
            "error": null, "submitted_at": 1, "started_at": null, "finished_at": null
        })
    };
    let jobs = serde_json::json!([
        job("withsecret", serde_json::json!({"TOKEN": "***"})),
        job("plain", serde_json::json!({})),
    ]);
    std::fs::write(state.join("jobs.json"), jobs.to_string()).unwrap();
    let f = start(dir, &[("h", 1, bash())], "").await;

    let j = f.client.job("withsecret").await.unwrap();
    assert_eq!(j.state, JobState::Error, "{j:?}");
    assert_eq!(j.error_kind.as_deref(), Some("secrets_lost"));
    // It says why: this daemon runs outside systemd.
    let why = j.error.unwrap();
    assert!(why.contains("doesn't run under systemd"), "{why}");
    assert!(why.ends_with("submit it again"), "{why}");
    let j = wait_done(&f.client, "plain", 30).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    // /health (and so `lb doctor`) says so too, as a choice, not a fault.
    let h = f.client.health().await.unwrap();
    assert_eq!(h["secret_store"], "none", "{h}");
    assert!(
        h["secret_store_detail"]
            .as_str()
            .unwrap()
            .contains("lost when the daemon restarts"),
        "{h}"
    );
}

/// A daemon whose store is new (systemd kept none: the unit was stopped,
/// not restarted) fails queued `--secret` jobs and says so.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_new_secret_store_says_the_last_daemon_was_stopped() {
    use loadbearer::secretstore::SecretStore;
    let store = match SecretStore::memfd() {
        Ok(s) => s,
        // WSL1 has no memfd (nor systemd): nothing to test there.
        Err(e) if e.raw_os_error() == Some(38) => return,
        Err(e) => panic!("{e}"),
    };
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let jobs = serde_json::json!([{
        "id": "withsecret", "spec": {"command": "echo ran", "secrets": {"TOKEN": "***"}},
        "state": "queued", "host": null, "attempts": 0, "exit_code": null,
        "error": null, "submitted_at": 1, "started_at": null, "finished_at": null
    }]);
    std::fs::write(state.join("jobs.json"), jobs.to_string()).unwrap();
    let toml = config(dir.path(), &[("h", 1, bash())], "");
    let (addr, _d) = loadbearer::server::start_with(Config::parse(&toml).unwrap(), Ok(store))
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let j = c.job("withsecret").await.unwrap();
    assert_eq!(j.error_kind.as_deref(), Some("secrets_lost"), "{j:?}");
    let why = j.error.unwrap();
    assert!(why.contains("systemctl --user stop"), "{why}");
    assert_eq!(c.health().await.unwrap()["secret_store"], "systemd");
}

fn pgrep(pattern: &str) -> bool {
    let ps = std::process::Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .unwrap();
    !ps.stdout.is_empty()
}

/// The jobs saved in jobs.json, then the finished ones in history.jsonl.
fn saved_jobs(dir: &Path) -> Vec<Job> {
    let mut jobs: Vec<Job> =
        serde_json::from_slice(&std::fs::read(dir.join("state/jobs.json")).unwrap()).unwrap();
    let history = std::fs::read_to_string(dir.join("state/history.jsonl")).unwrap_or_default();
    jobs.extend(
        history
            .lines()
            .map(|l| serde_json::from_str::<Job>(l).unwrap()),
    );
    jobs
}

#[tokio::test(flavor = "multi_thread")]
async fn running_jobs_are_picked_up_after_a_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("h", 2, bash())], "");
    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 1).await;
    // Both jobs wait for `go`, which appears only once the next daemon runs.
    let go = dir.path().join("go");
    let tag = format!("sleep 0.{}", std::process::id());
    let wait_go = format!("while [ ! -e '{}' ]; do {tag}; done", go.display());
    // Lines like the worker's markers in its output are output, on both
    // sides of the restart: they neither end the part counted as the
    // command's output nor the job.
    let mut s = spec(&format!(
        "printf 'first\\n\\036LB-RAN\\n'; {wait_go}; printf 'second\\n\\036LB-EXIT 0\\n'; echo kept > res.txt; exit 3"
    ));
    // No retries: running it again would end it as an error.
    s.retries = Some(0);
    s.out = vec!["res.txt".into()];
    let id = c1.submit(&s).await.unwrap().id;
    let mut s = spec(&format!("{wait_go}; echo \"token has ${{#TOKEN}} chars\""));
    s.secrets.0.insert("TOKEN".into(), "abcdef".into());
    let secret_id = c1.submit(&s).await.unwrap().id;
    let t = Instant::now();
    while !log(&c1, &id).await.contains("first") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_running(&c1, &secret_id).await;

    // The next daemon will listen here. A client follows the job there
    // through the restart, starting while nothing listens.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let c2 = Client::new(&format!("http://127.0.0.1:{port}"), None);
    let follow_id = id.clone();
    let follower = tokio::spawn(async move { c2.wait(&follow_id).await });

    // A clean stop (SIGTERM) leaves the jobs running and saves where their
    // output got to.
    let t = Instant::now();
    first.shutdown(Duration::from_secs(15)).await;
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "the stop took {:?}",
        t.elapsed()
    );
    // The job is between two sleeps now and then (slow forks on WSL1).
    let t = Instant::now();
    while !pgrep(&tag) {
        assert!(t.elapsed() < Duration::from_secs(3), "the job was stopped");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let saved = saved_jobs(dir.path());
    assert_eq!(saved.len(), 2);
    for j in &saved {
        assert_eq!(j.state, JobState::Running, "{saved:?}");
        assert_eq!(j.attempts, 1);
    }
    let attempts: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("state/attempts.json")).unwrap())
            .unwrap();
    assert_eq!(
        attempts[&id]["offset"],
        "first\n\x1eLB-RAN\n".len(),
        "{attempts}"
    );

    let toml = toml.replace("127.0.0.1:0", &format!("127.0.0.1:{port}"));
    let (_, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://127.0.0.1:{port}"), None);
    let t = Instant::now();
    while !log(&c, &id).await.contains("picking the job up there") {
        assert!(t.elapsed() < Duration::from_secs(15), "never picked up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    std::fs::write(&go, "").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(40), follower)
        .await
        .expect("the follower never finished")
        .unwrap()
        .expect("the follower gave up");
    // The same attempt ran to its end: no retry used, its exit code and
    // `--out` files came back.
    assert_eq!(done.state, JobState::Failed, "{done:?}");
    assert_eq!(done.exit_code, Some(3));
    assert_eq!(done.attempts, 1);
    assert!(done.out_bytes.is_some(), "{done:?}");
    let text = log(&c, &id).await;
    assert!(text.starts_with("first\n\x1eLB-RAN\n"), "{text}");
    assert_eq!(text.matches("first").count(), 1, "{text}");
    assert!(text.contains("second\n\x1eLB-EXIT 0\n"), "{text}");
    assert!(text.contains("the job keeps running on h"), "{text}");
    assert!(
        text.contains("the daemon restarted during attempt 1 on h; picking the job up there"),
        "{text}"
    );
    assert!(text.contains("second\n"), "{text}");
    // The job with a secret didn't need it again.
    let done = wait_done(&c, &secret_id, 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.attempts, 1);
    assert!(log(&c, &secret_id).await.contains("token has 6 chars"));
    // Nothing is left on the host once the daemon is done with the jobs.
    let t = Instant::now();
    while std::fs::read_dir(dir.path().join("h/run")).unwrap().count() > 0 {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "left behind: {:?}",
            std::fs::read_dir(dir.path().join("h/run"))
                .unwrap()
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn output_printed_between_daemons_keeps_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("h", 1, bash())], "max_log_mb = 1");
    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 1).await;
    // About 2.7 MB once `go` appears, while no daemon follows the job.
    let go = dir.path().join("go");
    let mut s = spec(&format!(
        "echo first; while [ ! -e '{}' ]; do sleep 0.05; done; seq 1 400000; echo the-end; exit 4",
        go.display()
    ));
    s.retries = Some(0);
    let id = c1.submit(&s).await.unwrap().id;
    let t = Instant::now();
    while !log(&c1, &id).await.contains("first") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.shutdown(Duration::from_secs(15)).await;
    std::fs::write(&go, "").unwrap();
    let rc = dir.path().join(format!("h/run/{id}.rc"));
    let t = Instant::now();
    while !rc.exists() {
        assert!(t.elapsed() < Duration::from_secs(30), "the job never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let done = wait_done(&c, &id, 60).await;
    assert_eq!(done.exit_code, Some(4), "{done:?}");
    assert_eq!(done.attempts, 1);
    let mut text = Vec::new();
    loop {
        let chunk = c
            .log_wait(&id, text.len() as u64, 10_000, None)
            .await
            .unwrap();
        text.extend_from_slice(&chunk.data);
        if chunk.done {
            break;
        }
    }
    let text = String::from_utf8(text).unwrap();
    // The host kept the parts (of 256 KiB) that hold the last 3/4 MB or
    // more; the log says exactly how much came before them.
    let all = "first\n".to_string()
        + &(1..=400000).map(|i| format!("{i}\n")).collect::<String>()
        + "the-end\n";
    let part = 256 * 1024;
    let kept_from = (all.len() - 1) / part * part - 3 * part;
    let note = format!(
        "[lb] … {} bytes of output dropped here: while no daemon followed the job, h kept only its newest 1 MB …\n",
        kept_from - "first\n".len()
    );
    let (before, after) = text
        .split_once(&note)
        .unwrap_or_else(|| panic!("{}", &text[..text.len().min(2000)]));
    assert!(before.starts_with("first\n"), "{before}");
    assert!(
        after.starts_with(&all[kept_from..kept_from + 4096]),
        "{}",
        &after[..200]
    );
    // The daemon's own cap still applies: the log ends with the job's end.
    assert!(
        text.contains("output is cut here"),
        "{}",
        &text[text.len() - 300..]
    );
    assert!(
        text.ends_with("\n399999\n400000\nthe-end\n"),
        "{}",
        &text[text.len() - 300..]
    );
    assert!(text.len() <= (1 << 20) + 4096, "{} bytes", text.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_stop_stops_running_jobs_and_queues_them_again() {
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("h", 2, bash())], "");
    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 1).await;
    // Both jobs wait for `go`, which appears only once the next daemon runs.
    let go = dir.path().join("go");
    let tag = format!("sleep 0.{}1", std::process::id());
    let wait_go = format!("while [ ! -e '{}' ]; do {tag}; done", go.display());
    let mut s = spec(&format!("echo run; {wait_go}; echo done"));
    // No retries: the stop must not use one.
    s.retries = Some(0);
    let id = c1.submit(&s).await.unwrap().id;
    let mut s = spec(&format!("{wait_go}; echo \"token has ${{#TOKEN}} chars\""));
    s.secrets.0.insert("TOKEN".into(), "abcdef".into());
    let secret_id = c1.submit(&s).await.unwrap().id;
    let t = Instant::now();
    while !log(&c1, &id).await.contains("run") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_running(&c1, &secret_id).await;

    first
        .shutdown_as(loadbearer::daemon::Shutdown::Stop, Duration::from_secs(15))
        .await;
    // Nothing of either job is left running.
    let t = Instant::now();
    while pgrep(&tag) {
        assert!(t.elapsed() < Duration::from_secs(5), "the jobs still run");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let saved = saved_jobs(dir.path());
    let j = saved.iter().find(|j| j.id == id).unwrap();
    assert_eq!(j.state, JobState::Queued, "{j:?}");
    assert_eq!(j.attempts, 0, "{j:?}");
    // Its --secret value doesn't outlive a stop.
    let j = saved.iter().find(|j| j.id == secret_id).unwrap();
    assert_eq!(j.state, JobState::Error, "{j:?}");
    assert_eq!(j.error_kind.as_deref(), Some("secrets_lost"), "{j:?}");
    let attempts = std::fs::read_to_string(dir.path().join("state/attempts.json")).unwrap();
    assert_eq!(attempts.trim(), "{}", "{attempts}");

    // The next daemon runs it again from the start, as a first attempt.
    std::fs::write(&go, "").unwrap();
    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let done = wait_done(&c, &id, 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.attempts, 1, "{done:?}");
    let text = log(&c, &id).await;
    assert!(text.contains("stopping the job on h"), "{text}");
    assert!(text.contains("lb-cancel signalled on h"), "{text}");
    assert!(text.contains("queued again"), "{text}");
    assert_eq!(text.matches("done\n").count(), 1, "{text}");
    assert!(!text.contains("picking the job up"), "{text}");
}

/// A daemon killed with SIGKILL saves nothing on its way out: the next one
/// still picks the job's output up exactly where the log ends.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_daemon_leaves_no_repeated_or_missing_output() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let toml = config(dir.path(), &[("h", 2, bash())], "")
        .replace("127.0.0.1:0", &format!("127.0.0.1:{port}"));
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &toml).unwrap();
    // A daemon of its own, so it can die the hard way.
    let mut first = std::process::Command::new(env!("CARGO_BIN_EXE_lb"))
        .arg("serve")
        .arg("--config")
        .arg(&cfg_path)
        .env("LB_CONFIG", &cfg_path)
        .env_remove("NOTIFY_SOCKET")
        .env_remove("LISTEN_FDS")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let c = Client::new(&format!("http://127.0.0.1:{port}"), None);
    let t = Instant::now();
    while c.hosts().await.map_or(true, |hs| {
        !hs.iter().any(|h| h.status == HostStatus::Online)
    }) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the daemon never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A line every 10 ms: the offset saved every 2 s is always behind.
    let lines = 500;
    let mut s = spec(&format!(
        "for i in $(seq 1 {lines}); do echo \"line $i\"; sleep 0.01; done"
    ));
    s.retries = Some(0);
    let id = c.submit(&s).await.unwrap().id;
    let t = Instant::now();
    // Killed before it saved the job, the daemon would leave nothing to
    // pick up: wait for jobs.json (saved every 2 s) to have it running.
    let saved_running = || {
        std::fs::read(dir.path().join("state/jobs.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<Job>>(&b).ok())
            .is_some_and(|js| {
                js.iter()
                    .any(|j| j.id == id && j.state == JobState::Running)
            })
    };
    while !saved_running() || !log(&c, &id).await.contains("line 100\n") {
        assert!(t.elapsed() < Duration::from_secs(20), "never got going");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    first.kill().unwrap(); // SIGKILL
    first.wait().unwrap();
    assert!(
        std::fs::metadata(dir.path().join("state/attempts.json")).is_ok(),
        "nothing saved"
    );

    let (_, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let done = wait_done(&c, &id, 60).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.attempts, 1);
    let text = log(&c, &id).await;
    assert!(
        text.contains("the daemon restarted during attempt 1 on h"),
        "{text}"
    );
    let got: Vec<&str> = text.lines().filter(|l| !l.starts_with("[lb]")).collect();
    let want: Vec<String> = (1..=lines).map(|i| format!("line {i}")).collect();
    assert_eq!(got, want, "{text}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn secrets_outlive_a_restart_in_the_secret_store() {
    use loadbearer::secretstore::SecretStore;
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("h", 2, bash())], "");
    // What systemd would keep in the unit's fd store between the daemons.
    let store = match SecretStore::memfd() {
        Ok(s) => s,
        // WSL1 has no memfd (nor systemd): nothing to test there.
        Err(e) if e.raw_os_error() == Some(38) => return,
        Err(e) => panic!("{e}"),
    };
    let kept = store.try_clone().unwrap();
    let (addr, first) = loadbearer::server::start_with(Config::parse(&toml).unwrap(), Ok(store))
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 1).await;
    let go = dir.path().join("go");
    let tag = format!("sleep 0.{}1", std::process::id());
    let wait_go = format!("while [ ! -e '{}' ]; do {tag}; done", go.display());
    let with_token = |cmd: String, token: &str| {
        let mut s = spec(&cmd);
        s.secrets.0.insert("TOKEN".into(), token.into());
        s
    };
    // Running, with a secret: it dies while no daemon watches, so it must
    // run again, with its secret.
    // Prints the value's tail only, so the full value shows up nowhere.
    let check = "echo \"token-${TOKEN#secret-}\"";
    let rerun = c1
        .submit(&with_token(format!("{check}; {wait_go}"), "secret-ab1"))
        .await
        .unwrap()
        .id;
    // Running, without one: keeps the second slot.
    let plain = c1.submit(&spec(&wait_go)).await.unwrap().id;
    // Queued, with a secret.
    let queued = c1
        .submit(&with_token(check.to_string(), "secret-xy2"))
        .await
        .unwrap()
        .id;
    wait_running(&c1, &rerun).await;
    wait_running(&c1, &plain).await;
    let t = Instant::now();
    while !log(&c1, &rerun).await.contains("token-ab1") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.shutdown(Duration::from_secs(15)).await;
    drop(first);

    // Kill the first job and drop its files on the host, so nothing of it
    // is left to pick up (as after a reboot).
    let run = dir.path().join("h/run");
    let pid = std::fs::read_to_string(run.join(format!("{rerun}.pid"))).unwrap();
    let pid = pid.lines().next().unwrap().to_string();
    let st = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .status()
        .unwrap();
    assert!(st.success());
    // Its worker outlives the daemon and notes the exit code; wait for that.
    let t = Instant::now();
    while !run.join(format!("{rerun}.rc")).exists() {
        assert!(t.elapsed() < Duration::from_secs(10), "no exit code");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for ext in ["pid", "out", "out.pid", "rc"] {
        let _ = std::fs::remove_file(run.join(format!("{rerun}.{ext}")));
    }
    // The values are in memory only, never in the state dir.
    for v in ["secret-ab1", "secret-xy2"] {
        let found = files_containing(&dir.path().join("state"), v);
        assert!(found.is_empty(), "{found:?}");
    }

    let (addr, _second) = loadbearer::server::start_with(Config::parse(&toml).unwrap(), Ok(kept))
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    std::fs::write(&go, "").unwrap();
    let done = wait_done(&c, &rerun, 40).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.attempts, 2);
    let text = log(&c, &rerun).await;
    assert!(text.contains("nothing of attempt 1 is left on h"), "{text}");
    assert_eq!(text.matches("token-ab1\n").count(), 2, "{text}");
    let done = wait_done(&c, &queued, 40).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert!(log(&c, &queued).await.contains("token-xy2\n"));
    let done = wait_done(&c, &plain, 40).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_ends_while_the_daemon_is_down_keeps_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let toml = config(dir.path(), &[("h", 1, bash())], "");
    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c1 = Client::new(&format!("http://{addr}"), None);
    wait_online(&c1, 1).await;
    let end = dir.path().join("end");
    let mut s = spec(&format!(
        "echo job-began; while [ ! -e '{}' ]; do sleep 0.1; done; exit 4",
        end.display()
    ));
    s.retries = Some(0);
    let id = c1.submit(&s).await.unwrap().id;
    let t = Instant::now();
    while !log(&c1, &id).await.contains("job-began") {
        assert!(t.elapsed() < Duration::from_secs(15), "never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.shutdown(Duration::from_secs(15)).await;
    drop(first);
    // It fails while no daemon watches: its exit code waits on the host.
    std::fs::write(&end, "").unwrap();
    let rc = dir.path().join(format!("h/run/{id}.rc"));
    let t = Instant::now();
    while !rc.exists() {
        assert!(t.elapsed() < Duration::from_secs(10), "no exit code");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    // That is its own result: not run again, not a restart rerun.
    let done = wait_done(&c, &id, 30).await;
    assert_eq!(done.state, JobState::Failed, "{done:?}");
    assert_eq!(done.exit_code, Some(4));
    assert_eq!((done.attempts, done.restart_reruns), (1, 0));
    assert_eq!(log(&c, &id).await.matches("job-began").count(), 1);
}

/// Start a process in its own group that outlives its parent, as a job does
/// when the daemon dies under it, and record it in the job's pidfile.
fn orphan(base: &Path, id: &str, sleep: &str) -> u32 {
    let run = base.join("run");
    std::fs::create_dir_all(&run).unwrap();
    let pidfile = run.join(format!("{id}.pid"));
    let st = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "set -m; {sleep} </dev/null >/dev/null 2>&1 & echo $! > '{}'",
            pidfile.display()
        ))
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn alive(pid: u32) -> bool {
    // A killed process may stay a zombie for a moment: only count live ones.
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_left_running_by_a_crash_are_stopped_then_rerun() {
    let dir = tempfile::tempdir().unwrap();
    // `broken` answers probes but no other script, like a host that can't
    // be reached for the cleanup.
    let broken = broken_shell(dir.path());
    let toml = config(dir.path(), &[("h", 2, bash()), ("broken", 1, broken)], "");
    let base = dir.path().join("h");
    let tag = std::process::id();
    // What a daemon that died without a clean stop leaves: jobs still
    // `running` in jobs.json and their attempts still running on the host.
    let rerun = orphan(&base, "deadbeef", &format!("sleep 42.{tag}"));
    let spent = orphan(&base, "feedf00d", &format!("sleep 43.{tag}"));
    let secret = orphan(&base, "5ec4e700", &format!("sleep 45.{tag}"));
    let job = |id: &str, host: &str, attempts: u32, cmd: &str| {
        serde_json::json!({
            "id": id, "spec": {"command": cmd, "requires": ["h"], "env": {"ORPHAN": rerun.to_string()}},
            "state": "running", "host": host, "attempts": attempts, "hosts_tried": [host],
            "exit_code": null, "error": null, "submitted_at": 1, "started_at": 2, "finished_at": null
        })
    };
    let jobs = serde_json::json!([
        job(
            "deadbeef",
            "h",
            1,
            "kill -0 $ORPHAN 2>/dev/null && echo orphan-alive; echo rerun"
        ),
        job("feedf00d", "h", 3, "echo should-not-run"),
        job("cafef00d", "gone", 1, "echo moved"),
        job("0ff11e00", "broken", 1, "echo should-not-run"),
    ]);
    let mut jobs = jobs;
    // No retries: its rerun after the restart doesn't need one.
    jobs[0]["spec"]["retries"] = 0.into();
    // Has already run again after 3 restarts: this rerun would need a
    // retry, and its 3 are used.
    jobs[1]["attempts"] = 6.into();
    jobs[1]["restart_reruns"] = 3.into();
    let mut with_secret = job("5ec4e700", "h", 1, "echo should-not-run");
    with_secret["spec"]["secrets"] = serde_json::json!({"TOKEN": "***"});
    jobs.as_array_mut().unwrap().push(with_secret);
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    std::fs::write(dir.path().join("state/jobs.json"), jobs.to_string()).unwrap();

    let (addr, d) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);

    // Killed first, then run again: the new attempt never sees the old one.
    let done = wait_done(&c, "deadbeef", 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!((done.attempts, done.restart_reruns), (2, 1));
    let text = log(&c, "deadbeef").await;
    assert!(
        text.contains("this rerun doesn't use one of the job's retries (1 of 3)"),
        "{text}"
    );
    assert!(
        text.contains("the daemon restarted during attempt 1 on h"),
        "{text}"
    );
    assert!(text.contains("lb-cancel signalled on h"), "{text}");
    assert!(
        text.ends_with("rerun\n") && !text.contains("orphan-alive"),
        "{text}"
    );
    assert!(!alive(rerun));

    // Out of free reruns and of retries (the default is 2): the attempt is
    // killed, the job ends.
    let done = wait_done(&c, "feedf00d", 30).await;
    assert_eq!(done.state, JobState::Error, "{done:?}");
    assert_eq!(done.error_kind.as_deref(), Some("daemon_restart"));
    assert_eq!((done.attempts, done.restart_reruns), (6, 3));
    assert!(
        done.error
            .as_deref()
            .unwrap()
            .contains("already ran again 3 times"),
        "{done:?}"
    );
    let t = Instant::now();
    while alive(spent) {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "attempt never killed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!log(&c, "feedf00d").await.contains("should-not-run"));

    // Its --secret values were never saved: killed, and not run again.
    let done = wait_done(&c, "5ec4e700", 30).await;
    assert_eq!(done.state, JobState::Error, "{done:?}");
    assert_eq!(done.error_kind.as_deref(), Some("secrets_lost"));
    let t = Instant::now();
    while alive(secret) {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "attempt never killed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Its host left the config: nothing to kill, so it just runs again.
    let done = wait_done(&c, "cafef00d", 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.host.as_deref(), Some("h"));
    assert!(log(&c, "cafef00d").await.contains("no longer configured"));

    // Its old attempt can't be stopped: the job waits, and stays `running`
    // in jobs.json so a daemon that dies now still stops it first.
    let t = Instant::now();
    while !log(&c, "0ff11e00").await.contains("cannot reach broken") {
        assert!(t.elapsed() < Duration::from_secs(15), "never tried");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(c.job("0ff11e00").await.unwrap().state, JobState::Running);
    d.flush();
    let saved = saved_jobs(dir.path());
    let waiting = saved.iter().find(|j| j.id == "0ff11e00").unwrap();
    assert_eq!(waiting.state, JobState::Running);
    // `lb cancel` gives up on it.
    c.cancel("0ff11e00").await.unwrap();
    let done = wait_done(&c, "0ff11e00", 5).await;
    assert_eq!(done.state, JobState::Cancelled);
    assert!(!log(&c, "0ff11e00").await.contains("should-not-run"));
    // What is left there is stopped once `broken` can be reached again.
    let hs = c.hosts().await.unwrap();
    let b = hs.iter().find(|h| h.name == "broken").unwrap();
    assert_eq!(b.left_behind, ["0ff11e00"], "{b:?}");
}

/// A daemon with one host `h` and a `--here` job (no retries) that waits in
/// its setup: the host's snapshot lock is held, as by another job unpacking
/// a snapshot, until the test removes the returned lock dir.
async fn a_job_in_setup(
    dir: &Path,
    cmd: &str,
) -> (
    std::sync::Arc<loadbearer::daemon::Daemon>,
    Client,
    String,
    String,
    std::path::PathBuf,
) {
    let tree = dir.join("tree");
    work_tree(&tree);
    let toml = config(dir, &[("h", 2, bash())], "");
    let (addr, d) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    wait_online(&c, 1).await;
    let snap = loadbearer::snapshot::take(&tree).unwrap();
    c.put_snapshot(&snap.commit, snap.pack.clone())
        .await
        .unwrap();
    let lock = dir.join("h/cache/here/store.git.lock");
    std::fs::create_dir_all(&lock).unwrap();
    let mut s = spec(cmd);
    s.snapshot = Some(snap.commit);
    s.retries = Some(0);
    let id = c.submit(&s).await.unwrap().id;
    wait_running(&c, &id).await;
    // Give the worker time to reach the lock.
    tokio::time::sleep(Duration::from_millis(500)).await;
    (d, c, id, toml, lock)
}

fn saved_attempts(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(dir.join("state/attempts.json")).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_lets_a_job_finish_its_setup_and_picks_it_up() {
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let cmd = format!(
        "cat sub/tracked.txt; while [ ! -e '{}' ]; do sleep 0.1; done; echo after",
        go.display()
    );
    let (first, c1, id, toml, lock) = a_job_in_setup(dir.path(), &cmd).await;

    // The stop waits for the setup instead of cutting it off: the daemon
    // sends the snapshot once the lock is free, and leaves the job's
    // command running.
    let t = Instant::now();
    let stopping = tokio::spawn(async move { first.shutdown(Duration::from_secs(15)).await });
    while !log(&c1, &id)
        .await
        .contains("letting the job's setup finish first (up to 10s)")
    {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "{}",
            log(&c1, &id).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!stopping.is_finished());
    std::fs::remove_dir(&lock).unwrap();
    stopping.await.unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(9),
        "the stop took {:?}",
        t.elapsed()
    );
    let saved = saved_jobs(dir.path());
    assert_eq!(saved[0].state, JobState::Running, "{saved:?}");
    assert_eq!(saved[0].attempts, 1);
    let attempts = saved_attempts(dir.path());
    assert!(attempts[&id].get("in_setup").is_none(), "{attempts}");

    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let t = Instant::now();
    while !log(&c, &id).await.contains("picking the job up there") {
        assert!(t.elapsed() < Duration::from_secs(15), "never picked up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    std::fs::write(&go, "").unwrap();
    let done = wait_done(&c, &id, 30).await;
    let text = log(&c, &id).await;
    assert_eq!(done.state, JobState::Succeeded, "{text}");
    assert_eq!(done.attempts, 1);
    assert_eq!(text.matches("changed").count(), 1, "{text}");
    assert!(text.contains("the job keeps running on h"), "{text}");
    assert!(text.contains("after\n"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_whose_setup_outlasts_the_stop_runs_again_without_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let cmd = format!("cat sub/tracked.txt; echo run >> '{}'", runs.display());
    let (first, _c1, id, toml, lock) = a_job_in_setup(dir.path(), &cmd).await;

    // 7 s of grace leaves 2 s for setups: this one is left behind.
    let t = Instant::now();
    first.shutdown(Duration::from_secs(7)).await;
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_secs(6),
        "the stop took {took:?}"
    );
    let saved = saved_jobs(dir.path());
    assert_eq!(saved[0].state, JobState::Running, "{saved:?}");
    let attempts = saved_attempts(dir.path());
    assert_eq!(attempts[&id]["in_setup"], true, "{attempts}");

    // The worker it left still waits for the lock. Once it gets it, it
    // finds the daemon gone, frees the lock and stops; the job runs once,
    // under the next daemon, without using its retry.
    std::fs::remove_dir(&lock).unwrap();
    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let done = wait_done(&c, &id, 30).await;
    let text = log(&c, &id).await;
    assert_eq!(done.state, JobState::Succeeded, "{text}");
    assert_eq!(done.attempts, 1);
    assert!(
        text.contains("runs again when the daemon is back"),
        "{text}"
    );
    assert!(text.contains("requeued after the daemon restart"), "{text}");
    assert!(text.contains("changed\n"), "{text}");
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
}

/// Like `broken_shell` until `back` exists, then a working shell: a host
/// that answers probes but can't run anything until it is back.
fn away_shell(dir: &Path, back: &Path) -> String {
    let p = dir.join("away-shell.sh");
    std::fs::write(
        &p,
        format!(
            "[ -e '{}' ] && exec bash -s\nIFS= read -r -t 0.3 -d '' script\ncase \"$script\" in\n  *lbprobe*) printf '%s\\n' \"$script\" | bash -s;;\n  *) echo 'Connection timed out' >&2; exit 255;;\nesac\n",
            back.display()
        ),
    )
    .unwrap();
    format!("bash {}", p.display())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_whose_host_stays_unreachable_after_a_restart_runs_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let back = dir.path().join("back");
    let away = away_shell(dir.path(), &back);
    let toml = config(
        dir.path(),
        &[("h", 1, bash()), ("away", 1, away)],
        "unreachable_grace_secs = 6",
    );
    // A daemon stopped while both jobs ran on `away`, which is now out of
    // reach. One attempt still runs there (as far as anyone can tell).
    let base = dir.path().join("away");
    let tag = std::process::id();
    let pid = orphan(&base, "a5a5a5a5", &format!("sleep 47.{tag}"));
    let work = base.join("work/w1.1");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        base.join("run/a5a5a5a5.pid"),
        format!("{pid}\n\n{0}\n{0}\n", work.display()),
    )
    .unwrap();
    std::fs::write(base.join("run/a5a5a5a5.out"), "old output\n").unwrap();
    let job = |id: &str, retries: u32| {
        serde_json::json!({
            "id": id, "spec": {"command": "echo moved to $LB_HOST", "retries": retries},
            "state": "running", "host": "away", "attempts": 1, "hosts_tried": ["away"],
            "exit_code": null, "error": null, "submitted_at": 1, "started_at": 2, "finished_at": null
        })
    };
    let jobs = serde_json::json!([job("a5a5a5a5", 2), job("b6b6b6b6", 0)]);
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    std::fs::write(dir.path().join("state/jobs.json"), jobs.to_string()).unwrap();

    let (addr, first) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let url = format!("http://{addr}");
    let c = Client::new(&url, None);

    // While it waits, `lb status` and `lb hosts` say for how long.
    let t = Instant::now();
    let until = loop {
        if let Some(u) = c.job("a5a5a5a5").await.unwrap().reconnecting_until {
            break u;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "never waited");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let now = loadbearer::api::now_ms();
    assert!(until > now && until <= now + 6000, "{until} vs {now}");
    let hs = c.hosts().await.unwrap();
    let a = hs.iter().find(|h| h.name == "away").unwrap();
    let ids: Vec<&str> = a.waiting_jobs.iter().map(|w| w.id.as_str()).collect();
    assert!(ids.contains(&"a5a5a5a5"), "{a:?}");
    let (code, text) = lb_cli(&url, &["status"], &[]);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("a5a5a5a5: away can't be reached; lb waits"),
        "{text}"
    );
    let (_, text) = lb_cli(&url, &["hosts"], &[]);
    assert!(text.contains("can't reach it"), "{text}");

    // Then it runs again elsewhere, using a retry.
    let done = wait_done(&c, "a5a5a5a5", 30).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.host.as_deref(), Some("h"));
    assert_eq!(done.attempts, 2);
    assert_eq!(done.reconnecting_until, None);
    let text = log(&c, "a5a5a5a5").await;
    assert!(
        text.contains("cannot reach away to pick the job up"),
        "{text}"
    );
    assert!(
        text.contains("away stayed unreachable for 6s after the daemon restarted; giving up on attempt 1 there"),
        "{text}"
    );
    assert!(
        text.contains("requeued, using a retry; what is left of attempt 1 on away is stopped once away is back"),
        "{text}"
    );
    // (The cleanup on `away` may add its own lines after the output.)
    assert!(text.contains("moved to h\n"), "{text}");
    // Without retries it ends instead.
    let done = wait_done(&c, "b6b6b6b6", 30).await;
    assert_eq!(done.state, JobState::Error, "{done:?}");
    assert_eq!(done.error_kind.as_deref(), Some("host_unreachable"));
    assert!(!log(&c, "b6b6b6b6").await.contains("moved to"));

    // What is left on `away` can't be stopped yet, and is remembered
    // across a restart.
    assert!(alive(pid));
    let hs = c.hosts().await.unwrap();
    let a = hs.iter().find(|h| h.name == "away").unwrap();
    assert!(a.waiting_jobs.is_empty(), "{a:?}");
    assert_eq!(a.left_behind, ["a5a5a5a5", "b6b6b6b6"]);
    first.shutdown(Duration::from_secs(15)).await;
    let (addr, _second) = loadbearer::server::start(Config::parse(&toml).unwrap())
        .await
        .unwrap();
    let c = Client::new(&format!("http://{addr}"), None);
    let hs = c.hosts().await.unwrap();
    let a = hs.iter().find(|h| h.name == "away").unwrap();
    assert_eq!(a.left_behind, ["a5a5a5a5", "b6b6b6b6"]);
    assert!(alive(pid));

    // Once `away` is back, the old attempt is stopped and its files go.
    std::fs::write(&back, "").unwrap();
    let t = Instant::now();
    loop {
        let hs = c.hosts().await.unwrap();
        if hs.iter().all(|h| h.left_behind.is_empty()) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "never cleaned up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!alive(pid));
    assert!(!work.exists());
    let left: Vec<_> = std::fs::read_dir(base.join("run"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let text = log(&c, "a5a5a5a5").await;
    assert!(
        text.contains("lb-cancel signalled on away; deleted the attempt's files there"),
        "{text}"
    );
    let saved: Vec<(String, String)> =
        serde_json::from_slice(&std::fs::read(dir.path().join("state/left_behind.json")).unwrap())
            .unwrap();
    assert!(saved.is_empty(), "{saved:?}");
}

/// A git repo with a commit, an uncommitted change, an untracked file and an
/// ignored one.
fn work_tree(dir: &Path) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    git(&["init", "-q"]);
    std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(dir.join("sub/tracked.txt"), "committed\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    std::fs::write(dir.join("sub/tracked.txt"), "changed\n").unwrap();
    std::fs::write(dir.join("untracked.txt"), "new\n").unwrap();
    std::fs::write(dir.join("ignored.txt"), "secret\n").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn here_jobs_run_in_a_snapshot_of_the_working_tree() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    work_tree(&tree);
    let base = dir.path().join("h");
    let f = start(dir, &[("h", 3, bash())], "").await;
    let snap = loadbearer::snapshot::take(&tree.join("sub")).unwrap();
    // Unknown snapshots are refused.
    let mut s = spec("true");
    s.snapshot = Some(snap.commit.clone());
    let err = f.client.submit(&s).await.unwrap_err();
    assert!(err.to_string().contains("upload it first"), "{err}");
    f.client
        .put_snapshot(&snap.commit, snap.pack.clone())
        .await
        .unwrap();
    // A second upload of the same snapshot is skipped.
    f.client
        .put_snapshot(&snap.commit, Vec::new())
        .await
        .unwrap();
    // Three at once on one host: one of them fetches it, all use it.
    let specs: Vec<JobSpec> = (0..3)
        .map(|_| {
            let mut s = spec("cat tracked.txt; ls ..; test ! -e ../ignored.txt");
            s.snapshot = Some(snap.commit.clone());
            s.cwd = Some("sub".into());
            s
        })
        .collect();
    let jobs = f.client.submit_many(&specs).await.unwrap();
    for j in &jobs {
        let done = wait_done(&f.client, &j.id, 30).await;
        let out = log(&f.client, &j.id).await;
        assert_eq!(done.state, JobState::Succeeded, "{out}");
        assert_eq!(out, "changed\nsub\nuntracked.txt\n");
    }
    let cached = std::fs::read_dir(base.join("cache/here")).unwrap().count();
    assert_eq!(cached, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn here_incremental_delta_works_for_cached_and_fresh_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    work_tree(&tree);
    // Add a larger untouched file so the delta pack is unmistakably smaller.
    std::fs::write(tree.join("big.bin"), vec![b'A'; 64 * 1024]).unwrap();
    let f = start(dir, &[("h1", 2, bash()), ("h2", 2, bash())], "").await;
    let scope = "here-test";

    let p1 = loadbearer::snapshot::prepare(&tree).unwrap();
    let full1 = loadbearer::snapshot::pack(&p1.top, &p1.commit, None).unwrap();
    f.client
        .upload_snapshot(&p1.commit, full1, None, Some(scope))
        .await
        .unwrap();
    // Run snapshot 1 only on h1 so h1 caches it and h2 stays cold.
    let mut s1 = spec("cat sub/tracked.txt; wc -c < big.bin");
    s1.snapshot = Some(p1.commit.clone());
    s1.cache_key = Some(scope.into());
    s1.requires = vec!["h1".into()];
    let j1 = f.client.submit(&s1).await.unwrap();
    assert_eq!(
        wait_done(&f.client, &j1.id, 30).await.state,
        JobState::Succeeded
    );
    assert!(log(&f.client, &j1.id).await.contains("changed\n"));

    // Edit one small file: daemon suggests p1 as base, client uploads a tiny delta.
    std::fs::write(tree.join("sub/tracked.txt"), "edited-v2\n").unwrap();
    let p2 = loadbearer::snapshot::prepare(&tree).unwrap();
    let check = f
        .client
        .check_snapshot(&p2.commit, Some(scope))
        .await
        .unwrap();
    let base = match check {
        loadbearer::client::SnapshotCheck::Missing { base } => base.expect("daemon remembers base"),
        loadbearer::client::SnapshotCheck::Exists => panic!("new edit must not exist yet"),
    };
    assert_eq!(base, p1.commit);
    let delta = loadbearer::snapshot::pack(&p2.top, &p2.commit, Some(&base)).unwrap();
    let full2 = loadbearer::snapshot::pack(&p2.top, &p2.commit, None).unwrap();
    assert!(
        delta.len() < full2.len(),
        "delta {} should be smaller than full {}",
        delta.len(),
        full2.len()
    );
    f.client
        .upload_snapshot(&p2.commit, delta, Some(&base), Some(scope))
        .await
        .unwrap();
    assert!(matches!(
        f.client
            .check_snapshot(&p2.commit, Some(scope))
            .await
            .unwrap(),
        loadbearer::client::SnapshotCheck::Exists
    ));

    // h1 fetches only the delta; h2 (which never saw p1) gets a full pack synthesized from store.git.
    for host in ["h1", "h2"] {
        let mut s2 = spec("cat sub/tracked.txt; wc -c < big.bin");
        s2.snapshot = Some(p2.commit.clone());
        s2.cache_key = Some(scope.into());
        s2.requires = vec![host.into()];
        let j2 = f.client.submit(&s2).await.unwrap();
        let done = wait_done(&f.client, &j2.id, 30).await;
        let out = log(&f.client, &j2.id).await;
        assert_eq!(done.state, JobState::Succeeded, "{host}: {out}");
        assert!(out.contains("edited-v2\n"), "{host}: {out}");
        assert!(out.contains("65536"), "{host}: {out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn here_works_on_a_shell_that_needs_eof() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    work_tree(&tree);
    let p = dir.path().join("eof-shell.sh");
    std::fs::write(
        &p,
        "script=$(timeout 1 cat)\nprintf '%s\\n' \"$script\" | bash -s\n",
    )
    .unwrap();
    let shell = format!("bash {}", p.display());
    let f = start(dir, &[("h", 1, shell)], "").await;
    let snap = loadbearer::snapshot::take(&tree).unwrap();
    f.client
        .put_snapshot(&snap.commit, snap.pack)
        .await
        .unwrap();
    for _ in 0..2 {
        let mut s = spec("cat untracked.txt sub/tracked.txt");
        s.snapshot = Some(snap.commit.clone());
        let j = f.client.submit(&s).await.unwrap();
        let done = wait_done(&f.client, &j.id, 30).await;
        let out = log(&f.client, &j.id).await;
        assert_eq!(done.state, JobState::Succeeded, "{out}");
        assert_eq!(out, "new\nchanged\n");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_is_reserved_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let shell = gpu_shell(dir.path());
    let f = start(dir, &[("box", 4, shell)], "").await;
    let host = || async {
        let hs = f.client.hosts().await.unwrap();
        hs.into_iter().find(|h| h.name == "box").unwrap()
    };
    let h = host().await;
    let total = h.mem_total_mb.expect("the probe reads MemTotal");
    assert!(h.mem_free_mb.unwrap() <= total, "{h:?}");
    assert_eq!(h.mem_reserved_mb, 0);

    // More RAM than the machine has, or a bigger GPU than it has: refused
    // at once with the reason, not queued forever.
    let mut s = spec("true");
    s.mem_mb = Some(total * 2);
    let err = f.client.submit(&s).await.unwrap_err();
    assert!(
        matches!(&err, ClientError::Api { code, msg, .. }
            if code == "no_eligible_host" && msg.contains("of RAM")),
        "{err}"
    );
    let mut s = spec("true");
    s.gpus = Some(1.0);
    s.gpu_mem_mb = Some(16 * 1024);
    let err = f.client.submit(&s).await.unwrap_err();
    assert!(
        matches!(&err, ClientError::Api { code, msg, .. }
            if code == "no_eligible_host" && msg.contains("the biggest GPU is 8G on box")),
        "{err}"
    );
    // Without --gpus it asks to share a GPU with 16G free: refused too.
    s.gpus = None;
    let err = f.client.submit(&s).await.unwrap_err();
    assert!(
        matches!(&err, ClientError::Api { code, msg, .. }
            if code == "no_eligible_host" && msg.contains("has a GPU with 16G")),
        "{err}"
    );
    s.gpus = Some(1.0);
    s.gpu_mem_mb = Some(8 * 1024);
    let j = f.client.submit(&s).await.unwrap();
    assert_eq!(
        wait_done(&f.client, &j.id, 30).await.state,
        JobState::Succeeded
    );

    // A running --mem job's memory stays promised: the probes in the next
    // few seconds may not show it yet.
    let mut s = spec("sleep 3");
    s.mem_mb = Some(64);
    let a = f.client.submit(&s).await.unwrap();
    let t = Instant::now();
    while f.client.job(&a.id).await.unwrap().state != JobState::Running {
        assert!(t.elapsed() < Duration::from_secs(10), "never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(host().await.mem_reserved_mb, 64);

    // Nearly all of the machine's RAM: it could fit one day, so it queues,
    // but there isn't that much free, so it never starts.
    let mut s = spec("true");
    s.mem_mb = Some(total * 99 / 100);
    s.queue_timeout_secs = Some(1);
    let b = f.client.submit(&s).await.unwrap();
    let b = wait_done(&f.client, &b.id, 30).await;
    assert_eq!(b.state, JobState::Error);
    assert_eq!(b.error_kind.as_deref(), Some("no_eligible_host"));

    assert_eq!(
        wait_done(&f.client, &a.id, 30).await.state,
        JobState::Succeeded
    );
    assert_eq!(host().await.mem_reserved_mb, 0, "given back when it ends");
}

#[tokio::test(flavor = "multi_thread")]
async fn out_files_come_back_through_the_daemon_once() {
    let f = start(tempfile::tempdir().unwrap(), &[("h", 2, bash())], "").await;
    let mut s = spec("mkdir -p r; echo one > r/a.txt; echo two > b.txt; exit 4");
    s.out = vec!["r".into(), "*.txt".into()];
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.exit_code, Some(4));
    let n = done.out_bytes.expect("out_bytes");
    assert!(
        log(&f.client, &j.id)
            .await
            .contains(&format!("[lb] --out: {n} bytes ready to fetch"))
    );
    let tar = f.client.out(&j.id).await.unwrap().expect("archive");
    assert_eq!(tar.len() as u64, n);
    let dst = tempfile::tempdir().unwrap();
    let x = loadbearer::outfiles::extract(&tar, dst.path()).unwrap();
    assert_eq!(x.files, ["r/a.txt", "b.txt"]);
    f.client.delete_out(&j.id).await.unwrap();
    assert!(f.client.out(&j.id).await.unwrap().is_none());
    // Bad globs are refused.
    for bad in ["../x", "/etc/*"] {
        let mut s = spec("true");
        s.out = vec![bad.into()];
        assert!(f.client.submit(&s).await.is_err(), "{bad}");
    }
    // Nothing matched: no archive, the log says so.
    let mut s = spec("true");
    s.out = vec!["nope*".into()];
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.out_bytes, None);
    assert!(
        log(&f.client, &j.id)
            .await
            .contains("--out nope* matched nothing")
    );
    // A cancelled job sends nothing back, and isn't held up trying.
    let mut s = spec("echo x > a.txt; sleep 30");
    s.out = vec!["*.txt".into()];
    let j = f.client.submit(&s).await.unwrap();
    while f.client.job(&j.id).await.unwrap().state != JobState::Running {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.client.cancel(&j.id).await.unwrap();
    let done = wait_done(&f.client, &j.id, 20).await;
    assert_eq!(done.state, JobState::Cancelled);
    assert_eq!(done.out_bytes, None);
}

/// Run the real `lb` command line against the fixture's daemon.
async fn lb(f: &Fixture, args: &[&str]) -> i32 {
    use clap::Parser;
    let mut argv = vec![
        "lb",
        "--config",
        "/nonexistent/lb.toml",
        "--url",
        f.client.base(),
    ];
    argv.extend_from_slice(args);
    loadbearer::cli::run_cli(loadbearer::cli::Cli::try_parse_from(argv).unwrap()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_puts_each_jobs_out_files_in_its_own_dir() {
    let f = start(
        tempfile::tempdir().unwrap(),
        &[("h1", 2, bash()), ("h2", 2, bash())],
        "",
    )
    .await;
    let out = tempfile::tempdir().unwrap();
    let d = out.path().to_str().unwrap();
    let read = |p: &str| std::fs::read_to_string(out.path().join(p)).unwrap();
    // run: straight into --out-dir; the job's exit code passes through.
    let code = lb(
        &f,
        &[
            "run",
            "--out",
            "res.txt",
            "--out-dir",
            d,
            "--",
            "echo run > res.txt; exit 3",
        ],
    )
    .await;
    assert_eq!(code, 3);
    assert_eq!(read("res.txt"), "run\n");
    // shard: same file name from every shard, one dir each.
    let code = lb(
        &f,
        &[
            "shard",
            "-n",
            "3",
            "-q",
            "--out",
            "res.txt",
            "--out-dir",
            d,
            "--",
            "echo $LB_SHARD > res.txt",
        ],
    )
    .await;
    assert_eq!(code, 0);
    for i in 0..3 {
        assert_eq!(read(&format!("shard-{i}/res.txt")), format!("{i}\n"));
    }
    // each: one dir per host.
    let code = lb(
        &f,
        &[
            "each",
            "-q",
            "--out",
            "res.txt",
            "--out-dir",
            d,
            "--",
            "echo $LB_HOST > res.txt",
        ],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(read("h1/res.txt"), "h1\n");
    assert_eq!(read("h2/res.txt"), "h2\n");
    // run --detach, then fetch.
    let j = f
        .client
        .submit(&{
            let mut s = spec("echo later > late.txt");
            s.out = vec!["late.txt".into()];
            s
        })
        .await
        .unwrap();
    wait_done(&f.client, &j.id, 30).await;
    let fetched = out.path().join("fetched");
    assert_eq!(
        lb(
            &f,
            &["fetch", &j.id, "--out-dir", fetched.to_str().unwrap()]
        )
        .await,
        0
    );
    assert_eq!(read("fetched/late.txt"), "later\n");
    // A second fetch finds nothing.
    assert_ne!(lb(&f, &["fetch", &j.id, "--out-dir", d]).await, 0);
}

/// A shell that works like `bash -s` until `down` exists in `dir`, then
/// fails every connection (probes too) the way ssh does when the host
/// can't be reached. Like ssh, the process the daemon talks to (a `cat`
/// here) only relays the shell's output, so killing it cuts the
/// connection and leaves the shell running.
fn flaky_shell(dir: &Path) -> String {
    let p = dir.join("flaky-shell.sh");
    std::fs::write(
        &p,
        format!(
            "d='{}'\nif [ -e \"$d/down\" ]; then echo 'ssh: connect to host h port 22: Network is unreachable' >&2; exit 255; fi\nf=\"$d/link.$$\"; mkfifo \"$f\"\nbash -s <&0 > \"$f\" 2>&1 &\nexec cat \"$f\"\n",
            dir.display()
        ),
    )
    .unwrap();
    format!("bash {}", p.display())
}

/// Wait for `cond` on the job, up to `secs`.
async fn wait_job(c: &Client, id: &str, secs: u64, what: &str, cond: impl Fn(&Job) -> bool) -> Job {
    let t = Instant::now();
    loop {
        let j = c.job(id).await.unwrap();
        if cond(&j) {
            return j;
        }
        assert!(t.elapsed() < Duration::from_secs(secs), "{what}: {j:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The pid of the worker shell a job runs in: the job prints `shell $$`.
async fn worker_pid(c: &Client, id: &str) -> String {
    let t = Instant::now();
    loop {
        let text = log(c, id).await;
        if let Some(pid) = text
            .lines()
            .find_map(|l| l.strip_prefix("shell "))
            .map(str::to_string)
        {
            return pid;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "never started: {text}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Cut a job's connection the way a network drop does: the host stops
/// answering and the relay its worker shell talks through dies (see
/// `flaky_shell`). The worker and the job run on.
fn drop_connection(dir: &Path, worker: &str) {
    std::fs::write(dir.join("down"), "").unwrap();
    cut(worker);
}

/// Kill the relay (the parent) of a `flaky_shell` worker.
fn cut(worker: &str) {
    let stat = std::fs::read_to_string(format!("/proc/{worker}/stat")).unwrap();
    let ppid = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap();
    let st = std::process::Command::new("kill")
        .args(["-9", ppid])
        .status()
        .unwrap();
    assert!(st.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_is_picked_up_again() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let f = start(dir, &[("h", 2, flaky_shell(&d))], "").await;
    let url = f.client.base().to_string();
    let go = d.join("go");
    let mut s = spec(&format!(
        "echo shell $$; echo first; while [ ! -e '{}' ]; do sleep 0.1; done; echo second; echo kept > res.txt; exit 7",
        go.display()
    ));
    // Running it again would end it as an error.
    s.retries = Some(0);
    s.out = vec!["res.txt".into()];
    let id = f.client.submit(&s).await.unwrap().id;
    let worker = worker_pid(&f.client, &id).await;
    drop_connection(&d, &worker);

    // It stays running on h, shown as reconnecting.
    let j = wait_job(&f.client, &id, 30, "never reconnecting", |j| {
        j.reconnecting_since.is_some()
    })
    .await;
    assert_eq!(j.state, JobState::Running, "{j:?}");
    let (code, out) = lb_cli(&url, &["status"], &[]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("reconnecting"), "{out}");
    let (_, out) = lb_cli(&url, &["status", &id], &[]);
    assert!(
        out.contains("lost its connection to h; reconnecting"),
        "{out}"
    );
    // A few failed tries later it is still waiting for h.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let j = f.client.job(&id).await.unwrap();
    assert_eq!(j.state, JobState::Running, "{j:?}");
    assert_eq!(j.attempts, 1);

    // h is back: the daemon follows the same attempt there again.
    std::fs::remove_file(d.join("down")).unwrap();
    wait_job(&f.client, &id, 30, "never reconnected", |j| {
        j.reconnecting_since.is_none()
    })
    .await;
    std::fs::write(&go, "").unwrap();
    let done = wait_done(&f.client, &id, 30).await;
    assert_eq!(done.state, JobState::Failed, "{done:?}");
    assert_eq!(done.exit_code, Some(7));
    assert_eq!(done.attempts, 1, "{done:?}");
    assert!(done.out_bytes.is_some(), "{done:?}");
    assert!(done.reconnecting_since.is_none());
    let text = log(&f.client, &id).await;
    assert_eq!(text.matches("first").count(), 1, "{text}");
    assert!(text.contains("second\n"), "{text}");
    assert!(text.contains("lost connection to h"), "{text}");
    assert!(text.contains("reconnecting for up to 600s"), "{text}");
    assert!(!text.contains("requeued"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_stays_away_loses_the_job_which_is_killed_there_when_it_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let f = start(
        dir,
        &[("h", 2, flaky_shell(&d)), ("other", 1, bash())],
        "reconnect_secs = 3",
    )
    .await;
    // The job starts on h, writes the pid it runs as, and waits there; on
    // `other` it just finishes.
    f.client.set_host("other", false).await.unwrap();
    let pidfile = d.join("job.pid");
    let s = spec(&format!(
        "echo shell $$; echo on $LB_HOST; if [ $LB_HOST = h ]; then echo $BASHPID > '{}'; exec sleep 120; fi",
        pidfile.display()
    ));
    let id = f.client.submit(&s).await.unwrap().id;
    let worker = worker_pid(&f.client, &id).await;
    let t = Instant::now();
    while std::fs::read_to_string(&pidfile).map_or(true, |p| p.trim().is_empty()) {
        assert!(t.elapsed() < Duration::from_secs(15), "no pid");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let job_pid: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    f.client.set_host("other", true).await.unwrap();
    drop_connection(&d, &worker);

    // Past the window it runs again elsewhere, using a retry.
    let done = wait_done(&f.client, &id, 40).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.host.as_deref(), Some("other"));
    assert_eq!(done.attempts, 2);
    let text = log(&f.client, &id).await;
    assert!(text.contains("h stayed unreachable for 3s"), "{text}");
    assert!(text.contains("requeued on another host"), "{text}");
    assert!(text.contains("on other"), "{text}");
    // The first copy still runs on h, out of reach; it is killed once h
    // answers again.
    assert!(alive(job_pid), "killed while h was unreachable?");
    std::fs::remove_file(d.join("down")).unwrap();
    let t = Instant::now();
    while alive(job_pid) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the first copy still runs: {}",
            log(&f.client, &id).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let t = Instant::now();
    while !log(&f.client, &id)
        .await
        .contains("lb-cancel signalled on h")
    {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{}",
            log(&f.client, &id).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_and_timeout_work_while_reconnecting() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let f = start(dir, &[("h", 2, flaky_shell(&d))], "").await;
    let mut ids = Vec::new();
    let mut pids = Vec::new();
    for (i, timeout) in [None, Some(8)].into_iter().enumerate() {
        let pidfile = d.join(format!("job{i}.pid"));
        let mut s = spec(&format!(
            "echo shell $$; echo $BASHPID > '{}'; exec sleep 120",
            pidfile.display()
        ));
        s.timeout_secs = timeout;
        let id = f.client.submit(&s).await.unwrap().id;
        let worker = worker_pid(&f.client, &id).await;
        let t = Instant::now();
        while std::fs::read_to_string(&pidfile).map_or(true, |p| p.trim().is_empty()) {
            assert!(t.elapsed() < Duration::from_secs(15), "no pid");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        pids.push(
            std::fs::read_to_string(&pidfile)
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap(),
        );
        ids.push((id, worker));
    }
    // Both lose their connection; their shells die together.
    std::fs::write(d.join("down"), "").unwrap();
    for (_, w) in &ids {
        cut(w);
    }
    for (id, _) in &ids {
        wait_job(&f.client, id, 30, "never reconnecting", |j| {
            j.reconnecting_since.is_some()
        })
        .await;
    }
    let cancelled = f.client.cancel(&ids[0].0).await.unwrap();
    assert_eq!(cancelled.id, ids[0].0);
    let done = wait_done(&f.client, &ids[0].0, 10).await;
    assert_eq!(done.state, JobState::Cancelled, "{done:?}");
    let done = wait_done(&f.client, &ids[1].0, 20).await;
    assert_eq!(done.state, JobState::TimedOut, "{done:?}");
    assert!(
        log(&f.client, &ids[1].0)
            .await
            .contains("timed out after 8s")
    );
    // Both still run on h until it answers; then what is left is killed.
    assert!(pids.iter().all(|&p| alive(p)));
    std::fs::remove_file(d.join("down")).unwrap();
    let t = Instant::now();
    while pids.iter().any(|&p| alive(p)) {
        assert!(t.elapsed() < Duration::from_secs(20), "still running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
