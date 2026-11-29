//! The egress guard: a forward proxy on loopback that every program fetching a viewer's link
//! goes through (yt-dlp `--proxy`, ffmpeg/ffprobe `-http_proxy`, the pixeldrain client). It
//! resolves each name itself, refuses a target when any of its addresses is not public (the
//! owner's network, this computer) and connects to exactly the address it checked: redirects,
//! HLS/DASH segments and a name that changes its answer (DNS rebinding) all pass this check on
//! every new connection.
//!
//! - `CONNECT host:port` (https) opens a tunnel; absolute-form `GET http://host/…` (plain http)
//!   is forwarded once with `Connection: close` (no keep-alive). Bodies are streamed.
//! - Only our children may use it: every request carries the per-run credentials of
//!   [`EgressProxy::url`] (`Proxy-Authorization: Basic`); anything else gets 407.
//! - Any port of a public address is allowed (media servers use 8080, 8443 and the like; the
//!   address, not the port, is what keeps the owner's network out).
//! - At most [`MAX_TUNNELS`] connections at a time; refusals go to the owner's log only.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use url::{Host, Url};

use crate::i18n::Msg;
use crate::pipeline::clip_factory::SharedLogFn;
use crate::rules::{HostResolver, is_local_name, is_public_ip};

/// Connections served at the same time; one more gets 503.
pub const MAX_TUNNELS: usize = 64;
/// The request head must arrive within this time.
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
/// Connecting to one address of the target.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection with no byte in either direction for this long is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest request or response head.
const MAX_HEAD: usize = 32 * 1024;
/// The user name of the credentials (the password is random per run).
const USER: &str = "vrcinema";
/// A refused host is logged once in this time.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Which addresses may be reached: [`is_public_ip`], except in tests.
pub type AddressPolicy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Why a request was not forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a request this proxy understands (or a malformed one).
    BadRequest,
    /// No or wrong credentials.
    Unauthorized,
    /// A host that cannot be a public server (bad form, port 0).
    BadHost,
    /// A local name (`localhost`, `nas`, `*.lan`) or an address that is not public.
    LocalAddress,
    /// The name did not resolve (or not in time).
    LookupFailed,
    /// Every checked address refused the connection.
    Unreachable,
    /// Too many connections already.
    Busy,
    /// A feature this proxy does not forward (chunked request bodies, https in absolute form).
    Unsupported,
}

impl Refusal {
    fn status(self) -> &'static str {
        match self {
            Self::BadRequest => "400 Bad Request",
            Self::Unauthorized => "407 Proxy Authentication Required",
            Self::BadHost | Self::LocalAddress => "403 Forbidden",
            Self::LookupFailed | Self::Unreachable => "502 Bad Gateway",
            Self::Busy => "503 Service Unavailable",
            Self::Unsupported => "501 Not Implemented",
        }
    }

    /// The `errors.*` code of the owner's log line.
    fn code(self) -> &'static str {
        match self {
            Self::LocalAddress => "local_address",
            Self::LookupFailed => "lookup_failed",
            _ => "bad_address",
        }
    }

    /// Whether the owner's log hears of it (the checks this proxy exists for).
    fn logged(self) -> bool {
        matches!(
            self,
            Self::LocalAddress | Self::LookupFailed | Self::BadHost
        )
    }
}

/// Host and port of a target, from `host:port` (CONNECT) or the authority of an `http://`
/// address (`default_port` 80). The host is parsed by the URL standard: odd IPv4 forms
/// (`2130706433`, `0x7f.1`, `127.1`) become the address they mean, and that address is what is
/// checked and dialled.
pub fn parse_authority(authority: &str, default_port: Option<u16>) -> Result<(Host, u16), Refusal> {
    if authority.is_empty()
        || authority.chars().any(|c| {
            matches!(c, '@' | '/' | '\\' | '?' | '#') || c.is_whitespace() || c.is_control()
        })
    {
        return Err(Refusal::BadHost);
    }
    // CONNECT names its port.
    let explicit = authority.rsplit_once(':').is_some_and(|(host, port)| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && (!host.contains(':') || host.ends_with(']'))
    });
    if default_port.is_none() && !explicit {
        return Err(Refusal::BadHost);
    }
    let url = Url::parse(&format!("http://{authority}/")).map_err(|_| Refusal::BadHost)?;
    let host = url.host().ok_or(Refusal::BadHost)?.to_owned();
    let port = if explicit {
        url.port_or_known_default()
    } else {
        default_port
    }
    .ok_or(Refusal::BadHost)?;
    if port == 0 {
        return Err(Refusal::BadHost);
    }
    Ok((host, port))
}

