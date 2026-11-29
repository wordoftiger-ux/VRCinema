//! The 2026-11-29 audit's network fixes: limit keys by /64, forwarding headers only from this
//! computer, the `Host` allowlist, the owner's writes only from the
//! program's pages, and the security headers.

use super::*;
use crate::http::client_ip::limit_key;

#[test]
fn an_ipv6_client_counts_as_its_64_and_a_mapped_ipv4_as_ipv4() {
    assert_eq!(
        limit_key("2001:db8:1:2:aaaa:bbbb:cccc:dddd"),
        "2001:db8:1:2::"
    );
    assert_eq!(
        limit_key("2001:db8:1:2::1"),
        limit_key("2001:db8:1:2:ffff::9")
    );
    assert_ne!(limit_key("2001:db8:1:2::1"), limit_key("2001:db8:1:3::1"));
    assert_eq!(limit_key("[2001:db8:1:2::1]"), "2001:db8:1:2::");
    assert_eq!(limit_key("::ffff:1.2.3.4"), "1.2.3.4");
    assert_eq!(limit_key("1.2.3.4"), "1.2.3.4");
    assert_eq!(limit_key("nie-adres"), "nie-adres");
    assert_eq!(
        crate::http::client_ip::limit_key_48("2001:db8:1:2:aaaa::1"),
        "2001:db8:1::"
    );
    assert_eq!(crate::http::client_ip::limit_key_48("1.2.3.4"), "1.2.3.4");
}

fn tunnel_config() -> HttpConfig {
    let mut cfg = config();
    cfg.trust_cloudflare = true;
    cfg
}

async fn login_from(h: &Harness, c: Call, password: &str) -> StatusCode {
    h.send(c.json(json!({ "password": password }))).await.status
}

