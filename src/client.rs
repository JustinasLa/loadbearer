//! HTTP client for the daemon API, used by the CLI.

use crate::api::{
    ApiError, HDR_BASE, HDR_BUILD, HDR_DONE, HDR_HOST, HDR_NEXT_OFFSET, HDR_STATE, HDR_VERSION,
    HostInfo, Job, JobSpec, MAX_WAIT_MS, WatchItem, WatchRequest, WatchResponse,
};
use crate::version::Build;
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long a client following a job keeps trying to reach a daemon that went
/// away (a restart takes a few seconds) before it gives up.
pub const RECONNECT_FOR: Duration = Duration::from_secs(60);

/// Set once the version warning was printed (or isn't wanted), so `lb`
/// prints it at most once per run.
static VERSION_NOTED: AtomicBool = AtomicBool::new(false);

/// Don't print the version warning in this process (`lb doctor` reports
/// the mismatch as one of its checks instead).
pub fn quiet_version_warning() {
    VERSION_NOTED.store(true, Ordering::Relaxed);
}

/// The warning to print when the daemon runs another build than this `lb`:
/// another version, or the same version from another git commit.
pub fn version_warning(daemon: &str, build: Build) -> Option<String> {
    crate::version::mismatch(daemon, build).map(|m| {
        format!("lb: warning: {m}: restart the daemon (`lb restart`) so both run the same build")
    })
}

/// Warn once on stderr when the daemon that answered `resp` runs another
/// build. Daemons older than the version header send none and are skipped;
/// ones older than the build header count as another build.
fn note_version(resp: &reqwest::Response) {
    if VERSION_NOTED.load(Ordering::Relaxed) {
        return;
    }
    let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok());
    let Some(v) = header(HDR_VERSION) else {
        return;
    };
    if let Some(w) = version_warning(v, Build::from_header(header(HDR_BUILD)))
        && !VERSION_NOTED.swap(true, Ordering::Relaxed)
    {
        eprintln!("{w}");
    }
}

/// Errors the CLI maps to fixed exit codes.
#[derive(Debug)]
pub enum ClientError {
    /// Could not connect to the daemon at all.
    Unreachable {
        url: String,
        detail: String,
    },
    /// The daemon answered with an error.
    Api {
        status: u16,
        code: String,
        msg: String,
    },
    Other(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Unreachable { url, detail } => write!(
                f,
                "cannot reach the loadbearer daemon at {url} ({detail}).\n\
                 Fix: start it with `systemctl --user start loadbearer` (or run `lb serve`), \
                 then check `lb doctor`."
            ),
            ClientError::Api { status, code, msg } => {
                write!(f, "daemon error {status} {code}: {msg}")?;
                if code == "unauthorized" {
                    write!(
                        f,
                        "\nFix: pass --token or set LB_TOKEN to the daemon's token."
                    )?;
                }
                Ok(())
            }
            ClientError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ClientError {}

pub type Result<T> = std::result::Result<T, ClientError>;

/// Longest an upload or download of files may take.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Client {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
    reconnect_for: Duration,
}

/// Result of checking whether the daemon already has a `--here` snapshot.
pub enum SnapshotCheck {
    Exists,
    Missing { base: Option<String> },
}

pub struct LogChunk {
    pub data: Vec<u8>,
    pub next_offset: u64,
    pub done: bool,
    /// The job's state and host when the daemon answered.
    pub state: Option<String>,
    pub host: Option<String>,
}

impl Client {
    pub fn new(base: &str, token: Option<String>) -> Client {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_millis(MAX_WAIT_MS + 15_000));
        if !base.starts_with("https://") {
            // Plain http (the usual loopback daemon): don't read the system's
            // certificate store, which costs more than the request itself.
            builder = builder.tls_certs_only(std::iter::empty());
        }
        let http = builder.build().expect("http client");
        Client {
            base: base.trim_end_matches('/').to_string(),
            token: token.filter(|t| !t.is_empty()),
            http,
            reconnect_for: RECONNECT_FOR,
        }
    }