/// The addresses a target may be dialled at: the host's own (an address) or the ones its name
/// resolves to, each passing `allow`. One that does not is enough to refuse the whole name
/// (a name answering both a public and a private address is not trusted).
pub async fn checked_addresses(
    host: &Host,
    port: u16,
    resolver: &dyn HostResolver,
    allow: &(dyn Fn(IpAddr) -> bool + Send + Sync),
) -> Result<Vec<SocketAddr>, Refusal> {
    let ips = match host {
        Host::Ipv4(ip) => vec![IpAddr::V4(*ip)],
        Host::Ipv6(ip) => vec![IpAddr::V6(*ip)],
        Host::Domain(name) => {
            if is_local_name(name) {
                return Err(Refusal::LocalAddress);
            }
            resolver
                .lookup(name)
                .await
                .map_err(|_| Refusal::LookupFailed)?
        }
    };
    if ips.is_empty() {
        return Err(Refusal::LookupFailed);
    }
    if ips.iter().any(|ip| !allow(*ip)) {
        return Err(Refusal::LocalAddress);
    }
    Ok(ips
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect())
}

/// The running proxy; stops when dropped.
pub struct EgressProxy {
    addr: SocketAddr,
    password: String,
    task: tokio::task::JoinHandle<()>,
    shared: Arc<Shared>,
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Shared {
    resolver: Arc<dyn HostResolver>,
    allow: AddressPolicy,
    /// `Basic <base64(user:password)>`'s token.
    token: String,
    slots: Arc<Semaphore>,
    served: std::sync::atomic::AtomicUsize,
    log: Option<SharedLogFn>,
    /// Recently logged refusals (host, when).
    logged: Mutex<VecDeque<(String, Instant)>>,
}

impl EgressProxy {
    /// Starts the proxy on a random loopback port, refusing every address that is not public.
    pub async fn start(
        resolver: Arc<dyn HostResolver>,
        log: Option<SharedLogFn>,
    ) -> io::Result<Self> {
        Self::start_with_policy(resolver, Arc::new(is_public_ip), log).await
    }

    /// [`Self::start`] with another address policy (tests).
    pub async fn start_with_policy(
        resolver: Arc<dyn HostResolver>,
        allow: AddressPolicy,
        log: Option<SharedLogFn>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("system random number generator");
        let password: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{password}"));
        let shared = Arc::new(Shared {
            resolver,
            allow,
            token,
            slots: Arc::new(Semaphore::new(MAX_TUNNELS)),
            served: std::sync::atomic::AtomicUsize::new(0),
            log,
            logged: Mutex::new(VecDeque::new()),
        });
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            addr,
            password,
            task,
            shared,
        })
    }

    /// The proxy address with its credentials, for `--proxy` / `-http_proxy` / reqwest.
    pub fn url(&self) -> String {
        format!("http://{USER}:{}@{}", self.password, self.addr)
    }

    /// Connections served so far (tests and diagnostics).
    pub fn served(&self) -> usize {
        self.shared.served.load(Ordering::Relaxed)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let Ok((client, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let Ok(_slot) = Arc::clone(&shared.slots).try_acquire_owned() else {
                let mut client = client;
                let _ = refuse(&mut client, Refusal::Busy).await;
                return;
            };
            shared.served.fetch_add(1, Ordering::Relaxed);
            let _ = serve(client, &shared).await;
        });
    }
}

/// The answer to a refused request; the connection then closes.
async fn refuse(client: &mut TcpStream, why: Refusal) -> io::Result<()> {
    let auth = if why == Refusal::Unauthorized {
        "Proxy-Authenticate: Basic realm=\"vrcinema\"\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {}\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n",
        why.status()
    );
    client.write_all(head.as_bytes()).await?;
    let _ = client.shutdown().await;
    Ok(())
}

/// A request or response head: its lines (without the line breaks) and what came after it.
struct Head {
    lines: Vec<Vec<u8>>,
    rest: Vec<u8>,
}

