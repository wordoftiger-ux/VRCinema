//! What every request and answer goes through: the `Host` allowlist (DNS rebinding), the
//! cross-site check of the owner's writes (CSRF) and the browser security headers.

use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY, SET_COOKIE, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::{ApiError, AppState};

/// The header the interface sends with every write of the owner (`api.js`). A page of another
/// site cannot add it without the browser asking first (CORS), and this server never allows it.
pub(crate) const WRITE_HEADER: &str = "x-vrcinema";

/// The pages' policy: only this server's own scripts, styles and frames; pictures also from
/// web addresses (posters of the addons and sites); video from this server and the players'
/// buffers (`blob:`); the window's commands reach the shell at `ipc:` / `http://ipc.localhost`.
/// No page may be put in a frame.
pub(crate) const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
     style-src 'self'; img-src 'self' https: data: blob:; media-src 'self' blob:; \
     worker-src 'self' blob:; connect-src 'self' ipc: http://ipc.localhost; font-src 'self'; \
     frame-src 'none'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; \
     form-action 'self'";

/// The host name (lower case, no port, no brackets, no trailing dot) of an address given as a
/// URL (`https://kanal.example.com/x`) or as a bare `host[:port]`; `None` when there is none.
pub fn host_of(address: &str) -> Option<String> {
    let address = address.trim();
    if address.is_empty() {
        return None;
    }
    let authority = match address.split_once("://") {
        Some((_, rest)) => rest,
        None => address,
    };
    let authority = authority
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    let (name, _) = split_host_port(authority);
    (!name.is_empty()).then_some(name)
}

/// `host[:port]` (also `[v6]:port`) as the lower-case name without brackets or a trailing dot,
/// and the port when one is given.
fn split_host_port(authority: &str) -> (String, Option<&str>) {
    let (name, port) = if let Some(rest) = authority.strip_prefix('[') {
        match rest.split_once(']') {
            Some((name, after)) => (name, after.strip_prefix(':')),
            None => (rest, None),
        }
    } else if authority.matches(':').count() > 1 {
        // A bare IPv6 address without brackets (not valid in a `Host`, but no port either).
        (authority, None)
    } else {
        match authority.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (authority, None),
        }
    };
    (name.trim_end_matches('.').to_ascii_lowercase(), port)
}

impl AppState {
    /// A request's `Host` names this server: none at all (not a browser's), an IP address (a
    /// page opened by address cannot be rebound to this one), `localhost`, or the public
    /// address's host, the permanent link's or the manual address's
    /// ([`crate::live::LiveSettings::extra_hosts`]). A loopback address or `localhost` with a
    /// port must name this server's port. A server without a window and without a public
    /// address has no list to check against and takes any name (`.env` mode behind a proxy).
    pub(crate) fn host_allowed(&self, host: Option<&str>) -> bool {
        let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
            return true;
        };
        let (name, port) = split_host_port(host);
        let port_ok = || match (port, self.bound_port) {
            (Some(p), Some(bound)) => p.parse::<u16>().is_ok_and(|p| p == bound),
            _ => true,
        };
        if let Ok(ip) = name.parse::<std::net::IpAddr>() {
            return !ip.to_canonical().is_loopback() || port_ok();
        }
        if name == "localhost" {
            return port_ok();
        }
        let public = host_of(&self.live.public_url.get());
        let extra = self.live.extra_hosts.get();
        if public.as_deref() == Some(name.as_str()) || extra.contains(&name) {
            return true;
        }
        self.desktop.is_none() && public.is_none() && extra.is_empty()
    }
}

/// The owner's routes that change something: a write (not `GET`/`HEAD`/`OPTIONS`) under
/// `/api/admin/` or `/api/desktop/`.
fn owner_write(method: &Method, path: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && (path.starts_with("/api/admin/") || path.starts_with("/api/desktop/"))
}

/// A write of the owner may come only from this server's own pages (or `vrcinema ctl`): it
/// carries [`WRITE_HEADER`], a JSON body or an `Authorization` header — none of which a form or
/// a plain cross-site request of another page can send — and, when the browser names the page
/// it comes from (`Origin`), that page is on this host.
fn write_allowed(headers: &HeaderMap) -> bool {
    let has = |name| headers.contains_key(name);
    let json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|c| c == "application/json" || c.starts_with("application/json;"));
    let marked = has(WRITE_HEADER) || json || has("authorization");
    let same_origin = match headers.get(ORIGIN) {
        None => true,
        Some(origin) => {
            let origin = origin.to_str().ok().and_then(host_and_port_of_origin);
            let host = headers
                .get(HOST)
                .and_then(|v| v.to_str().ok())
                .map(normal_authority);
            origin.is_some() && origin == host
        }
    };
    marked && same_origin
}

