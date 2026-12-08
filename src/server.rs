//! HTTP JSON API served by `lb serve`.

use crate::api::{
    ApiError, HDR_BASE, HDR_BUILD, HDR_DONE, HDR_HOST, HDR_NEXT_OFFSET, HDR_STATE, HDR_VERSION,
    HostInfo, Job, JobSpec, MAX_WAIT_MS, WatchRequest, WatchResponse, WatchUpdate,
};
use crate::config::Config;
use crate::daemon::{ApiErr, Daemon, Shutdown};
use crate::secretstore::{Keeping, NoStore, SecretStore};
use crate::snapshot::MAX_SNAPSHOT;
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Most log bytes in one `/watch` answer.
const WATCH_BYTES: usize = 2 * 1024 * 1024;

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = ApiError {
            error: self.msg,
            code: self.code.to_string(),
        };
        (status, Json(body)).into_response()
    }
}

type D = State<Arc<Daemon>>;
type Res<T> = Result<T, ApiErr>;

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/jobs", post(submit).get(list_jobs))
        .route("/jobs/batch", post(submit_batch))
        .route("/watch", post(watch))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/log", get(get_log))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/jobs/{id}/out", get(get_out).delete(delete_out))
        .route(
            "/snapshots/{id}",
            put(put_snapshot)
                .get(get_snapshot)
                .layer(DefaultBodyLimit::max(MAX_SNAPSHOT as usize + 1)),
        )
        .route("/hosts", get(hosts))
        .route("/recovery", get(recovery))
        .route("/hosts/{name}/drain", post(drain))
        .route("/hosts/{name}/enable", post(enable))
        .layer(middleware::from_fn_with_state(d.clone(), auth))
        // Outside `auth`, so a 401 carries the version too.
        .layer(middleware::map_response(version_header))
        .with_state(d)
}

async fn version_header(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        HDR_VERSION,
        HeaderValue::from_static(crate::version::SEMVER),
    );
    let unknown = HeaderValue::from_static(crate::version::UNKNOWN);
    // `LB_BUILD` set by hand at build time could hold anything.
    let build = crate::version::BUILD.map_or(Ok(unknown.clone()), HeaderValue::from_str);
    h.insert(HDR_BUILD, build.unwrap_or(unknown));
    resp
}

/// Constant-time comparison so the token can't be guessed byte by byte.
fn token_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a request's Host names the daemon without DNS: `localhost` or an
/// IP address, with or without a port. A missing Host passes (browsers
/// always send one).
///
/// Without a token, this is what keeps web pages out: a page can't send the
/// token, but through DNS rebinding it can make its own domain point at
/// 127.0.0.1 and then post jobs as a same-origin request. The Host of such a
/// request is still that domain.
fn local_host_header(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return true;
    };
    let name = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, port)) if port.is_empty() || port.starts_with(':') => ip,
            _ => return false,
        },
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok()
}

async fn auth(State(d): D, req: Request, next: Next) -> Response {
    let Some(token) = d.cfg.token.as_deref().filter(|t| !t.is_empty()) else {
        let host = match req.headers().get(header::HOST) {
            Some(v) => Some(v.to_str().unwrap_or("?")),
            None => req.uri().authority().map(|a| a.as_str()),
        };
        if local_host_header(host) {
            return next.run(req).await;
        }
        return ApiErr {
            status: 403,
            code: "bad_host",
            msg: format!(
                "this daemon has no token, so it only answers requests addressed to 127.0.0.1, [::1] or localhost, not {:?} (this keeps web pages out). Use --url http://127.0.0.1:PORT, or set `token` in the config",
                host.unwrap_or("")
            ),
        }
        .into_response();
    };
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if token_eq(given.as_bytes(), token.as_bytes()) {
        next.run(req).await
    } else {
        ApiErr {
            status: 401,
            code: "unauthorized",
            msg: "missing or wrong bearer token (set LB_TOKEN or `token` in the config)".into(),
        }
        .into_response()
    }
}

async fn health(State(d): D) -> Json<serde_json::Value> {
    let disk = d.state_disk().await;
    let (secret_store, secret_store_detail) = d.secret_store_status();
    Json(serde_json::json!({
        "ok": true,
        "version": crate::version::SEMVER,
        "build": crate::version::BUILD,
        "pid": std::process::id(),
        "started_ms": d.started_ms,
        "hosts": d.cfg.hosts.len(),
        "state_dir": d.state_dir.display().to_string(),
        "state_dir_free_mb": disk.map(|x| x.0),
        "state_dir_total_mb": disk.map(|x| x.1),
        "secret_store": secret_store,
        "secret_store_detail": secret_store_detail,
    }))
}

