//! The byte-level half of the eAPI client: framing a JSON-RPC request as
//! an HTTP/1.1 POST and reading the response back. Design brief §10:
//! "connect over the local Unix domain socket / loopback eAPI endpoint
//! (no off-box credentials)."
//!
//! Kept behind a trait (mirroring `EosControl` itself) so the JSON-RPC
//! layer above it (`super::client`) can be tested without a real EOS
//! eAPI socket — see this module's tests, which exercise
//! [`UnixSocketTransport`]'s actual HTTP framing against a fake
//! `UnixListener`, and `super::client`'s tests, which use
//! [`MockEapiTransport`] instead.

use async_trait::async_trait;
use miapd_core::error::EosError;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

#[async_trait]
pub trait EapiTransport: Send + Sync {
    /// POST `body` (a JSON-RPC request) and return the raw response body.
    async fn call(&self, body: &[u8]) -> Result<Vec<u8>, EosError>;
}

/// Speaks plain **HTTP/1.0** over EOS's local eAPI Unix domain socket.
///
/// HTTP/1.0 rather than 1.1 is load-bearing, learned on real hardware:
/// the on-switch eAPI endpoint is fronted by nginx, which answers a 1.1
/// request with `Transfer-Encoding: chunked` + `Connection: keep-alive`
/// (ignoring a `Connection: close` request header), breaking simple
/// read-until-EOF framing; and half-closing the write side to signal
/// request end makes it abort the connection without responding. A 1.0
/// request forbids chunked responses and defaults to close-after-
/// response, so writing the request (with `Content-Length`, no
/// half-close) and reading to EOF is correct framing.
pub struct UnixSocketTransport {
    path: PathBuf,
}

impl UnixSocketTransport {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    fn parse_http_response(raw: &[u8]) -> Result<Vec<u8>, EosError> {
        let separator = b"\r\n\r\n";
        let split_at = raw
            .windows(separator.len())
            .position(|w| w == separator)
            .ok_or_else(|| {
                EosError::Eapi("malformed HTTP response: no header/body separator".to_string())
            })?;

        let (headers, body) = raw.split_at(split_at);
        let body = &body[separator.len()..];

        let status_line = headers
            .split(|&b| b == b'\n')
            .next()
            .ok_or_else(|| EosError::Eapi("malformed HTTP response: no status line".to_string()))?;
        let status_line = String::from_utf8_lossy(status_line);
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                EosError::Eapi(format!("malformed HTTP status line: {status_line:?}"))
            })?;

        if !(200..300).contains(&status_code) {
            return Err(EosError::Eapi(format!(
                "eAPI returned HTTP {status_code}: {}",
                String::from_utf8_lossy(body)
            )));
        }

        Ok(body.to_vec())
    }
}

#[async_trait]
impl EapiTransport for UnixSocketTransport {
    async fn call(&self, body: &[u8]) -> Result<Vec<u8>, EosError> {
        let mut stream = UnixStream::connect(&self.path)
            .await
            .map_err(|e| EosError::Eapi(format!("connecting to {}: {e}", self.path.display())))?;

        let request = format!(
            "POST /command-api HTTP/1.0\r\n\
             Host: localhost\r\n\
             Content-Type: application/json-rpc\r\n\
             Content-Length: {}\r\n\
             \r\n",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| EosError::Eapi(format!("writing request headers: {e}")))?;
        stream
            .write_all(body)
            .await
            .map_err(|e| EosError::Eapi(format!("writing request body: {e}")))?;
        // NB: no write-half shutdown — the server knows the request end
        // from Content-Length, and nginx aborts on a half-closed client
        // (see struct doc). It closes the connection after responding
        // (HTTP/1.0), terminating the read below.

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .map_err(|e| EosError::Eapi(format!("reading response: {e}")))?;

        Self::parse_http_response(&raw)
    }
}

