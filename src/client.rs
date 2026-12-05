//! HTTP client for the daemon API, used by the CLI.

use crate::api::{
    ApiError, HDR_DONE, HDR_HOST, HDR_NEXT_OFFSET, HDR_STATE, HostInfo, Job, JobSpec, MAX_WAIT_MS,
    WatchItem, WatchRequest, WatchResponse,
};
use serde::de::DeserializeOwned;
use std::fmt;
use std::time::Duration;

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

#[derive(Clone)]
pub struct Client {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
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
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.request(method, format!("{}{}", self.base, path));
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let resp = rb.send().await.map_err(|e| {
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
        })?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Err(match serde_json::from_str::<ApiError>(&text) {
            Ok(e) => ClientError::Api {
                status,
                code: e.code,
                msg: e.error,
            },
            Err(_) => ClientError::Api {
                status,
                code: "http".into(),
                msg: text.chars().take(300).collect(),
            },
        })
    }

    async fn json<T: DeserializeOwned>(&self, rb: reqwest::RequestBuilder) -> Result<T> {
        let resp = self.send(rb).await?;
        resp.json::<T>()
            .await
            .map_err(|e| ClientError::Other(format!("bad response from daemon: {e}")))
    }

    pub async fn health(&self) -> Result<serde_json::Value> {
        self.json(self.req(reqwest::Method::GET, "/health")).await
    }

    pub async fn submit(&self, spec: &JobSpec) -> Result<Job> {
        self.json(self.req(reqwest::Method::POST, "/jobs").json(spec))
            .await
    }

    /// Queue several jobs with one request: all of them, or none.
    pub async fn submit_many(&self, specs: &[JobSpec]) -> Result<Vec<Job>> {
        self.json(self.req(reqwest::Method::POST, "/jobs/batch").json(specs))
            .await
    }

    /// Wait up to `wait_ms` for new output or the end of any of these jobs.
    pub async fn watch(&self, jobs: Vec<WatchItem>, wait_ms: u64) -> Result<WatchResponse> {
        let req = WatchRequest { jobs, wait_ms };
        self.json(self.req(reqwest::Method::POST, "/watch").json(&req))
            .await
    }

    pub async fn jobs(&self) -> Result<Vec<Job>> {
        self.json(self.req(reqwest::Method::GET, "/jobs")).await
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        self.json(self.req(reqwest::Method::GET, &format!("/jobs/{id}")))
            .await
    }

    pub async fn cancel(&self, id: &str) -> Result<Job> {
        self.json(self.req(reqwest::Method::POST, &format!("/jobs/{id}/cancel")))
            .await
    }

    /// The job's log from `offset`, without waiting.
    pub async fn log(&self, id: &str, offset: u64) -> Result<LogChunk> {
        self.log_wait(id, offset, 0, None).await
    }

    /// The job's log from `offset`. With nothing new, the daemon waits up to
    /// `wait_ms` for output, for the job to end, or for its state to stop
    /// being `state`.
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
        let resp = self.send(self.req(reqwest::Method::GET, &path)).await?;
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

    pub async fn hosts(&self) -> Result<Vec<HostInfo>> {
        self.json(self.req(reqwest::Method::GET, "/hosts")).await
    }

    pub async fn set_host(&self, name: &str, enabled: bool) -> Result<HostInfo> {
        let action = if enabled { "enable" } else { "drain" };
        self.json(self.req(reqwest::Method::POST, &format!("/hosts/{name}/{action}")))
            .await
    }

    /// Wait until the job is finished.
    pub async fn wait(&self, id: &str) -> Result<Job> {
        loop {
            let path = format!("/jobs/{id}?wait_ms={MAX_WAIT_MS}");
            let j: Job = self.json(self.req(reqwest::Method::GET, &path)).await?;
            if j.state.is_done() {
                return Ok(j);
            }
        }
    }
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}