async fn recovery(State(d): D) -> Json<crate::api::Recovery> {
    Json(d.recovery())
}

async fn submit(State(d): D, Json(spec): Json<JobSpec>) -> Res<(StatusCode, Json<Job>)> {
    Ok((StatusCode::CREATED, Json(d.submit(spec)?)))
}

async fn submit_batch(
    State(d): D,
    Json(specs): Json<Vec<JobSpec>>,
) -> Res<(StatusCode, Json<Vec<Job>>)> {
    Ok((StatusCode::CREATED, Json(d.submit_many(specs)?)))
}

#[derive(Deserialize)]
struct ListQuery {
    /// Only the last this many jobs.
    last: Option<usize>,
}

async fn list_jobs(State(d): D, Query(q): Query<ListQuery>) -> Json<Vec<Job>> {
    Json(match q.last {
        Some(n) => d.last_jobs(n),
        None => d.jobs(),
    })
}

/// Long-poll state: wakes on any job change until `wait_ms` has passed.
struct News {
    rx: tokio::sync::watch::Receiver<u64>,
    until: Instant,
    wait: bool,
}

impl News {
    fn new(d: &Daemon, wait_ms: u64) -> News {
        News {
            rx: d.subscribe(),
            until: Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS)),
            wait: wait_ms > 0,
        }
    }

    fn for_job(d: &Daemon, id: &str, wait_ms: u64) -> Res<News> {
        Ok(News {
            rx: d.subscribe_job(id)?,
            until: Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS)),
            wait: wait_ms > 0,
        })
    }

    /// Call before looking at the daemon, so a change during the look counts.
    fn seen(&mut self) {
        self.rx.borrow_and_update();
    }

    /// Wait for the next change. False when the caller should answer now.
    async fn more(&mut self) -> bool {
        self.wait
            && matches!(
                tokio::time::timeout_at(self.until, self.rx.changed()).await,
                Ok(Ok(()))
            )
    }
}

#[derive(Deserialize)]
struct JobQuery {
    /// Wait this long for the job to finish before answering.
    #[serde(default)]
    wait_ms: u64,
}

async fn get_job(State(d): D, Path(id): Path<String>, Query(q): Query<JobQuery>) -> Res<Json<Job>> {
    let mut news = News::for_job(&d, &id, q.wait_ms)?;
    loop {
        news.seen();
        let j = d.job(&id)?;
        if j.state.is_done() || !news.more().await {
            return Ok(Json(j));
        }
    }
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    offset: u64,
    /// With nothing new to send, wait this long for output, the end of the
    /// job, or a state other than `state`.
    #[serde(default)]
    wait_ms: u64,
    state: Option<String>,
}

async fn get_log(State(d): D, Path(id): Path<String>, Query(q): Query<LogQuery>) -> Res<Response> {
    let mut news = News::for_job(&d, &id, q.wait_ms)?;
    loop {
        news.seen();
        if d.log_ready(&id, q.offset, q.state.as_deref())? || !news.more().await {
            break;
        }
    }
    let read = d.read_log(&id, q.offset)?;
    let mut resp = read.data.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(HDR_NEXT_OFFSET, HeaderValue::from(read.next));
    h.insert(
        HDR_DONE,
        HeaderValue::from_static(if read.done { "true" } else { "false" }),
    );
    h.insert(HDR_STATE, HeaderValue::from_static(read.state.as_str()));
    if let Some(Ok(host)) = read.host.as_deref().map(HeaderValue::from_str) {
        h.insert(HDR_HOST, host);
    }
    Ok(resp)
}

async fn watch(State(d): D, Json(req): Json<WatchRequest>) -> Res<Json<WatchResponse>> {
    let mut news = News::new(&d, req.wait_ms);
    let items: Vec<(&str, u64)> = req.jobs.iter().map(|j| (j.id.as_str(), j.offset)).collect();
    let mut updates = Vec::new();
    let mut bytes = 0;
    loop {
        news.seen();
        for i in d.changed(&items)? {
            let (id, offset) = items[i];
            let (read, job) = d.read_log_and_job(id, offset)?;
            bytes += read.data.len();
            updates.push(WatchUpdate {
                id: id.to_string(),
                data: B64.encode(&read.data),
                next_offset: read.next,
                done: read.done,
                job,
            });
            if bytes > WATCH_BYTES {
                break; // the caller asks again for the rest
            }
        }
        if !updates.is_empty() || !news.more().await {
            return Ok(Json(WatchResponse { updates }));
        }
    }
}

