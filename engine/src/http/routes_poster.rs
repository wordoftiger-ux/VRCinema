//! The pictures of the request page: `GET /api/poster?u=<address>`. A viewer's browser never
//! talks to an addon's picture host (that host would learn the viewer's address): the engine
//! fetches the picture itself and serves it. Only an address the page has been given
//! ([`PosterProxy::allow`]) is served; the fetch goes to the address the egress guard's check
//! accepted (public ones only), follows no redirect, takes images only (no SVG), at most
//! [`MAX_BYTES`], keeps them for [`KEEP`], and is limited per client address.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;

use super::{ApiError, AppState, Ctx};
use crate::egress::{checked_addresses, parse_authority};
use crate::rules::{RateLimiter, is_public_ip, system_clock};

/// The biggest picture served.
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// How long a fetched picture is kept.
const KEEP: Duration = Duration::from_secs(10 * 60);
/// Pictures kept at once.
const MAX_CACHED: usize = 48;
/// Bytes of all kept pictures together (the oldest go first).
const MAX_CACHED_BYTES: usize = 16 * 1024 * 1024;
/// Addresses remembered as served to viewers.
const MAX_ALLOWED: usize = 2048;
/// Fetches running at once.
const PARALLEL: usize = 4;
/// How long a fetch waits for one of those when they are all busy.
const SLOT_WAIT: Duration = Duration::from_secs(10);
/// Fetches that may wait at once (more are refused as busy).
const MAX_WAITING: usize = 32;
/// One fetch (connect to last byte).
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Pictures one address may ask for per minute.
const PER_MINUTE: u32 = 120;

struct Picture {
    kind: &'static str,
    bytes: Bytes,
    at: Instant,
}

/// The picture proxy of one server.
pub struct PosterProxy {
    allowed: Mutex<(HashSet<String>, VecDeque<String>)>,
    cache: Mutex<HashMap<String, Picture>>,
    work: tokio::sync::Semaphore,
    waiting: std::sync::atomic::AtomicUsize,
    limiter: Mutex<RateLimiter>,
}

impl Default for PosterProxy {
    fn default() -> Self {
        Self {
            allowed: Mutex::default(),
            cache: Mutex::default(),
            work: tokio::sync::Semaphore::new(PARALLEL),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            limiter: Mutex::new(RateLimiter::new(
                PER_MINUTE,
                Duration::from_secs(60),
                system_clock(),
            )),
        }
    }
}

impl PosterProxy {
    /// One of the [`PARALLEL`] fetch slots: when all are busy the fetch waits in a short queue
    /// (at most [`MAX_WAITING`], up to `wait`); `None`: still busy.
    async fn slot(&self, wait: Duration) -> Option<tokio::sync::SemaphorePermit<'_>> {
        use std::sync::atomic::Ordering;
        if let Ok(slot) = self.work.try_acquire() {
            return Some(slot);
        }
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITING {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let slot = tokio::time::timeout(wait, self.work.acquire()).await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        slot.ok()?.ok()
    }

    /// The page address of `url` (which the page may now ask for).
    pub fn allow(&self, url: &str) -> String {
        let mut guard = self.allowed.lock().unwrap_or_else(PoisonError::into_inner);
        let (set, order) = &mut *guard;
        if set.insert(url.to_string()) {
            order.push_back(url.to_string());
            while order.len() > MAX_ALLOWED {
                if let Some(old) = order.pop_front() {
                    set.remove(&old);
                }
            }
        }
        format!("/api/poster?u={}", percent_encode(url))
    }

    fn is_allowed(&self, url: &str) -> bool {
        self.allowed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .contains(url)
    }

    fn cached(&self, url: &str) -> Option<(&'static str, Bytes)> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .get(url)
            .filter(|p| p.at.elapsed() < KEEP)
            .map(|p| (p.kind, p.bytes.clone()))
    }

    fn keep(&self, url: &str, kind: &'static str, bytes: Bytes) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, p| p.at.elapsed() < KEEP);
        let total = |c: &HashMap<String, Picture>| c.values().map(|p| p.bytes.len()).sum::<usize>();
        while !cache.is_empty()
            && (cache.len() >= MAX_CACHED || total(&cache) + bytes.len() > MAX_CACHED_BYTES)
        {
            let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, p)| p.at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.remove(&oldest);
        }
        cache.insert(
            url.to_string(),
            Picture {
                kind,
                bytes,
                at: Instant::now(),
            },
        );
    }
}

/// Percent-encodes everything but unreserved characters.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The kind a picture may be served as (no SVG: it can carry script).
fn picture_kind(content_type: &str) -> Option<&'static str> {
    let main = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match main.as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        "image/avif" => Some("image/avif"),
        _ => None,
    }
}

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/api/poster", get(poster))
}

#[derive(Deserialize)]
struct PosterQuery {
    u: String,
}

fn refuse(status: StatusCode, code: &'static str) -> Response {
    ApiError::coded(status, code, &[]).into_response()
}

