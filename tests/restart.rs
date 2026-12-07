//! `lb restart` end to end: a real `lb serve` in a fake HOME, run by a
//! stand-in `systemctl` on PATH that stops and starts it the way systemd
//! would. The real user manager and its loadbearer service are never touched.
#![cfg(target_os = "linux")]

use loadbearer::api::{JobSpec, JobState};
use loadbearer::client::Client;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct Setup {
    dir: tempfile::TempDir,
    url: String,
}

impl Setup {
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn unit(&self) -> PathBuf {
        self.p("home/.config/systemd/user/loadbearer.service")
    }

    fn pid(&self) -> String {
        std::fs::read_to_string(self.p("pid"))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn systemctl(&self, args: &[&str]) {
        let ok = Command::new(self.p("bin/systemctl"))
            .args(args)
            .env("HOME", self.p("home"))
            .status()
            .unwrap()
            .success();
        assert!(ok, "systemctl {args:?}");
    }

    /// `lb [--json] restart` here: exit code and stdout + stderr.
    fn restart(&self, json: bool) -> (i32, String) {
        let path = format!(
            "{}:{}",
            self.p("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(env!("CARGO_BIN_EXE_lb"))
            .args(if json {
                &["--json", "restart"][..]
            } else {
                &["restart"]
            })
            .env("HOME", self.p("home"))
            .env("PATH", path)
            .env("LB_CONFIG", self.p("config.toml"))
            .env_remove("LB_URL")
            .env_remove("LB_TOKEN")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code().unwrap_or(-1), text)
    }

    fn restarts(&self) -> usize {
        std::fs::read_to_string(self.p("systemctl.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("restart"))
            .count()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        // Let the jobs end, then stop the daemon.
        let _ = std::fs::write(self.p("go"), "");
        let pid = self.pid();
        if !pid.is_empty() {
            let _ = Command::new("kill").arg(&pid).status();
        }
    }
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        d.join("config.toml"),
        format!(
            "listen = \"127.0.0.1:{port}\"\nprobe_interval_secs = 1\nprobe_timeout_secs = 10\nstate_dir = \"{}\"\n[[host]]\nname = \"h\"\nslots = 4\nshell = 'bash -s'\nbase_dir = \"{}\"\nrespect_external_load = false\n",
            d.join("state").display(),
            d.join("h").display()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(d.join("bin")).unwrap();
    std::fs::create_dir_all(d.join("home/.config/systemd/user")).unwrap();
    std::fs::write(
        d.join("home/.config/systemd/user/loadbearer.service"),
        loadbearer::init::UNIT_TEMPLATE,
    )
    .unwrap();
    // `start` and `restart` run `lb serve` in the background (so it isn't
    // this test's child, and its stop can be waited for), `show` gives its
    // pid as the unit's MainPID. `hook`, if there, runs while no daemon does.
    script(
        &d.join("bin/systemctl"),
        &format!(
            "D='{d}'\necho \"$*\" >> \"$D/systemctl.log\"\ncase \"$*\" in\n  *show*) cat \"$D/mainpid\" 2>/dev/null || cat \"$D/pid\";;\n  *restart*|*start*)\n    p=$(cat \"$D/pid\" 2>/dev/null)\n    if [ -n \"$p\" ]; then kill \"$p\"; while kill -0 \"$p\" 2>/dev/null; do sleep 0.05; done; fi\n    [ -x \"$D/hook\" ] && \"$D/hook\"\n    '{lb}' serve --config \"$D/config.toml\" >> \"$D/serve.log\" 2>&1 < /dev/null &\n    echo $! > \"$D/pid\";;\nesac\nexit 0\n",
            d = d.display(),
            lb = env!("CARGO_BIN_EXE_lb"),
        ),
    );
    Setup {
        url: format!("http://127.0.0.1:{port}"),
        dir,
    }
}

async fn wait_for(what: &str, secs: u64, mut ok: impl AsyncFnMut() -> bool) {
    let t = Instant::now();
    while !ok().await {
        assert!(t.elapsed() < Duration::from_secs(secs), "{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn spec(cmd: &str) -> JobSpec {
    JobSpec {
        command: cmd.into(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_running_jobs_and_says_which_it_picked_up() {
    let s = setup();
    s.systemctl(&["--user", "start", "loadbearer"]);
    let c = Client::new(&s.url, None);
    wait_for("the daemon never answered", 20, async || {
        c.hosts()
            .await
            .is_ok_and(|hs| hs.iter().all(|h| h.cores.is_some()))
    })
    .await;

    // Both jobs wait for `go`. The hook takes `lost` off its host while no
    // daemon runs, so only `kept` is there to pick up.
    let go = s.p("go");
    let wait_go = format!("while [ ! -e '{}' ]; do sleep 0.1; done", go.display());
    let kept = c
        .submit(&spec(&format!("echo before; {wait_go}; echo after")))
        .await
        .unwrap()
        .id;
    let lost = c
        .submit(&spec(&format!("echo started; {wait_go}")))
        .await
        .unwrap()
        .id;
    for id in [&kept, &lost] {
        wait_for("the job never started", 20, async || {
            c.log(id, 0).await.is_ok_and(|l| !l.data.is_empty())
        })
        .await;
    }
    script(
        &s.p("hook"),
        &format!(
            "f='{}'\nread -r p < \"$f\" && {{ kill -9 -- -\"$p\" || kill -9 \"$p\"; }} 2>/dev/null\nrm -f \"$f\"\n",
            s.p(&format!("h/run/{lost}.pid")).display()
        ),
    );

    let old_pid = s.pid();
    let (code, out) = s.restart(true);
    assert_eq!(code, 0, "{out}");
    assert_ne!(s.pid(), old_pid);
    assert_eq!(s.restarts(), 1);
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect(&out);
    assert_eq!(v["restarted"], true, "{v}");
    assert_eq!(v["via"], "systemd", "{v}");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"), "{v}");
    let state = |id: &str| {
        v["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == id)
            .map(|j| j["state"].as_str().unwrap().to_string())
    };
    assert_eq!(state(&kept).as_deref(), Some("picked_up"), "{v}");
    assert_eq!(state(&lost).as_deref(), Some("rerun"), "{v}");
    assert_eq!(v["jobs"].as_array().unwrap().len(), 2, "{v}");

    // The job that was picked up ends as one attempt.
    std::fs::write(&go, "").unwrap();
    let job = tokio::time::timeout(Duration::from_secs(40), c.wait(&kept))
        .await
        .expect("the job never finished")
        .unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.attempts, 1);
    let log = String::from_utf8(c.log(&kept, 0).await.unwrap().data).unwrap();
    assert_eq!(log.matches("before").count(), 1, "{log}");
    assert!(log.contains("after"), "{log}");

    // The job that ran again ends too; with nothing running, a restart says so.
    let job = tokio::time::timeout(Duration::from_secs(40), c.wait(&lost))
        .await
        .expect("the rerun never finished")
        .unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.attempts, 2);
    let (code, out) = s.restart(false);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("restarted; no jobs were running"), "{out}");
    assert_eq!(s.restarts(), 2);

    // A unit from an older lb would kill jobs here: refused, nothing restarted.
    let unit = std::fs::read_to_string(s.unit()).unwrap();
    std::fs::write(s.unit(), unit.replace("KillMode=process", "KillMode=mixed")).unwrap();
    let (code, out) = s.restart(true);
    assert_eq!(code, 78, "{out}");
    assert!(out.contains("lb init --keep-config"), "{out}");
    std::fs::write(s.unit(), unit).unwrap();

    // A daemon the unit doesn't run (say `lb serve` in a terminal) is left
    // alone, with what to do instead.
    std::fs::write(s.p("mainpid"), "1\n").unwrap();
    let (code, out) = s.restart(true);
    assert_eq!(code, 1, "{out}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect(&out);
    assert_eq!(v["restarted"], false, "{v}");
    assert_eq!(v["via"], "manual", "{v}");
    assert!(v["fix"].as_str().unwrap().contains("lb serve"), "{v}");
    assert_eq!(
        s.restarts(),
        2,
        "the refused restarts never reached systemctl"
    );
}