    /// How long following requests retry while the daemon is unreachable.
    pub fn with_reconnect(mut self, d: Duration) -> Client {
        self.reconnect_for = d;
        self
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.request(method, format!("{}{}", self.base, path));
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    fn send_err(&self, e: reqwest::Error) -> ClientError {
        if e.is_connect() || e.is_timeout() {
            ClientError::Unreachable {
                url: self.base.clone(),
                detail: root_cause(&e),
            }
        } else {
            ClientError::Other(format!(
                "request to {} failed: {}",
                self.base,
                root_cause(&e)
            ))
        }
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let resp = rb.send().await.map_err(|e| self.send_err(e))?;
        self.check(resp).await
    }

    /// `send` for requests that only read (following a job): while the
    /// daemon can't be reached, retry for `reconnect_for`, so a client rides
    /// out a daemon restart.
    async fn send_following(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let give_up = Instant::now() + self.reconnect_for;
        let mut lost = false;
        loop {
            let attempt = rb.try_clone().expect("request bodies are not streams");
            match attempt.send().await {
                Ok(resp) => {
                    if lost {
                        eprintln!("lb: reconnected to the daemon");
                    }
                    return self.check(resp).await;
                }
                Err(e) if Instant::now() < give_up => {
                    if !lost {
                        lost = true;
                        eprintln!(
                            "lb: lost the daemon at {} ({}); it may be restarting, retrying for up to {}s",
                            self.base,
                            root_cause(&e),
                            self.reconnect_for.as_secs()
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(self.send_err(e)),
            }
        }
    }

    async fn check(&self, resp: reqwest::Response) -> Result<reqwest::Response> {
        note_version(&resp);
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let (code, msg) = match serde_json::from_str::<ApiError>(&text) {
            Ok(e) => (e.code, e.error),
            Err(_) => ("http".into(), text.chars().take(300).collect()),
        };
        Err(ClientError::Api { status, code, msg })
    }

    async fn json<T: DeserializeOwned>(&self, rb: reqwest::RequestBuilder) -> Result<T> {
        parse(self.send(rb).await?).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.json(self.req(Method::GET, path)).await
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T> {
        self.json(self.req(Method::POST, path).json(body)).await
    }

    pub async fn health(&self) -> Result<serde_json::Value> {
        self.get("/health").await
    }

    pub async fn submit(&self, spec: &JobSpec) -> Result<Job> {
        self.post("/jobs", spec).await
    }

    /// Queue several jobs with one request: all of them, or none.
    pub async fn submit_many(&self, specs: &[JobSpec]) -> Result<Vec<Job>> {
        self.post("/jobs/batch", &specs).await
    }

    /// Wait up to `wait_ms` for new output or the end of any of these jobs.
    /// Rides out a daemon restart (see `RECONNECT_FOR`).
    pub async fn watch(&self, jobs: Vec<WatchItem>, wait_ms: u64) -> Result<WatchResponse> {
        let rb = self
            .req(Method::POST, "/watch")
            .json(&WatchRequest { jobs, wait_ms });
        parse(self.send_following(rb).await?).await
    }

    pub async fn jobs(&self) -> Result<Vec<Job>> {
        self.get("/jobs").await
    }

    /// The last `n` jobs (all of them from a daemon older than `?last`).
    pub async fn last_jobs(&self, n: usize) -> Result<Vec<Job>> {
        self.get(&format!("/jobs?last={n}")).await
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        self.get(&format!("/jobs/{id}")).await
    }

    pub async fn cancel(&self, id: &str) -> Result<Job> {
        self.json(self.req(Method::POST, &format!("/jobs/{id}/cancel")))
            .await
    }

    /// The job's log from `offset`, without waiting.
    pub async fn log(&self, id: &str, offset: u64) -> Result<LogChunk> {
        self.log_wait(id, offset, 0, None).await
    }

    /// The job's log from `offset`. With nothing new, the daemon waits up to
    /// `wait_ms` for output, for the job to end, or for its state to stop
    /// being `state`. A waiting read rides out a daemon restart.
    pub async fn log_wait(
        &self,
        id: &str,
        offset: u64,
        wait_ms: u64,
        state: Option<&str>,
    ) -> Result<LogChunk> {
        let mut path = format!("/jobs/{id}/log?offset={offset}&wait_ms={wait_ms}");
        if let Some(s) = state {
            path += &format!("&state={s}");
        }
        let rb = self.req(Method::GET, &path);
        let resp = if wait_ms > 0 {
            self.send_following(rb).await?
        } else {
            self.send(rb).await?
        };
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let next_offset = header(HDR_NEXT_OFFSET)
            .and_then(|v| v.parse().ok())
            .unwrap_or(offset);
        let done = header(HDR_DONE).as_deref() == Some("true");
        let state = header(HDR_STATE);
        let host = header(HDR_HOST);
        let data = resp
            .bytes()
            .await
            .map_err(|e| ClientError::Other(format!("reading log: {e}")))?
            .to_vec();
        Ok(LogChunk {
            data,
            next_offset,
            done,
            state,
            host,
        })
    }

    /// Check whether the daemon already has snapshot `id`, optionally asking
    /// for the latest cached base commit for `scope` (for incremental upload).
    pub async fn check_snapshot(&self, id: &str, scope: Option<&str>) -> Result<SnapshotCheck> {
        let path = match scope {
            Some(s) => format!("/snapshots/{id}?scope={s}"),
            None => format!("/snapshots/{id}"),
        };
        let resp = self
            .req(Method::GET, &path)
            .send()
            .await
            .map_err(|e| self.send_err(e))?;
        note_version(&resp);
        if resp.status().is_success() {
            return Ok(SnapshotCheck::Exists);
        }
        if resp.status().as_u16() == 404 {
            let base = resp
                .headers()
                .get(HDR_BASE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            return Ok(SnapshotCheck::Missing { base });
        }
        self.check(resp).await?;
        Ok(SnapshotCheck::Exists)
    }

    /// Upload a snapshot pack (full, or delta against `base`).
    pub async fn upload_snapshot(
        &self,
        id: &str,
        pack: Vec<u8>,
        base: Option<&str>,
        scope: Option<&str>,
    ) -> Result<()> {
        let mut path = format!("/snapshots/{id}");
        let mut sep = '?';
        if let Some(b) = base {
            path.push(sep);
            path.push_str("base=");
            path.push_str(b);
            sep = '&';
        }
        if let Some(s) = scope {
            path.push(sep);
            path.push_str("scope=");
            path.push_str(s);
        }
        let rb = self
            .req(Method::PUT, &path)
            .header("content-type", "application/octet-stream")
            .timeout(TRANSFER_TIMEOUT)
            .body(pack);
        self.send(rb).await.map(|_| ())
    }

    /// Upload a `--here` snapshot unless the daemon already has it.
    pub async fn put_snapshot(&self, id: &str, pack: Vec<u8>) -> Result<()> {
        if matches!(self.check_snapshot(id, None).await?, SnapshotCheck::Exists) {
            return Ok(());
        }
        self.upload_snapshot(id, pack, None, None).await
    }

    /// The job's `--out` files as a tar archive; None if it has none here.
    pub async fn out(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let rb = self
            .req(Method::GET, &format!("/jobs/{id}/out"))
            .timeout(TRANSFER_TIMEOUT);
        let resp = match self.send(rb).await {
            Ok(r) => r,
            Err(ClientError::Api { status: 404, .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let body = resp
            .bytes()
            .await
            .map_err(|e| ClientError::Other(format!("downloading --out files: {e}")))?;
        Ok(Some(body.to_vec()))
    }

    /// Let the daemon delete the job's `--out` files.
    pub async fn delete_out(&self, id: &str) -> Result<()> {
        self.send(self.req(Method::DELETE, &format!("/jobs/{id}/out")))
            .await
            .map(|_| ())
    }

    pub async fn hosts(&self) -> Result<Vec<HostInfo>> {
        self.get("/hosts").await
    }

    /// What the daemon did with the jobs the one before it left running.
    pub async fn recovery(&self) -> Result<crate::api::Recovery> {
        self.get("/recovery").await
    }

    pub async fn set_host(&self, name: &str, enabled: bool) -> Result<HostInfo> {
        let action = if enabled { "enable" } else { "drain" };
        self.json(self.req(Method::POST, &format!("/hosts/{name}/{action}")))
            .await
    }

    /// Wait until the job is finished. Rides out a daemon restart.
    pub async fn wait(&self, id: &str) -> Result<Job> {
        loop {
            let rb = self.req(Method::GET, &format!("/jobs/{id}?wait_ms={MAX_WAIT_MS}"));
            let j: Job = parse(self.send_following(rb).await?).await?;
            if j.state.is_done() {
                return Ok(j);
            }
        }
    }
}

async fn parse<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    resp.json::<T>()
        .await
        .map_err(|e| ClientError::Other(format!("bad response from daemon: {e}")))
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}

#[cfg(test)]
mod tests {
    use super::version_warning;
    use crate::version::{BUILD, Build, SEMVER, VERSION};

    #[test]
    fn warns_only_on_another_build() {
        assert_eq!(version_warning(SEMVER, Build::from_header(BUILD)), None);
        let w = version_warning("0.0.1", Build::Unknown).unwrap();
        assert!(
            w.contains("daemon is 0.0.1,")
                && w.contains(&format!("lb is {VERSION}:"))
                && w.contains("`lb restart`"),
            "{w}"
        );
        // Same version, another commit.
        let w = version_warning(SEMVER, Build::Known("0000000"));
        assert_eq!(w.is_some(), BUILD.is_some(), "{w:?}");
        if let Some(w) = w {
            assert!(w.contains(&format!("daemon is {SEMVER} (0000000)")), "{w}");
        }
    }
}
