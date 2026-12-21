//! Port and HTTP probes.

use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const PROBE: Duration = Duration::from_millis(400);

/// Connect to `addr`, ignoring a TCP self-connection: when the probed port is in the
/// ephemeral range, the kernel can pick it as the probe's own source port, and the
/// socket then "connects" to itself although nothing is listening.
async fn connect_to(addr: SocketAddr) -> Option<TcpStream> {
    let stream = timeout(PROBE, TcpStream::connect(addr)).await.ok()?.ok()?;
    let self_connect = stream.local_addr().ok() == stream.peer_addr().ok();
    (!self_connect).then_some(stream)
}

async fn connect(addr: SocketAddr) -> bool {
    connect_to(addr).await.is_some()
}

/// True if something accepts TCP connections on `port` over IPv4 or IPv6 loopback.
/// Both are checked because many dev servers bind only `::1` when told "localhost".
pub async fn port_open(port: u16) -> bool {
    let v4 = connect(SocketAddr::from(([127, 0, 0, 1], port)));
    let v6 = connect(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)));
    let (a, b) = tokio::join!(v4, v6);
    a || b
}

/// Like `port_open`, but for ports published by Docker: its proxy accepts every
/// connection while the container runs and closes it at once when nothing inside
/// listens. A connection that stays open (or sends a banner) means a real server.
pub async fn port_serving(port: u16) -> bool {
    for addr in [SocketAddr::from(([127, 0, 0, 1], port)), SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port))] {
        let Some(mut stream) = connect_to(addr).await else { continue };
        let mut b = [0u8; 1];
        match timeout(Duration::from_millis(200), stream.read(&mut b)).await {
            Err(_) => return true,     // held open: a server waiting for us to speak
            Ok(Ok(n)) if n > 0 => return true, // a banner
            _ => {}                    // closed or reset: nothing behind the proxy
        }
    }
    false
}

/// True if `GET url` answers with an HTTP status below 500.
pub async fn http_ok(url: &str) -> bool {
    let Ok((host, port, path)) = crate::config::parse_http_url(url) else { return false };
    let fut = async {
        let mut stream = TcpStream::connect((host.as_str(), port)).await.ok()?;
        let host_header = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let req = format!("GET {path} HTTP/1.0\r\nHost: {host_header}\r\nUser-Agent: portkeep\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let mut n = 0;
        while n < 12 {
            let r = stream.read(&mut buf[n..]).await.ok()?;
            if r == 0 {
                break;
            }
            n += r;
        }
        let head = std::str::from_utf8(&buf[..n]).ok()?;
        let code: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
        Some(code < 500)
    };
    matches!(timeout(Duration::from_secs(2), fut).await, Ok(Some(true)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn detects_open_and_closed_ports() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(port_open(port).await);

        // Bound but not listening: refuses connections, and no parallel test can take it.
        let s = tokio::net::TcpSocket::new_v4().unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = s.local_addr().unwrap().port();
        assert!(!port_open(closed).await);
    }

    #[tokio::test]
    async fn serving_probe_rejects_accept_then_close() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            // First connection: closed at once (proxy with no backend). Second: held open.
            let (s, _) = l.accept().await.unwrap();
            drop(s);
            let (_held, _) = l.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        assert!(!port_serving(port).await);
        assert!(port_serving(port).await);
    }

    #[tokio::test]
    async fn http_probe_reads_status() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            for code in ["204 No Content", "503 Service Unavailable"] {
                let (mut s, _) = l.accept().await.unwrap();
                let mut b = [0u8; 256];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(format!("HTTP/1.1 {code}\r\n\r\n").as_bytes()).await;
            }
        });
        let url = format!("http://127.0.0.1:{port}/health");
        assert!(http_ok(&url).await);
        assert!(!http_ok(&url).await);
    }
}