impl Head {
    fn header<'a>(&'a self, name: &'a str) -> impl Iterator<Item = String> + 'a {
        self.lines.iter().skip(1).filter_map(move |line| {
            let (k, v) = split_header(line)?;
            k.eq_ignore_ascii_case(name)
                .then(|| String::from_utf8_lossy(v).trim().to_string())
        })
    }
}

fn split_header(line: &[u8]) -> Option<(&str, &[u8])> {
    let colon = line.iter().position(|&b| b == b':')?;
    let name = std::str::from_utf8(&line[..colon]).ok()?.trim();
    Some((name, &line[colon + 1..]))
}

/// Reads up to the empty line that ends a head.
async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Head>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            buf.truncate(end);
            let lines = buf
                .split(|&b| b == b'\n')
                .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
                .collect();
            return Ok(Some(Head { lines, rest }));
        }
        if buf.len() > MAX_HEAD {
            return Ok(None);
        }
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn authorized(head: &Head, token: &str) -> bool {
    head.header("proxy-authorization").any(|v| {
        v.split_once(' ').is_some_and(|(scheme, given)| {
            scheme.eq_ignore_ascii_case("basic")
                && crate::nick_pin::constant_time_eq(given.trim(), token)
        })
    })
}

async fn serve(mut client: TcpStream, shared: &Shared) -> io::Result<()> {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return refuse(&mut client, Refusal::BadRequest).await,
        _ => return Ok(()),
    };
    let request_line = String::from_utf8_lossy(&head.lines[0]).to_string();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return refuse(&mut client, Refusal::BadRequest).await;
    };
    if !version.starts_with("HTTP/1.")
        || method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return refuse(&mut client, Refusal::BadRequest).await;
    }
    if !authorized(&head, &shared.token) {
        return refuse(&mut client, Refusal::Unauthorized).await;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let upstream = match open(shared, target, None).await {
            Ok(s) => s,
            Err(why) => return refuse(&mut client, why).await,
        };
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        return tunnel(client, upstream, head.rest).await;
    }
    forward(client, shared, method, target, version, head).await
}

/// Checks `authority` and connects to the first of its checked addresses that answers.
async fn open(
    shared: &Shared,
    authority: &str,
    default_port: Option<u16>,
) -> Result<TcpStream, Refusal> {
    let checked = match parse_authority(authority, default_port) {
        Ok((host, port)) => {
            checked_addresses(&host, port, shared.resolver.as_ref(), shared.allow.as_ref())
                .await
                .map_err(|why| (why, host.to_string(), port))
        }
        Err(why) => Err((why, authority.chars().take(80).collect(), 0)),
    };
    let addresses = match checked {
        Ok(a) => a,
        Err((why, host, port)) => {
            note_refusal(shared, why, &host, port);
            return Err(why);
        }
    };
    for addr in addresses {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await
        {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
    }
    Err(Refusal::Unreachable)
}

/// The owner's log line of a refusal (a host once per [`LOG_EVERY`]).
fn note_refusal(shared: &Shared, why: Refusal, host: &str, port: u16) {
    let Some(log) = &shared.log else {
        return;
    };
    if !why.logged() {
        return;
    }
    {
        let mut recent = shared.logged.lock().unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(_, at)| at.elapsed() < LOG_EVERY);
        if recent.iter().any(|(h, _)| h == host) {
            return;
        }
        if recent.len() >= 64 {
            recent.pop_front();
        }
        recent.push_back((host.to_string(), Instant::now()));
    }
    log(Msg::new("log.egress_refused")
        .arg("host", host)
        .arg("port", port)
        .arg_msg("reason", Msg::error(why.code())));
}

/// When either direction last moved a byte.
struct Activity {
    base: Instant,
    last_ms: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        self.last_ms
            .store(self.base.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    async fn idle(&self) {
        loop {
            tokio::time::sleep(IDLE_TIMEOUT / 4).await;
            let last = Duration::from_millis(self.last_ms.load(Ordering::Relaxed));
            if self.base.elapsed().saturating_sub(last) > IDLE_TIMEOUT {
                return;
            }
        }
    }
}

/// Copies `r` to `w` (at most `limit` bytes); with `shutdown`, ends `w` at the end too.
async fn pump<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut r: R,
    w: &mut W,
    activity: &Activity,
    limit: Option<u64>,
    shutdown: bool,
) -> io::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    let mut left = limit;
    loop {
        let want = match left {
            Some(0) => break,
            Some(l) => l.min(buf.len() as u64) as usize,
            None => buf.len(),
        };
        let n = r.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).await?;
        activity.touch();
        if let Some(l) = &mut left {
            *l -= n as u64;
        }
    }
    if shutdown {
        let _ = w.shutdown().await;
    }
    Ok(())
}

