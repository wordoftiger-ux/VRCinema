//! Serves the router over HTTP/1 with limits a plain `axum::serve` does not have: a client must
//! send a request's headers within a time limit (also the longest a kept-alive connection
//! waits idle for the next request), and only so many connections of this computer and as
//! many of other peers are open at once (a new one above that is closed at once).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::ServiceExt;

/// The limits of [`serve`].
#[derive(Debug, Clone, Copy)]
pub struct ServeLimits {
    /// A request's headers must arrive within this time; an idle kept-alive connection is
    /// closed after it too.
    pub header_read_timeout: Duration,
    /// Connections open at once from other peers (the home network). Loopback connections (the
    /// window, cloudflared) are not counted: the window must always get through, and the
    /// header-read timeout bounds the idle ones.
    pub max_connections: usize,
    /// Requests that carry forwarding headers (they came through the tunnel or a proxy on this
    /// computer) handled at once; one more gets 503. The window never sends those headers.
    pub max_forwarded: usize,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            header_read_timeout: Duration::from_secs(20),
            max_connections: 512,
            max_forwarded: 256,
        }
    }
}

/// Accepts connections on `listener` until the returned future is dropped; every request
/// carries its peer as axum's `ConnectInfo<SocketAddr>`.
pub async fn serve(listener: TcpListener, router: Router, limits: ServeLimits) {
    let forwarded = Arc::new(Semaphore::new(limits.max_forwarded));
    let others = Arc::new(Semaphore::new(limits.max_connections));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                // Out of file handles and the like: wait a moment instead of spinning.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let is_local = peer.ip().to_canonical().is_loopback();
        let permit = if is_local {
            None
        } else {
            match Arc::clone(&others).try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    drop(stream);
                    continue;
                }
            }
        };
        let router = router.clone();
        let forwarded = Arc::clone(&forwarded);
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer));
                let router = router.clone();
                let forwarded = Arc::clone(&forwarded);
                async move {
                    let _slot = if is_local
                        && super::FORWARDED_HEADERS
                            .iter()
                            .any(|h| req.headers().contains_key(*h))
                    {
                        match forwarded.try_acquire_owned() {
                            Ok(slot) => Some(slot),
                            Err(_) => {
                                let mut busy = hyper::Response::new(Body::empty());
                                *busy.status_mut() = hyper::StatusCode::SERVICE_UNAVAILABLE;
                                return Ok(busy);
                            }
                        }
                    } else {
                        None
                    };
                    let res = router.oneshot(req.map(Body::new)).await;
                    Ok::<_, Infallible>(res.unwrap_or_else(|never| match never {}))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.header_read_timeout)
                .keep_alive(true)
                .serve_connection(TokioIo::new(stream), service)
                .await;
            drop(permit);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn start(limits: ServeLimits) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    "ok"
                }),
            )
            .route(
                "/",
                axum::routing::get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                    peer.ip().to_string()
                }),
            );
        (addr, tokio::spawn(serve(listener, router, limits)))
    }

    async fn read_all(stream: &mut TcpStream) -> String {
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn answers_with_the_peer_and_cuts_off_a_slow_client() {
        let (addr, server) = start(ServeLimits {
            header_read_timeout: Duration::from_millis(300),
            max_connections: 8,
            max_forwarded: 8,
        })
        .await;
        let mut ok = TcpStream::connect(addr).await.unwrap();
        ok.write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let answer = read_all(&mut ok).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("127.0.0.1"), "{answer}");

        // Half a request line, then nothing: closed once the time is up.
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET / HT").await.unwrap();
        let started = std::time::Instant::now();
        let mut rest = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), slow.read_to_end(&mut rest)).await;
        assert!(read.is_ok(), "the connection stayed open");
        assert!(started.elapsed() < Duration::from_secs(4));
        server.abort();
    }

    #[tokio::test]
    async fn the_window_always_connects_and_the_tunnel_is_limited_per_request() {
        let (addr, server) = start(ServeLimits {
            header_read_timeout: Duration::from_secs(10),
            max_connections: 1,
            max_forwarded: 1,
        })
        .await;
        // Many idle loopback connections do not keep a further one out.
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(TcpStream::connect(addr).await.unwrap());
        }
        let mut window = TcpStream::connect(addr).await.unwrap();
        window
            .write_all(
                b"GET / HTTP/1.1
host: x
connection: close

",
            )
            .await
            .unwrap();
        assert!(read_all(&mut window).await.starts_with("HTTP/1.1 200"));

        // Two forwarded requests at once: the slow one holds the only place.
        let req = b"GET /slow HTTP/1.1
host: x
x-forwarded-for: 1.2.3.4
connection: close

";
        let mut first = TcpStream::connect(addr).await.unwrap();
        first.write_all(req).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut second = TcpStream::connect(addr).await.unwrap();
        second.write_all(req).await.unwrap();
        assert!(read_all(&mut second).await.starts_with("HTTP/1.1 503"));
        assert!(read_all(&mut first).await.starts_with("HTTP/1.1 200"));
        server.abort();
    }
}