#[tokio::test]
async fn login_failures_count_per_64_not_per_address() {
    let h = Harness::with_config(tunnel_config());
    let via = |v6: &str| call("POST", "/api/admin/login").header("cf-connecting-ip", v6);
    for n in 1..=5 {
        let ip = format!("2001:db8:1:2::{n}");
        assert_eq!(
            login_from(&h, via(&ip), "zle").await,
            StatusCode::UNAUTHORIZED
        );
    }
    // A sixth address of the same line is the same person.
    assert_eq!(
        login_from(&h, via("2001:db8:1:2:ffff::77"), "tajne").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        login_from(&h, via("2001:db8:9:9::1"), "tajne").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn forwarded_addresses_count_only_from_this_computer() {
    // Cloudflare's header from a device of the home network is not believed: its own address
    // counts, whatever it claims.
    let h = Harness::with_config(tunnel_config());
    for n in 1..=5 {
        let c = call("POST", "/api/admin/login")
            .ip("192.168.1.50")
            .header("cf-connecting-ip", &format!("9.9.9.{n}"));
        assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
    let c = call("POST", "/api/admin/login")
        .ip("192.168.1.50")
        .header("cf-connecting-ip", "9.9.9.99");
    assert_eq!(
        login_from(&h, c, "tajne").await,
        StatusCode::TOO_MANY_REQUESTS
    );

    // The same for `TRUST_PROXY`: `X-Forwarded-For` and `-Proto` only from this computer.
    let mut cfg = config();
    cfg.trust_proxy = true;
    let h = Harness::with_config(cfg);
    let res = h
        .send(
            call("POST", "/api/admin/login")
                .ip("192.168.1.50")
                .header("x-forwarded-proto", "https")
                .json(json!({ "password": "tajne" })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(!res.header("set-cookie").contains("Secure"));
    let res = h
        .send(
            call("POST", "/api/admin/login")
                .header("x-forwarded-proto", "https")
                .json(json!({ "password": "tajne" })),
        )
        .await;
    assert!(res.header("set-cookie").contains("Secure"));
}

/// `TRUSTED_PROXIES`: a reverse proxy in its own container (Docker) is believed too, any other
/// peer still is not.
#[tokio::test]
async fn forwarded_addresses_count_from_a_configured_proxy() {
    let mut cfg = config();
    cfg.trust_proxy = true;
    cfg.trusted_proxies = crate::config::parse_proxy_list("172.31.250.2, fd00:1::/64").unwrap();
    let h = Harness::with_config(cfg);
    // Five failures of one viewer through the proxy do not lock out another one.
    for _ in 0..5 {
        let c = call("POST", "/api/admin/login")
            .ip("172.31.250.2")
            .header("x-forwarded-for", "9.9.9.1");
        assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
    let res = h
        .send(
            call("POST", "/api/admin/login")
                .ip("172.31.250.2")
                .header("x-forwarded-for", "9.9.9.2")
                .header("x-forwarded-proto", "https")
                .json(json!({ "password": "tajne" })),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.header("set-cookie").contains("Secure"));
    // A network entry counts as well.
    let res = h
        .send(
            call("POST", "/api/admin/login")
                .ip("fd00:1::7")
                .header("x-forwarded-proto", "https")
                .json(json!({ "password": "tajne" })),
        )
        .await;
    assert!(res.header("set-cookie").contains("Secure"));
    // Another container of the network is not the proxy.
    let res = h
        .send(
            call("POST", "/api/admin/login")
                .ip("172.31.250.3")
                .header("x-forwarded-proto", "https")
                .json(json!({ "password": "tajne" })),
        )
        .await;
    assert!(!res.header("set-cookie").contains("Secure"));
}

#[test]
fn trusted_proxy_lists_parse() {
    use crate::config::{ProxyNet, parse_proxy_list};
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    let nets = parse_proxy_list("10.0.0.0/8;192.168.1.5 ::ffff:172.16.0.1").unwrap();
    assert_eq!(nets.len(), 3);
    assert!(nets[0].contains(ip("10.200.1.1")) && !nets[0].contains(ip("11.0.0.1")));
    assert!(nets[1].contains(ip("::ffff:192.168.1.5")));
    assert!(!nets[1].contains(ip("192.168.1.6")));
    assert!(nets[2].contains(ip("172.16.0.1")));
    assert!(
        ProxyNet::parse("0.0.0.0/0")
            .unwrap()
            .contains(ip("8.8.8.8"))
    );
    assert_eq!(parse_proxy_list("").unwrap(), vec![]);
    assert_eq!(parse_proxy_list("10.0.0.0/33"), Err("10.0.0.0/33".into()));
    assert_eq!(parse_proxy_list("1.2.3.4, caddy"), Err("caddy".into()));
}

/// Wrong passwords from `n` fresh addresses (10.0.n.1).
async fn fail_from_many(h: &Harness, n: u32) {
    for k in 0..n {
        let c = call("POST", "/api/admin/login").ip(&format!("10.0.{k}.1"));
        assert_eq!(login_from(h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn the_global_ceiling_blocks_a_new_address() {
    let h = Harness::new();
    fail_from_many(&h, 30).await;
    let c = call("POST", "/api/admin/login").ip("10.9.9.9");
    assert_eq!(
        login_from(&h, c, "tajne").await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn a_known_address_and_this_computer_log_in_while_the_ceiling_is_hit() {
    let h = Harness::new();
    // The owner logged in from home before.
    let c = call("POST", "/api/admin/login").ip("10.7.7.7");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
    fail_from_many(&h, 30).await;
    let c = call("POST", "/api/admin/login").ip("10.7.7.7");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
    // A wrong password of a known address does not use up the ceiling either.
    let c = call("POST", "/api/admin/login").ip("10.9.9.9");
    assert_eq!(
        login_from(&h, c, "tajne").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // This computer (no forwarding headers) is exempt too.
    let c = call("POST", "/api/admin/login").ip("127.0.0.1");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
}

#[tokio::test]
async fn an_ipv6_48_has_its_own_failure_limit() {
    let h = Harness::new();
    // Many /64s of one /48: each fails 3 times (below the /64 limit of 5) until the /48's 15.
    for k in 0..15u32 {
        let c = call("POST", "/api/admin/login").ip(&format!("2001:db8:1:{k}::1"));
        assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
    let c = call("POST", "/api/admin/login").ip("2001:db8:1:99::1");
    assert_eq!(
        login_from(&h, c, "zle").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another /48 is not affected.
    let c = call("POST", "/api/admin/login").ip("2001:db8:2:1::1");
    assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_right_password_takes_its_attempt_back() {
    let h = Harness::new();
    for _ in 0..10 {
        let c = call("POST", "/api/admin/login").ip("10.0.0.1");
        assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
    }
    for _ in 0..4 {
        let c = call("POST", "/api/admin/login").ip("10.0.0.1");
        assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
    let c = call("POST", "/api/admin/login").ip("10.0.0.1");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
}

#[tokio::test]
async fn a_host_of_another_site_is_refused() {
    let mut cfg = config();
    cfg.public_url = "https://tv.example.com".into();
    let h = Harness::with_state(cfg, |s| {
        s.live.extra_hosts.set(vec!["kanal.example.com".into()]);
        s.with_bound_port(8181)
    });
    for host in [
        "tv.example.com",
        "TV.example.com.",
        "kanal.example.com",
        "127.0.0.1:8181",
        "localhost:8181",
        "localhost",
        "[::1]:8181",
        "192.168.1.20:8181",
        "192.168.1.20:9000",
    ] {
        let res = h
            .send(get("/api/channels/main/state").header("host", host))
            .await;
        assert_eq!(res.status, StatusCode::OK, "{host}");
    }
    // A rebound name, and this computer on another port.
    for host in [
        "evil.example",
        "evil.example:8181",
        "localhost:9000",
        "127.0.0.1:9000",
    ] {
        let res = h
            .send(get("/api/channels/main/state").header("host", host))
            .await;
        assert_eq!(res.status, StatusCode::MISDIRECTED_REQUEST, "{host}");
        assert_eq!(res.json()["code"], "host_not_allowed");
        assert_eq!(res.header("x-frame-options"), "DENY");
    }
    // A server without a window and without a public address takes any name.
    let h = Harness::new();
    let res = h
        .send(get("/api/channels/main/state").header("host", "nas.lan"))
        .await;
    assert_eq!(res.status, StatusCode::OK);
}

#[tokio::test]
async fn every_answer_carries_the_security_headers() {
    let h = Harness::new();
    let cookie = h.login().await;
    for c in [
        get("/"),
        get("/admin"),
        get("/api/channels/main/state"),
        get("/static/app/theme.css"),
        get("/api/admin/library").cookie(&cookie),
        get("/nie-ma"),
    ] {
        let url = c.url.clone();
        let res = h.send(c).await;
        let csp = res.header("content-security-policy");
        for part in [
            "script-src 'self'",
            "object-src 'none'",
            "base-uri 'none'",
            "frame-ancestors 'none'",
            "img-src 'self' https: data: blob:",
        ] {
            assert!(csp.contains(part), "{url}: {csp}");
        }
        assert_eq!(res.header("x-frame-options"), "DENY", "{url}");
        assert_eq!(res.header("x-content-type-options"), "nosniff", "{url}");
        assert_eq!(res.header("referrer-policy"), "no-referrer", "{url}");
    }
    // The owner's data and a new session are never stored; public files may be.
    let admin = h.send(get("/api/admin/library").cookie(&cookie)).await;
    assert_eq!(admin.header("cache-control"), "no-store");
    let login = h
        .send(call("POST", "/api/admin/login").json(json!({"password": "tajne"})))
        .await;
    assert_eq!(login.header("cache-control"), "no-store");
    let css = h.send(get("/static/app/theme.css")).await;
    assert_eq!(css.header("cache-control"), "public, max-age=0");
}

#[tokio::test]
async fn the_owners_writes_come_only_from_the_programs_pages() {
    let h = Harness::new();
    let cookie = h.login().await;
    let skip = || call("POST", "/api/admin/channels/main/skip").cookie(&cookie);
    // A form of another page: no write header, no JSON.
    let res = h.send(skip().unmarked()).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(res.json()["code"], "cross_site_refused");
    let res = h.send(skip().unmarked().raw("text/plain", b"x")).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    // With the header from the page, or a JSON body: taken.
    assert_ne!(h.send(skip()).await.status, StatusCode::FORBIDDEN);
    assert_ne!(
        h.send(skip().unmarked().json(json!({}))).await.status,
        StatusCode::FORBIDDEN
    );
    // From a page of another origin: refused even with the header.
    let res = h
        .send(
            skip()
                .header("host", "127.0.0.1:8181")
                .header("origin", "http://127.0.0.1:9999"),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    let res = h
        .send(
            skip()
                .header("host", "127.0.0.1:8181")
                .header("origin", "http://127.0.0.1:8181"),
        )
        .await;
    assert_ne!(res.status, StatusCode::FORBIDDEN);
    // Reading and the viewers' own routes are not affected.
    let res = h
        .send(get("/api/admin/library").cookie(&cookie).unmarked())
        .await;
    assert_eq!(res.status, StatusCode::OK);
}

#[test]
fn a_trickle_of_bytes_loses_its_upload_place() {
    use crate::http::routes_uploads::{MIN_BYTES_PER_S, too_slow};
    use std::time::Duration;
    assert!(
        !too_slow(0, Duration::from_secs(59)),
        "a grace period first"
    );
    assert!(too_slow(1024, Duration::from_secs(61)));
    assert!(!too_slow(MIN_BYTES_PER_S * 70, Duration::from_secs(70)));
    assert!(too_slow(MIN_BYTES_PER_S * 70 - 1, Duration::from_secs(70)));
}

#[tokio::test]
async fn the_poster_route_serves_only_addresses_the_page_was_given() {
    let h = Harness::new();
    let res = h
        .send(call("GET", "/api/poster?u=https%3A%2F%2Fevil.example%2Fp.jpg").ip("10.0.0.5"))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = h
        .send(call("GET", "/api/poster?u=http%3A%2F%2F192.168.1.1%2Fp.jpg").ip("10.0.0.5"))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_known_address_is_exempt_from_the_48_limit_too() {
    let h = Harness::new();
    let c = call("POST", "/api/admin/login").ip("2001:db8:1:50::1");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
    for k in 0..15u32 {
        let c = call("POST", "/api/admin/login").ip(&format!("2001:db8:1:{k}::1"));
        assert_eq!(login_from(&h, c, "zle").await, StatusCode::UNAUTHORIZED);
    }
    let c = call("POST", "/api/admin/login").ip("2001:db8:1:99::1");
    assert_eq!(
        login_from(&h, c, "zle").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    let c = call("POST", "/api/admin/login").ip("2001:db8:1:50::1");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
}

#[tokio::test]
async fn the_window_can_end_the_pause_of_remote_logins() {
    let seen: Arc<Mutex<Option<AppState>>> = Arc::default();
    let slot = Arc::clone(&seen);
    let h = Harness::with_state(config(), move |s| {
        *slot.lock().unwrap() = Some(s.clone());
        s
    });
    let state = seen.lock().unwrap().clone().unwrap();
    assert!(!state.login_paused());
    fail_from_many(&h, 30).await;
    assert!(state.login_paused());
    let c = call("POST", "/api/admin/login").ip("10.9.9.9");
    assert_eq!(
        login_from(&h, c, "tajne").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    state.reset_login_ceiling();
    assert!(!state.login_paused());
    let c = call("POST", "/api/admin/login").ip("10.9.9.9");
    assert_eq!(login_from(&h, c, "tajne").await, StatusCode::OK);
}

/// A viewer's request waits a moment for one of the extractor places instead of being told
/// at once that the server is busy (a list of links may hold them briefly).
#[tokio::test]
async fn a_viewer_fetch_waits_for_a_free_place() {
    let mut captured = None;
    let _h = Harness::with_state(config(), |s| {
        captured = Some(s.clone());
        s
    });
    let state = captured.unwrap();
    let mut held = Vec::new();
    for _ in 0..crate::http::VIEWER_FETCHES {
        held.push(state.viewer_fetch_slot().await.unwrap());
    }
    let freed = held.pop().unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(freed);
    });
    assert!(state.viewer_fetch_slot().await.is_some());
}