async fn poster(State(state): State<AppState>, ctx: Ctx, Query(q): Query<PosterQuery>) -> Response {
    let proxy = &state.posters;
    let allowed = proxy
        .limiter
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .hit(&ctx.ip);
    if !allowed {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "too_many_requests");
    }
    if !proxy.is_allowed(&q.u) || !crate::db::is_public_thumbnail(&q.u) {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    }
    let found = match proxy.cached(&q.u) {
        Some(hit) => Some(hit),
        None => {
            let Some(_slot) = proxy.slot(SLOT_WAIT).await else {
                return refuse(StatusCode::SERVICE_UNAVAILABLE, "server_busy");
            };
            // A fetch it waited behind may have brought the same picture.
            match proxy.cached(&q.u) {
                Some(hit) => Some(hit),
                None => {
                    let fetched = fetch(&state, &q.u).await;
                    if let Some((kind, bytes)) = &fetched {
                        proxy.keep(&q.u, kind, bytes.clone());
                    }
                    fetched
                }
            }
        }
    };
    let Some((kind, bytes)) = found else {
        return refuse(StatusCode::NOT_FOUND, "not_found");
    };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        bytes,
    )
        .into_response()
}

/// Fetches `url` from the address the egress check accepted.
async fn fetch(state: &AppState, url: &str) -> Option<(&'static str, Bytes)> {
    let parsed = url::Url::parse(url).ok()?;
    let host_text = parsed.host_str()?.to_string();
    let port = parsed.port_or_known_default()?;
    let (host, port) = parse_authority(&format!("{host_text}:{port}"), None).ok()?;
    let addrs = checked_addresses(&host, port, &*state.host_resolver, &|ip| is_public_ip(ip))
        .await
        .ok()?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(FETCH_TIMEOUT)
        .resolve_to_addrs(&host_text, &addrs)
        .build()
        .ok()?;
    let mut resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let kind = picture_kind(resp.headers().get(header::CONTENT_TYPE)?.to_str().ok()?)?;
    if resp.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return None;
    }
    Some((kind, Bytes::from(bytes)))
}

/// The page address of a picture a viewer may see: a picture of a big video site's own
/// servers is loaded by the browser as before, any other (an addon's) goes through the proxy.
pub(crate) fn viewer_picture(state: &AppState, url: String) -> String {
    if crate::db::is_known_site_picture(&url) {
        url
    } else {
        state.posters.allow(&url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn poster_fetches_beyond_the_limit_wait_for_a_slot() {
        let p = PosterProxy::default();
        let busy: Vec<_> = (0..PARALLEL)
            .map(|_| p.work.try_acquire().unwrap())
            .collect();
        // All busy: it waits, then gives up.
        assert!(p.slot(Duration::from_millis(30)).await.is_none());
        assert_eq!(p.waiting.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A slot freed while it waits is taken.
        let (got, ()) = tokio::join!(p.slot(Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(busy);
        });
        assert!(got.is_some());
        // The queue is short: past MAX_WAITING it is busy at once.
        let _all: Vec<_> = (0..PARALLEL - 1)
            .map(|_| p.work.try_acquire().unwrap())
            .collect();
        p.waiting
            .store(MAX_WAITING, std::sync::atomic::Ordering::SeqCst);
        let started = Instant::now();
        assert!(p.slot(Duration::from_secs(5)).await.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn only_raster_images_are_served() {
        assert_eq!(picture_kind("image/JPEG; charset=x"), Some("image/jpeg"));
        assert_eq!(picture_kind("image/svg+xml"), None);
        assert_eq!(picture_kind("text/html"), None);
    }

    #[test]
    fn the_page_address_encodes_the_picture_address() {
        let p = PosterProxy::default();
        let page = p.allow("https://a.example/p.jpg?x=1&y=2");
        assert_eq!(
            page,
            "/api/poster?u=https%3A%2F%2Fa.example%2Fp.jpg%3Fx%3D1%26y%3D2"
        );
        assert!(p.is_allowed("https://a.example/p.jpg?x=1&y=2"));
        assert!(!p.is_allowed("https://b.example/p.jpg"));
    }

    #[test]
    fn the_cache_keeps_at_most_its_byte_budget() {
        let p = PosterProxy::default();
        let picture = Bytes::from(vec![0u8; MAX_BYTES]);
        for n in 0..12 {
            p.keep(
                &format!("https://a.example/{n}.jpg"),
                "image/jpeg",
                picture.clone(),
            );
        }
        let kept = p.cache.lock().unwrap();
        assert!(kept.values().map(|p| p.bytes.len()).sum::<usize>() <= MAX_CACHED_BYTES);
        assert!(
            kept.contains_key("https://a.example/11.jpg"),
            "the newest stays"
        );
        assert!(
            !kept.contains_key("https://a.example/0.jpg"),
            "the oldest went first"
        );
    }
}