async fn cancel(State(d): D, Path(id): Path<String>) -> Res<Json<Job>> {
    Ok(Json(d.cancel(&id)?))
}

/// The job's `--out` files: a tar archive, streamed.
async fn get_out(State(d): D, Path(id): Path<String>) -> Res<Response> {
    use tokio::io::AsyncReadExt;
    let path = d.out_file(&id)?;
    let io = |e: std::io::Error| ApiErr {
        status: 500,
        code: "io",
        msg: format!("cannot read --out files: {e}"),
    };
    let f = tokio::fs::File::open(&path).await.map_err(io)?;
    let len = f.metadata().await.map_err(io)?.len();
    let chunks = futures_util::stream::unfold(Some(f), |f| async move {
        let mut f = f?;
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(axum::body::Bytes::from(buf)), Some(f)))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    let mut resp = Body::from_stream(chunks).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    Ok(resp)
}

async fn delete_out(State(d): D, Path(id): Path<String>) -> Res<StatusCode> {
    d.delete_out(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SnapshotQuery {
    scope: Option<String>,
    base: Option<String>,
}

/// 200 if the daemon has the snapshot (and keeps it a while longer), 404 if not.
/// On 404, includes `x-lb-base` when the daemon has a previous snapshot for
/// `scope` so the client can upload a tiny incremental delta pack.
async fn get_snapshot(
    State(d): D,
    Path(id): Path<String>,
    Query(q): Query<SnapshotQuery>,
) -> Res<Response> {
    if d.has_snapshot(&id, q.scope.as_deref())? {
        return Ok(StatusCode::OK.into_response());
    }
    let mut resp = ApiErr {
        status: 404,
        code: "not_found",
        msg: format!("snapshot {id} not found"),
    }
    .into_response();
    if let Some(scope) = q.scope.as_deref()
        && let Some(base) = d.last_snapshot_for(scope)
        && let Ok(val) = HeaderValue::from_str(&base)
    {
        resp.headers_mut().insert(HDR_BASE, val);
    }
    Ok(resp)
}

/// Store a snapshot's git pack (full or delta against `base`), streamed to disk
/// and indexed into the daemon's shared bare git store.
async fn put_snapshot(
    State(d): D,
    Path(id): Path<String>,
    Query(q): Query<SnapshotQuery>,
    body: Body,
) -> Res<StatusCode> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let path = d.snapshot_path(&id)?;
    let tmp = path.with_extension(format!("tmp{}", crate::api::now_ms()));
    let io = |e: std::io::Error| ApiErr {
        status: 500,
        code: "io",
        msg: format!("cannot store snapshot: {e}"),
    };
    let mut f = tokio::fs::File::create(&tmp).await.map_err(io)?;
    let mut stream = body.into_data_stream();
    let mut n: u64 = 0;
    let mut head = Vec::new();
    let res: Res<()> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ApiErr {
                status: 400,
                code: "bad_request",
                msg: format!("upload failed: {e}"),
            })?;
            n += chunk.len() as u64;
            if n > MAX_SNAPSHOT {
                return Err(ApiErr {
                    status: 413,
                    code: "too_large",
                    msg: format!("snapshots are limited to {} MB", MAX_SNAPSHOT >> 20),
                });
            }
            if head.len() < 4 {
                head.extend_from_slice(&chunk[..chunk.len().min(4)]);
            }
            f.write_all(&chunk).await.map_err(io)?;
        }
        if !head.starts_with(b"PACK") {
            return Err(ApiErr {
                status: 400,
                code: "bad_request",
                msg: "the body is not a git pack".into(),
            });
        }
        f.flush().await.map_err(io)?;
        drop(f);
        d.store_snapshot(&id, &tmp, q.base.as_deref(), q.scope.as_deref())
            .await
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res.map(|()| StatusCode::CREATED)
}

async fn hosts(State(d): D) -> Json<Vec<HostInfo>> {
    Json(d.hosts())
}

