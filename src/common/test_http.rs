//! Loopback HTTP fixtures for unit tests.

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// Consume one HTTP/1.1 request (headers and a `Content-Length` body).
///
/// A canned responder must read the request before it closes the socket: unread
/// bytes make the kernel reset the connection, and the client then reports a
/// transport error instead of the response it was sent.
pub(crate) async fn read_request(stream: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let content_length = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut have = buf.len() - header_end;
    while have < content_length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => have += n,
        }
    }
}