/// A CONNECT tunnel: bytes both ways until both sides end or it idles.
async fn tunnel(client: TcpStream, upstream: TcpStream, early: Vec<u8>) -> io::Result<()> {
    let activity = Activity::new();
    let (cr, mut cw) = client.into_split();
    let (ur, mut uw) = upstream.into_split();
    let up = async {
        uw.write_all(&early).await?;
        pump(cr, &mut uw, &activity, None, true).await
    };
    let down = pump(ur, &mut cw, &activity, None, true);
    tokio::select! {
        _ = async { tokio::join!(up, down) } => {}
        () = activity.idle() => {}
    }
    Ok(())
}

/// Request headers that belong to this hop (or would keep the connection open).
const HOP_HEADERS: [&str; 9] = [
    "proxy-authorization",
    "proxy-connection",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "proxy-authenticate",
];

/// A plain-http request in absolute form, forwarded once (`Connection: close` both ways).
async fn forward(
    mut client: TcpStream,
    shared: &Shared,
    method: &str,
    target: &str,
    version: &str,
    head: Head,
) -> io::Result<()> {
    let Some(rest) = target
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("http://"))
        .map(|_| &target[7..])
    else {
        // https in absolute form (or an origin-form request): not ours to forward.
        return refuse(&mut client, Refusal::Unsupported).await;
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if head.header("transfer-encoding").next().is_some() {
        return refuse(&mut client, Refusal::Unsupported).await;
    }
    let lengths: Vec<String> = head.header("content-length").collect();
    let body = match lengths.first() {
        None => 0,
        Some(first) => match first.parse::<u64>() {
            Ok(n) if lengths.iter().all(|l| l == first) => n,
            _ => return refuse(&mut client, Refusal::BadRequest).await,
        },
    };
    // Headers named in `Connection` are this hop's too.
    let named: Vec<String> = head
        .header("connection")
        .flat_map(|v| {
            v.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .collect();
    let mut upstream = match open(shared, authority, Some(80)).await {
        Ok(s) => s,
        Err(why) => return refuse(&mut client, why).await,
    };
    let mut out = format!("{method} {path} {version}\r\n").into_bytes();
    let mut has_host = false;
    for line in head.lines.iter().skip(1) {
        let Some((name, _)) = split_header(line) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if HOP_HEADERS.contains(&lower.as_str()) || named.contains(&lower) {
            continue;
        }
        has_host |= lower == "host";
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    if !has_host {
        out.extend_from_slice(format!("Host: {authority}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    let early_len = head.rest.len().min(body as usize);
    out.extend_from_slice(&head.rest[..early_len]);
    upstream.write_all(&out).await?;

    let activity = Activity::new();
    let (cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    // The rest of the body; then nothing more from the client goes on (a second request on
    // the same connection never reaches this upstream).
    let up = async {
        if pump(cr, &mut uw, &activity, Some(body - early_len as u64), false)
            .await
            .is_ok()
        {
            std::future::pending::<()>().await;
        }
    };
    let down = async {
        let Ok(Ok(Some(head))) = tokio::time::timeout(IDLE_TIMEOUT, read_head(&mut ur)).await
        else {
            return;
        };
        let mut out = Vec::new();
        for (i, line) in head.lines.iter().enumerate() {
            if i > 0 {
                let Some((name, _)) = split_header(line) else {
                    continue;
                };
                let lower = name.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "connection" | "keep-alive" | "proxy-connection" | "proxy-authenticate"
                ) {
                    continue;
                }
            }
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"Connection: close\r\n\r\n");
        out.extend_from_slice(&head.rest);
        if cw.write_all(&out).await.is_err() {
            return;
        }
        activity.touch();
        let _ = pump(&mut ur, &mut cw, &activity, None, true).await;
    };
    tokio::select! {
        () = up => {}
        () = down => {}
        () = activity.idle() => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
