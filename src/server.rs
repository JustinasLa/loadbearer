//! HTTP JSON API served by `lb serve`.

use crate::api::{
    ApiError, HDR_DONE, HDR_HOST, HDR_NEXT_OFFSET, HDR_STATE, JobSpec, MAX_WAIT_MS, WatchRequest,
    WatchResponse, WatchUpdate,
};
use crate::config::Config;
use crate::daemon::{ApiErr, Daemon};
use anyhow::{Context, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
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

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/jobs", post(submit).get(list_jobs))
        .route("/jobs/batch", post(submit_batch))
        .route("/watch", post(watch))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/log", get(get_log))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/hosts", get(hosts))
        .route("/hosts/{name}/drain", post(drain))
        .route("/hosts/{name}/enable", post(enable))
        .layer(middleware::from_fn_with_state(d.clone(), auth))
        .with_state(d)
}

/// Constant-time comparison so the token can't be guessed byte by byte.
fn token_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(State(d): D, req: Request, next: Next) -> Response {
    let Some(token) = d.cfg.token.as_deref().filter(|t| !t.is_empty()) else {
        return next.run(req).await;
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
    Json(serde_json::json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "hosts": d.cfg.hosts.len(),
    }))
}

async fn submit(State(d): D, Json(spec): Json<JobSpec>) -> Response {
    match d.submit(spec) {
        Ok(job) => (StatusCode::CREATED, Json(job)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn submit_batch(State(d): D, Json(specs): Json<Vec<JobSpec>>) -> Response {
    match d.submit_many(specs) {
        Ok(jobs) => (StatusCode::CREATED, Json(jobs)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn list_jobs(State(d): D) -> Response {
    Json(d.jobs()).into_response()
}

fn deadline(wait_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS))
}

#[derive(Deserialize)]
struct JobQuery {
    /// Wait this long for the job to finish before answering.
    #[serde(default)]
    wait_ms: u64,
}

async fn get_job(State(d): D, Path(id): Path<String>, Query(q): Query<JobQuery>) -> Response {
    let mut news = d.subscribe();
    let until = deadline(q.wait_ms);
    loop {
        news.borrow_and_update();
        match d.job(&id) {
            Ok(j) if j.state.is_done() || q.wait_ms == 0 => return Json(j).into_response(),
            Ok(j) => {
                if tokio::time::timeout_at(until, news.changed())
                    .await
                    .is_err()
                {
                    return Json(j).into_response();
                }
            }
            Err(e) => return e.into_response(),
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

async fn get_log(State(d): D, Path(id): Path<String>, Query(q): Query<LogQuery>) -> Response {
    let mut news = d.subscribe();
    let until = deadline(q.wait_ms);
    let read = loop {
        news.borrow_and_update();
        let fresh = match d.changed(&[(&id, q.offset)]) {
            Ok(c) => !c.is_empty(),
            Err(e) => return e.into_response(),
        };
        let read = match d.read_log(&id, q.offset) {
            Ok(r) => r,
            Err(e) => return e.into_response(),
        };
        let moved = q.state.as_deref().is_some_and(|s| s != read.state.as_str());
        if fresh || moved || q.wait_ms == 0 {
            break read;
        }
        if tokio::time::timeout_at(until, news.changed())
            .await
            .is_err()
        {
            break read;
        }
    };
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
    resp
}

async fn watch(State(d): D, Json(req): Json<WatchRequest>) -> Response {
    let mut news = d.subscribe();
    let until = deadline(req.wait_ms);
    let items: Vec<(&str, u64)> = req.jobs.iter().map(|j| (j.id.as_str(), j.offset)).collect();
    loop {
        news.borrow_and_update();
        let fresh = match d.changed(&items) {
            Ok(f) => f,
            Err(e) => return e.into_response(),
        };
        if !fresh.is_empty() {
            let mut updates = Vec::with_capacity(fresh.len());
            let mut bytes = 0;
            for i in fresh {
                let (id, offset) = items[i];
                let (read, job) = match d.read_log(id, offset).and_then(|r| Ok((r, d.job(id)?))) {
                    Ok(x) => x,
                    Err(e) => return e.into_response(),
                };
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
            return Json(WatchResponse { updates }).into_response();
        }
        if req.wait_ms == 0
            || tokio::time::timeout_at(until, news.changed())
                .await
                .is_err()
        {
            return Json(WatchResponse::default()).into_response();
        }
    }
}

async fn cancel(State(d): D, Path(id): Path<String>) -> Response {
    match d.cancel(&id) {
        Ok(j) => Json(j).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn hosts(State(d): D) -> Response {
    Json(d.hosts()).into_response()
}

async fn drain(State(d): D, Path(name): Path<String>) -> Response {
    match d.set_enabled(&name, false) {
        Ok(h) => Json(h).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn enable(State(d): D, Path(name): Path<String>) -> Response {
    match d.set_enabled(&name, true) {
        Ok(h) => Json(h).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Bind, start the daemon and serve in the background. Returns the bound
/// address (useful with port 0) and the daemon.
pub async fn start(cfg: Config) -> Result<(SocketAddr, Arc<Daemon>)> {
    let listen = cfg.listen;
    let d = Daemon::new(cfg)?;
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

/// `lb serve`: run until SIGINT/SIGTERM.
pub async fn serve(cfg: Config) -> Result<()> {
    if cfg.hosts.is_empty() {
        anyhow::bail!("the config has no [[host]] entries");
    }
    let (addr, d) = start(cfg).await?;
    tracing::info!("loadbearer listening on http://{addr}");
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutting down");
    d.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::token_eq;

    #[test]
    fn token_compare() {
        assert!(token_eq(b"abc", b"abc"));
        assert!(!token_eq(b"abc", b"abd"));
        assert!(!token_eq(b"ab", b"abc"));
    }
}