/// Hardware-free transport for JSON-RPC layer tests: returns a canned
/// response for every call and records every request body sent.
#[derive(Default)]
pub struct MockEapiTransport {
    responses: std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>,
    requests: std::sync::Mutex<Vec<Vec<u8>>>,
}

impl MockEapiTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_response(&self, body: impl Into<Vec<u8>>) {
        self.responses
            .lock()
            .expect("mock eapi transport mutex poisoned")
            .push_back(body.into());
    }

    pub fn requests(&self) -> Vec<Vec<u8>> {
        self.requests
            .lock()
            .expect("mock eapi transport mutex poisoned")
            .clone()
    }
}

#[async_trait]
impl EapiTransport for MockEapiTransport {
    async fn call(&self, body: &[u8]) -> Result<Vec<u8>, EosError> {
        self.requests
            .lock()
            .expect("mock eapi transport mutex poisoned")
            .push(body.to_vec());
        self.responses
            .lock()
            .expect("mock eapi transport mutex poisoned")
            .pop_front()
            .ok_or_else(|| {
                EosError::Eapi("MockEapiTransport: no canned response queued".to_string())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// Read one HTTP request the way the real nginx front-end does:
    /// headers until `\r\n\r\n`, then exactly `Content-Length` body bytes
    /// — the client does NOT half-close to signal request end (nginx
    /// aborts on that; see `UnixSocketTransport`'s doc).
    async fn read_request(stream: &mut tokio::net::UnixStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "client closed before finishing the request");
            request.extend_from_slice(&buf[..n]);
            if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).to_string();
        let content_length: usize = headers
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .expect("request must carry Content-Length")
            .trim()
            .parse()
            .unwrap();
        while request.len() < header_end + content_length {
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0, "client closed mid-body");
            request.extend_from_slice(&buf[..n]);
        }
        request
    }

    #[tokio::test]
    async fn unix_socket_transport_frames_request_and_parses_response() {
        let socket_path = std::env::temp_dir().join(format!(
            "miapd-eapi-test-{}-{}.sock",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let server = tokio::spawn({
            let socket_path = socket_path.clone();
            async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;

                let request_text = String::from_utf8_lossy(&request);
                assert!(request_text.starts_with("POST /command-api HTTP/1.0\r\n"));
                assert!(request_text.contains("Content-Length: "));
                assert!(request_text.ends_with("{\"hello\":\"world\"}"));

                let response_body = b"{\"ok\":true}";
                let response = format!(
                    "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    response_body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.write_all(response_body).await.unwrap();
                stream.shutdown().await.unwrap();
                let _ = std::fs::remove_file(&socket_path);
            }
        });

        let transport = UnixSocketTransport::new(&socket_path);
        let response = transport.call(b"{\"hello\":\"world\"}").await.unwrap();
        assert_eq!(response, b"{\"ok\":true}");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn unix_socket_transport_surfaces_non_2xx_status() {
        let socket_path = std::env::temp_dir().join(format!(
            "miapd-eapi-test-err-{}-{}.sock",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let server = tokio::spawn({
            let socket_path = socket_path.clone();
            async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _request = read_request(&mut stream).await;

                let body = b"unauthorized";
                let response = format!(
                    "HTTP/1.0 401 Unauthorized\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.write_all(body).await.unwrap();
                stream.shutdown().await.unwrap();
                let _ = std::fs::remove_file(&socket_path);
            }
        });

        let transport = UnixSocketTransport::new(&socket_path);
        let err = transport.call(b"{}").await.unwrap_err();
        assert!(matches!(err, EosError::Eapi(_)));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn mock_transport_records_and_replays() {
        let mock = MockEapiTransport::new();
        mock.push_response(b"{\"result\":[]}".to_vec());
        let response = mock.call(b"{\"method\":\"runCmds\"}").await.unwrap();
        assert_eq!(response, b"{\"result\":[]}");
        assert_eq!(mock.requests(), vec![b"{\"method\":\"runCmds\"}".to_vec()]);
    }
}