/// `scheme://host[:port]` as `host:port` (the scheme's port when none is given); `None` for
/// `null` and anything that is not an origin.
fn host_and_port_of_origin(origin: &str) -> Option<String> {
    let (scheme, authority) = origin.trim().split_once("://")?;
    let default = match scheme.to_ascii_lowercase().as_str() {
        "http" => "80",
        "https" => "443",
        _ => return None,
    };
    let (name, port) = split_host_port(authority);
    // Through the tunnel the page is `https` while cloudflared asks this server in plain
    // `http` with the public name: the host decides, a default port is left out.
    let port = port.filter(|p| *p != default && *p != "80" && *p != "443");
    Some(match port {
        Some(p) => format!("{name}:{p}"),
        None => name,
    })
}

/// A `Host` the way [`host_and_port_of_origin`] writes it.
fn normal_authority(host: &str) -> String {
    let (name, port) = split_host_port(host.trim());
    match port.filter(|p| *p != "80" && *p != "443") {
        Some(p) => format!("{name}:{p}"),
        None => name,
    }
}

/// The paths whose answers are never stored by a browser or a proxy (sessions, the owner's
/// data).
fn private_path(path: &str) -> bool {
    path.starts_with("/api/admin/")
        || path.starts_with("/api/desktop/")
        || path == "/desktop-login"
        || path == "/admin"
        || path == "/wizard"
}

/// The outer layer of the router: refuses another site's `Host` (421) and a cross-site write of
/// the owner (403), then puts the security headers on every answer.
pub(super) async fn guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let path = req.uri().path().to_string();
    let mut res = if !state.host_allowed(host.as_deref()) {
        ApiError::coded(StatusCode::MISDIRECTED_REQUEST, "host_not_allowed", &[]).into_response()
    } else if owner_write(req.method(), &path) && !write_allowed(req.headers()) {
        ApiError::coded(StatusCode::FORBIDDEN, "cross_site_refused", &[]).into_response()
    } else {
        next.run(req).await
    };
    let headers = res.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    // A cached private answer may stay (a film's picture: `private, max-age`); anything else
    // of the owner, and any answer that sets a session, is not stored.
    let cached_privately = headers
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("private") || v.contains("no-store"));
    if (private_path(&path) || headers.contains_key(SET_COOKIE)) && !cached_privately {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_takes_urls_and_bare_names() {
        assert_eq!(
            host_of("https://Kanal.Example.com/x?y").as_deref(),
            Some("kanal.example.com")
        );
        assert_eq!(
            host_of("kanal.example.com").as_deref(),
            Some("kanal.example.com")
        );
        assert_eq!(host_of("http://a.b:8080").as_deref(), Some("a.b"));
        assert_eq!(host_of("http://u:p@a.b/").as_deref(), Some("a.b"));
        assert_eq!(host_of("http://[::1]:5/").as_deref(), Some("::1"));
        assert_eq!(host_of("  "), None);
    }

    #[test]
    fn origins_compare_by_host_and_port() {
        assert_eq!(
            host_and_port_of_origin("https://x.trycloudflare.com").as_deref(),
            Some("x.trycloudflare.com")
        );
        assert_eq!(
            normal_authority("x.trycloudflare.com"),
            "x.trycloudflare.com"
        );
        assert_eq!(
            host_and_port_of_origin("http://127.0.0.1:8181").as_deref(),
            Some("127.0.0.1:8181")
        );
        assert_eq!(normal_authority("127.0.0.1:8181"), "127.0.0.1:8181");
        assert_eq!(host_and_port_of_origin("null"), None);
        assert_eq!(host_and_port_of_origin("file:///x"), None);
    }

    #[test]
    fn only_marked_same_origin_writes_pass() {
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, HeaderValue::from_str(v).unwrap());
            }
            h
        };
        let host = ("host", "127.0.0.1:8181");
        assert!(!write_allowed(&headers(&[host])));
        assert!(!write_allowed(&headers(&[
            host,
            ("content-type", "text/plain")
        ])));
        assert!(write_allowed(&headers(&[host, ("x-vrcinema", "1")])));
        assert!(write_allowed(&headers(&[
            host,
            ("content-type", "application/json; charset=utf-8")
        ])));
        assert!(write_allowed(&headers(&[
            host,
            ("authorization", "Bearer t")
        ])));
        assert!(write_allowed(&headers(&[
            host,
            ("x-vrcinema", "1"),
            ("origin", "http://127.0.0.1:8181")
        ])));
        for origin in ["http://127.0.0.1:9999", "https://evil.example", "null"] {
            assert!(
                !write_allowed(&headers(&[host, ("x-vrcinema", "1"), ("origin", origin)])),
                "{origin}"
            );
        }
        assert!(owner_write(&Method::POST, "/api/admin/skip"));
        assert!(owner_write(&Method::DELETE, "/api/desktop/x"));
        assert!(!owner_write(&Method::GET, "/api/admin/library"));
        assert!(!owner_write(&Method::POST, "/api/channels/main/requests"));
    }
}