async fn drain(State(d): D, Path(name): Path<String>) -> Res<Json<HostInfo>> {
    Ok(Json(d.set_enabled(&name, false)?))
}

async fn enable(State(d): D, Path(name): Path<String>) -> Res<Json<HostInfo>> {
    Ok(Json(d.set_enabled(&name, true)?))
}

/// Bind, start the daemon and serve in the background. Returns the bound
/// address (useful with port 0) and the daemon.
pub async fn start(cfg: Config) -> Result<(SocketAddr, Arc<Daemon>)> {
    start_with(cfg, Err(NoStore::outside_systemd())).await
}

/// `start`, keeping `--secret` values in `store` (see `secretstore`).
pub async fn start_with(cfg: Config, store: Keeping) -> Result<(SocketAddr, Arc<Daemon>)> {
    let listen = cfg.listen;
    let d = Daemon::with_secret_store(cfg, store)?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen} (is another `lb serve` running?)"))?;
    let addr = listener.local_addr()?;
    d.start();
    let app = router(d.clone());
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("server stopped: {e}");
        }
    });
    Ok((addr, d))
}

/// How long a stopping daemon waits for running jobs to let go (their
/// sessions are closed and the jobs left running for the next daemon). Jobs
/// still in setup get all but the last 5 s of it to finish their setup.
/// Keep it under `TimeoutStopSec` (30 s) in deploy/loadbearer.service.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(25);

/// `lb serve`: run until SIGINT/SIGTERM, then save the state. A restart
/// (SIGTERM, unless systemd is stopping the unit) leaves the running jobs
/// running for the next daemon; a real stop (`systemctl stop`, Ctrl-C)
/// kills them and queues them again. A second signal exits at once.
pub async fn serve(cfg: Config) -> Result<()> {
    if cfg.hosts.is_empty() {
        anyhow::bail!("the config has no [[host]] entries");
    }
    let (addr, d) = start_with(cfg, SecretStore::from_systemd()).await?;
    tracing::info!("loadbearer listening on http://{addr}");
    let mut stop = stop_signals()?;
    let (how, why) = match stop.recv().await {
        Sig::Int => (Shutdown::Stop, "Ctrl-C".to_string()),
        Sig::Term => crate::stopkind::on_sigterm().await,
    };
    match how {
        Shutdown::Stop => {
            tracing::info!("stopping: {why}; running jobs are stopped and queued again")
        }
        Shutdown::Restart => tracing::info!("shutting down: {why}; running jobs keep running"),
    }
    tokio::select! {
        _ = d.shutdown_as(how, SHUTDOWN_GRACE) => {}
        _ = stop.recv() => d.flush(),
    }
    Ok(())
}

/// Which signal stopped the daemon.
enum Sig {
    /// SIGINT: Ctrl-C in a terminal.
    Int,
    /// SIGTERM: what systemd sends on stop and restart alike.
    Term,
}

/// Ctrl-C, and on Unix also SIGTERM.
struct StopSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
}

fn stop_signals() -> Result<StopSignals> {
    Ok(StopSignals {
        #[cfg(unix)]
        term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
    })
}

impl StopSignals {
    async fn recv(&mut self) -> Sig {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Sig::Int,
            _ = self.term.recv() => Sig::Term,
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            Sig::Int
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{local_host_header, token_eq};

    #[test]
    fn host_header_must_be_local_without_dns() {
        for ok in [
            None,
            Some("127.0.0.1:7878"),
            Some("127.0.0.1"),
            Some("localhost:7878"),
            Some("LocalHost"),
            Some("[::1]:7878"),
            Some("[::1]"),
            Some("100.64.1.2:7878"),
        ] {
            assert!(local_host_header(ok), "{ok:?}");
        }
        for bad in [
            Some("evil.example:7878"),
            Some("evil.example"),
            Some("localhost.evil.example:7878"),
            Some("127.0.0.1.nip.io:7878"),
            Some("[::1]x"),
            Some("[::1"),
            Some(""),
            Some("?"),
        ] {
            assert!(!local_host_header(bad), "{bad:?}");
        }
    }

    #[test]
    fn token_compare() {
        assert!(token_eq(b"abc", b"abc"));
        assert!(!token_eq(b"abc", b"abd"));
        assert!(!token_eq(b"ab", b"abc"));
    }
}
