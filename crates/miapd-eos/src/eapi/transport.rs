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

/// Speaks plain HTTP/1.1 over EOS's local eAPI Unix domain socket.
/// Sends `Connection: close` so response framing is just "read until
/// EOF" rather than needing full `Content-Length`/chunked parsing.
pub struct UnixSocketTransport {
    path: PathBuf,
}

impl UnixSocketTransport {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

#[async_trait]
impl EapiTransport for UnixSocketTransport {
    async fn call(&self, body: &[u8]) -> Result<Vec<u8>, EosError> {
        let mut stream = UnixStream::connect(&self.path)
            .await
            .map_err(|e| EosError::Eapi(format!("connecting to {}: {e}", self.path.display())))?;

        let request = format!(
            "POST /command-api HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/json-rpc\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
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
        stream
            .shutdown()
            .await
            .map_err(|e| EosError::Eapi(format!("shutting down write half: {e}")))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .map_err(|e| EosError::Eapi(format!("reading response: {e}")))?;

        parse_http_response(&raw)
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
        .ok_or_else(|| EosError::Eapi(format!("malformed HTTP status line: {status_line:?}")))?;

    if !(200..300).contains(&status_code) {
        return Err(EosError::Eapi(format!(
            "eAPI returned HTTP {status_code}: {}",
            String::from_utf8_lossy(body)
        )));
    }

    Ok(body.to_vec())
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
                let mut request = Vec::new();
                stream.read_to_end(&mut request).await.unwrap();

                let request_text = String::from_utf8_lossy(&request);
                assert!(request_text.starts_with("POST /command-api HTTP/1.1\r\n"));
                assert!(request_text.contains("Content-Length: "));
                assert!(request_text.ends_with("{\"hello\":\"world\"}"));

                let response_body = b"{\"ok\":true}";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
                let mut request = Vec::new();
                stream.read_to_end(&mut request).await.unwrap();

                let body = b"unauthorized";
                let response = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
