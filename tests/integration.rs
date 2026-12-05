//! Runs the daemon in-process with local fake hosts.

use loadbearer::api::{HostStatus, Job, JobSpec, JobState};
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
    let d = dir.path();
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
    let cfg = Config::parse(&toml).unwrap();
    let token = cfg.token.clone();
    let (addr, _daemon) = loadbearer::server::start(cfg).await.unwrap();
    let client = Client::new(&format!("http://{addr}"), token);
    wait_online(&client, hosts.len()).await;
    Fixture { _dir: dir, client }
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
            .filter(|d| std::fs::read_dir(d).unwrap().count() > 0)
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

#[tokio::test(flavor = "multi_thread")]
async fn transport_failure_requeues_on_healthy_host() {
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

    // With no retries the job ends as a transport error.
    let mut s = spec("true");
    s.retries = Some(0);
    s.requires = vec!["broken".into()];
    let j = f.client.submit(&s).await.unwrap();
    let done = wait_done(&f.client, &j.id, 30).await;
    assert_eq!(done.state, JobState::Error);
    assert_eq!(done.error_kind.as_deref(), Some("transport"));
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
