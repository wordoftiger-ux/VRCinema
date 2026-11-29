use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Host;

use super::*;
use crate::rules::TableHostResolver;

fn public(ip: IpAddr) -> bool {
    is_public_ip(ip)
}

fn host_of(authority: &str, default: Option<u16>) -> (Host, u16) {
    parse_authority(authority, default).unwrap()
}

#[test]
fn odd_numeric_forms_become_the_address_they_mean() {
    let loopback = Host::Ipv4(Ipv4Addr::LOCALHOST);
    for form in [
        "127.0.0.1:443",
        "2130706433:443",
        "0x7f.1:443",
        "127.1:443",
        "0177.0.0.1:443",
    ] {
        assert_eq!(host_of(form, None), (loopback.clone(), 443), "{form}");
    }
    assert_eq!(
        host_of("[::1]:8443", None).0,
        Host::<String>::Ipv6("::1".parse().unwrap())
    );
    assert_eq!(
        host_of("Example.COM", Some(80)),
        (Host::Domain("example.com".into()), 80)
    );
    assert_eq!(host_of("example.com:8080", Some(80)).1, 8080);
}

#[test]
fn malformed_targets_are_refused() {
    for bad in [
        "",
        "example.com",
        "user@example.com:443",
        "example.com:0",
        "example.com:99999",
        "example.com/x:443",
        "exa mple.com:443",
        "[::1:443",
        "::1:443",
        "1.2.3.999:443",
    ] {
        assert_eq!(parse_authority(bad, None), Err(Refusal::BadHost), "{bad:?}");
    }
}

#[tokio::test]
async fn only_public_addresses_pass() {
    let resolver = TableHostResolver::new(&[]);
    for literal in [
        "127.0.0.1:80",
        "10.1.2.3:80",
        "192.168.1.1:80",
        "172.16.0.1:80",
        "169.254.169.254:80",
        "100.64.0.1:80",
        "0.0.0.0:80",
        "[::1]:80",
        "[::]:80",
        "[fe80::1]:80",
        "[fd00::1]:80",
        "[::ffff:192.168.1.1]:80",
        "[::ffff:127.0.0.1]:80",
        "[64:ff9b::a00:1]:80",
        "2130706433:80",
    ] {
        let (host, port) = host_of(literal, None);
        assert_eq!(
            checked_addresses(&host, port, &resolver, &public).await,
            Err(Refusal::LocalAddress),
            "{literal}"
        );
    }
    for literal in [
        "8.8.8.8:443",
        "[2606:4700::1111]:443",
        "[::ffff:8.8.8.8]:443",
    ] {
        let (host, port) = host_of(literal, None);
        let found = checked_addresses(&host, port, &resolver, &public)
            .await
            .unwrap();
        assert_eq!(found.len(), 1, "{literal}");
        assert_eq!(found[0].port(), 443);
    }
    assert_eq!(resolver.lookups(), 0, "addresses are never looked up");
}

#[tokio::test]
async fn names_are_resolved_once_and_every_answer_must_be_public() {
    let resolver = TableHostResolver::new(&[
        ("cdn.example", &["93.184.216.34", "2606:2800:220:1::1"]),
        ("rebind.example", &["93.184.216.34", "192.168.1.20"]),
        ("inside.example", &["127.0.0.1"]),
    ])
    .timing_out("slow.example");
    let check = |name: &str| {
        let host = Host::Domain(name.to_string());
        let resolver = &resolver;
        async move { checked_addresses(&host, 443, resolver, &public).await }
    };
    let found = check("cdn.example").await.unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0], "93.184.216.34:443".parse().unwrap());
    assert_eq!(check("rebind.example").await, Err(Refusal::LocalAddress));
    assert_eq!(check("inside.example").await, Err(Refusal::LocalAddress));
    assert_eq!(check("missing.example").await, Err(Refusal::LookupFailed));
    assert_eq!(check("slow.example").await, Err(Refusal::LookupFailed));
    let before = resolver.lookups();
    for local in [
        "localhost",
        "x.localhost",
        "nas",
        "printer.lan",
        "tv.local",
        "LOCALHOST.",
    ] {
        assert_eq!(check(local).await, Err(Refusal::LocalAddress), "{local}");
    }
    assert_eq!(resolver.lookups(), before, "local names are not looked up");
}

