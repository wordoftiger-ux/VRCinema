//! Client address and scheme behind optional proxies (port of `src/http/clientIp.ts`).

use axum::http::HeaderMap;

/// Which forwarding headers the configuration trusts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trust {
    pub cloudflare: bool,
    pub proxy: bool,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Adres IP widza: z nagłówka Cloudflare/proxy tylko wtedy, gdy włączono zaufanie w konfiguracji.
pub fn get_client_ip(headers: &HeaderMap, remote_address: &str, trust: Trust) -> String {
    if trust.cloudflare
        && let Some(cf) = header(headers, "cf-connecting-ip")
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return cf.to_string();
    }
    if trust.proxy
        && let Some(xff) = header(headers, "x-forwarded-for")
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return xff.to_string();
    }
    remote_address
        .strip_prefix("::ffff:")
        .unwrap_or(remote_address)
        .to_string()
}

/// The key a client address counts under in every per-address limit, vote and "mine": an IPv4
/// address as it is (also written IPv4-mapped), an IPv6 address as its /64 network (one home or
/// server line holds a whole /64, so a single person could otherwise use a fresh address for
/// every request). Anything that is not an address stays as it is.
pub fn limit_key(ip: &str) -> String {
    let bare = ip.trim().trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>().map(|a| a.to_canonical()) {
        Ok(std::net::IpAddr::V4(v4)) => v4.to_string(),
        Ok(std::net::IpAddr::V6(v6)) => {
            let bits = u128::from(v6) & !((1u128 << 64) - 1);
            std::net::Ipv6Addr::from(bits).to_string()
        }
        Err(_) => ip.to_string(),
    }
}

/// A wider cousin of [`limit_key`] for logins: an IPv6 client as its /48 network (one customer
/// gets a /48 or /56, so guessing from many /64s of it counts together), IPv4 as it is.
pub fn limit_key_48(ip: &str) -> String {
    let bare = ip.trim().trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>().map(|a| a.to_canonical()) {
        Ok(std::net::IpAddr::V6(v6)) => {
            let bits = u128::from(v6) & !((1u128 << 80) - 1);
            std::net::Ipv6Addr::from(bits).to_string()
        }
        _ => limit_key(ip),
    }
}

/// Czy żądanie przyszło przez HTTPS (bezpośrednio albo przez zaufane proxy/Cloudflare).
pub fn is_https(headers: &HeaderMap, encrypted: bool, trusted: bool) -> bool {
    if encrypted {
        return true;
    }
    trusted
        && header(headers, "x-forwarded-proto")
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            == Some("https")
}