/// A local server counting its connections; echoes what it gets.
async fn echo_server() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, accepted)
}

fn auth(proxy: &EgressProxy) -> String {
    let url = Url::parse(&proxy.url()).unwrap();
    let raw = format!("{}:{}", url.username(), url.password().unwrap());
    format!(
        "Proxy-Authorization: Basic {}\r\n",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

/// Sends `request` to the proxy and reads its answer head (and what follows, briefly).
async fn ask(proxy: &EgressProxy, request: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect(proxy.local_addr()).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    (s, String::from_utf8_lossy(&got).into_owned())
}

async fn guard(rows: &[(&str, &[&str])], allow: AddressPolicy) -> EgressProxy {
    EgressProxy::start_with_policy(Arc::new(TableHostResolver::new(rows)), allow, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn without_the_credentials_nothing_is_forwarded() {
    let (port, accepted) = echo_server().await;
    let proxy = guard(&[], Arc::new(|_| true)).await;
    let (_, answer) = ask(
        &proxy,
        &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 407"), "{answer}");
    assert!(answer.contains("Proxy-Authenticate: Basic"), "{answer}");
    let wrong = format!(
        "CONNECT 127.0.0.1:{port} HTTP/1.1\r\nProxy-Authorization: Basic {}\r\n\r\n",
        base64::engine::general_purpose::STANDARD.encode("vrcinema:guess")
    );
    let (_, answer) = ask(&proxy, &wrong).await;
    assert!(answer.starts_with("HTTP/1.1 407"), "{answer}");
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    assert!(proxy.url().starts_with("http://vrcinema:"));
}

#[tokio::test]
async fn a_tunnel_to_this_computer_is_refused() {
    let (port, accepted) = echo_server().await;
    let proxy = guard(
        &[("inside.example", &["127.0.0.1"])],
        Arc::new(is_public_ip),
    )
    .await;
    let a = auth(&proxy);
    for target in [
        format!("127.0.0.1:{port}"),
        format!("[::ffff:127.0.0.1]:{port}"),
        format!("2130706433:{port}"),
        format!("localhost:{port}"),
        format!("inside.example:{port}"),
    ] {
        let (_, answer) = ask(&proxy, &format!("CONNECT {target} HTTP/1.1\r\n{a}\r\n")).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{target}: {answer}");
    }
    let (_, answer) = ask(
        &proxy,
        &format!("GET http://inside.example:{port}/x HTTP/1.1\r\nHost: inside.example\r\n{a}\r\n"),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "never connected");
}

#[tokio::test]
async fn a_public_target_is_tunnelled_to_the_address_that_was_checked() {
    let (port, accepted) = echo_server().await;
    // The test's echo server stands for a public one.
    let proxy = guard(
        &[("media.example", &["127.0.0.1"])],
        Arc::new(|ip: IpAddr| ip.is_loopback()),
    )
    .await;
    let a = auth(&proxy);
    let (mut s, answer) = ask(
        &proxy,
        &format!("CONNECT media.example:{port} HTTP/1.1\r\n{a}\r\n"),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    s.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ping");
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_plain_http_request_is_forwarded_once_without_the_credentials() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !got.windows(4).any(|w| w == b"\r\n\r\n") || !got.ends_with(b"body") {
            let n = s.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        s.write_all(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        String::from_utf8_lossy(&got).into_owned()
    });
    let proxy = guard(
        &[("media.example", &["127.0.0.1"])],
        Arc::new(|ip: IpAddr| ip.is_loopback()),
    )
    .await;
    let a = auth(&proxy);
    let (mut s, answer) = ask(
        &proxy,
        &format!(
            "POST http://media.example:{port}/a/b?c=1 HTTP/1.1\r\nHost: media.example:{port}\r\n{a}Proxy-Connection: keep-alive\r\nContent-Length: 4\r\n\r\nbodyGET http://other/ HTTP/1.1\r\n\r\n"
        ),
    )
    .await;
    let seen = tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    assert!(seen.starts_with("POST /a/b?c=1 HTTP/1.1\r\n"), "{seen}");
    assert!(!seen.to_ascii_lowercase().contains("proxy-"), "{seen}");
    assert!(seen.contains("Connection: close\r\n"), "{seen}");
    assert!(
        seen.ends_with("\r\n\r\nbody"),
        "the next request stays out: {seen}"
    );
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(
        answer.contains("Connection: close\r\n") && !answer.contains("keep-alive"),
        "{answer}"
    );
    let mut rest = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_string(&mut rest)).await;
    assert!(answer.ends_with("ok") || rest == "ok", "{answer}{rest}");
}

#[tokio::test]
async fn https_in_absolute_form_and_garbage_are_not_forwarded() {
    let proxy = guard(&[], Arc::new(|_| true)).await;
    let a = auth(&proxy);
    let (_, answer) = ask(
        &proxy,
        &format!("GET https://x.example/ HTTP/1.1\r\n{a}\r\n"),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 501"), "{answer}");
    let (_, answer) = ask(&proxy, "nonsense\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
}

/// Checks with the real programs (`VRCINEMA_TEST_TOOLS`: the folder of ffmpeg, ffprobe and
/// yt-dlp; `VRCINEMA_TEST_MEDIA`: a small `.ts` file). Run one at a time, by name, with
/// `--ignored`.
mod real {
    use super::*;
    use std::path::PathBuf;

    fn tool(name: &str) -> PathBuf {
        PathBuf::from(std::env::var("VRCINEMA_TEST_TOOLS").expect("VRCINEMA_TEST_TOOLS")).join(name)
    }

    /// A one-route-table HTTP server on `ip` counting its requests: `route(path)` gives the
    /// whole answer.
    async fn http_server(
        ip: Ipv4Addr,
        route: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&hits);
        let route = Arc::new(route);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let route = Arc::clone(&route);
                tokio::spawn(async move {
                    let Ok(Some(head)) = read_head(&mut s).await else {
                        return;
                    };
                    let line = String::from_utf8_lossy(&head.lines[0]).to_string();
                    let path = line.split(' ').nth(1).unwrap_or("/").to_string();
                    let _ = s.write_all(&route(&path)).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        (port, hits)
    }

    fn answer(status: &str, extra: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// 127.0.0.2 stands for a public server; every other address keeps the real rule.
    async fn guard_with_fake_public() -> EgressProxy {
        let fake = Ipv4Addr::new(127, 0, 0, 2);
        EgressProxy::start_with_policy(
            Arc::new(TableHostResolver::new(&[("media.example", &["127.0.0.2"])])),
            Arc::new(move |ip: IpAddr| ip == IpAddr::V4(fake) || is_public_ip(ip)),
            None,
        )
        .await
        .unwrap()
    }

    async fn run(program: PathBuf, args: Vec<String>) -> (bool, String) {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&args).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
            .await
            .expect("finished within 60 s")
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn ffprobe_args(proxy: &EgressProxy, url: &str) -> Vec<String> {
        let input = crate::resolver::StreamInput {
            url: url.into(),
            headers: vec![],
            proxy: Some(proxy.url()),
        };
        let mut args: Vec<String> = ["-v", "error", "-show_entries", "format=duration"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.extend(
            crate::pipeline::ffmpeg_args::input_options(&input)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned()),
        );
        args.extend(["-i".to_string(), url.to_string()]);
        args
    }

    #[tokio::test]
    #[ignore]
    async fn real_ffprobe_follows_no_redirect_into_this_computer() {
        let media = std::fs::read(std::env::var("VRCINEMA_TEST_MEDIA").unwrap()).unwrap();
        let (inside, inside_hits) = http_server(Ipv4Addr::LOCALHOST, {
            let media = media.clone();
            move |_| answer("200 OK", "Content-Type: video/mp2t\r\n", &media)
        })
        .await;
        let (outside, outside_hits) = http_server(Ipv4Addr::new(127, 0, 0, 2), move |path| {
            if path == "/v.ts" {
                answer("200 OK", "Content-Type: video/mp2t\r\n", &media)
            } else {
                let to = format!("Location: http://127.0.0.1:{inside}/seg.ts\r\n");
                answer("302 Found", &to, b"")
            }
        })
        .await;
        let proxy = guard_with_fake_public().await;
        // The control: the same media from the "public" server plays through the guard.
        let (ok, text) = run(
            tool("ffprobe.exe"),
            ffprobe_args(&proxy, &format!("http://media.example:{outside}/v.ts")),
        )
        .await;
        assert!(ok && text.contains("duration="), "{text}");
        let (ok, text) = run(
            tool("ffprobe.exe"),
            ffprobe_args(&proxy, &format!("http://media.example:{outside}/redirect")),
        )
        .await;
        assert!(!ok, "{text}");
        assert!(outside_hits.load(Ordering::SeqCst) >= 2);
        assert_eq!(inside_hits.load(Ordering::SeqCst), 0, "{text}");
        eprintln!("refused: {text}");
    }

    #[tokio::test]
    #[ignore]
    async fn real_ytdlp_fetches_no_playlist_segment_from_this_computer() {
        let media = std::fs::read(std::env::var("VRCINEMA_TEST_MEDIA").unwrap()).unwrap();
        let (inside, inside_hits) = http_server(Ipv4Addr::LOCALHOST, move |_| {
            answer("200 OK", "Content-Type: video/mp2t\r\n", &media)
        })
        .await;
        let playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhttp://127.0.0.1:{inside}/seg.ts\n#EXT-X-ENDLIST\n"
        );
        let (outside, outside_hits) = http_server(Ipv4Addr::new(127, 0, 0, 2), move |_| {
            answer(
                "200 OK",
                "Content-Type: application/vnd.apple.mpegurl\r\n",
                playlist.as_bytes(),
            )
        })
        .await;
        let proxy = guard_with_fake_public().await;
        let out = tempfile::tempdir().unwrap();
        let mut args: Vec<String> = crate::resolver::ytdlp::SAFE_ARGS
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.extend([
            "--no-progress".into(),
            "--proxy".into(),
            proxy.url(),
            "-P".into(),
            out.path().to_string_lossy().into_owned(),
            "-o".into(),
            "v.%(ext)s".into(),
            "--".into(),
            format!("http://media.example:{outside}/list.m3u8"),
        ]);
        let (ok, text) = run(tool("yt-dlp.exe"), args).await;
        assert!(
            outside_hits.load(Ordering::SeqCst) >= 1,
            "the playlist was read: {text}"
        );
        assert_eq!(inside_hits.load(Ordering::SeqCst), 0, "{text}");
        assert!(!ok || !text.contains("100%"), "{text}");
        assert!(proxy.served() >= 2);
        eprintln!("yt-dlp ok={ok}: {text}");
    }

    #[tokio::test]
    #[ignore]
    async fn real_ffprobe_reads_a_public_https_file_through_the_guard() {
        let url = std::env::var("VRCINEMA_TEST_PUBLIC_URL").unwrap();
        let proxy = EgressProxy::start(Arc::new(crate::rules::SystemHostResolver), None)
            .await
            .unwrap();
        let (ok, text) = run(tool("ffprobe.exe"), ffprobe_args(&proxy, &url)).await;
        assert!(ok && text.contains("duration="), "{text}");
        assert!(proxy.served() >= 1, "went through the guard");
        eprintln!("public: {text}");
    }
}

/// The engine's own client of viewers' links (pixeldrain) goes through the guard as well.
#[tokio::test]
async fn the_engines_viewer_client_goes_through_the_guard() {
    use crate::resolver::pixeldrain::{HttpGet, ReqwestHttp};
    let (port, accepted) = echo_server().await;
    let proxy = guard(
        &[("inside.example", &["127.0.0.1"])],
        Arc::new(is_public_ip),
    )
    .await;
    let http = ReqwestHttp::with_proxy(Some(&proxy.url())).unwrap();
    let plain = http
        .get(&format!("http://inside.example:{port}/"), &[])
        .await
        .map(|r| r.status);
    assert_eq!(plain, Ok(403));
    // https: the tunnel is refused.
    assert!(
        http.get(&format!("https://inside.example:{port}/"), &[])
            .await
            .is_err()
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.served(), 2);
}
