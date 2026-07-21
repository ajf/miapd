//! The eAPI JSON-RPC layer (design brief §10): "model command sets as
//! typed structs serialized to the eAPI JSON-RPC request, responses
//! parsed into typed results."

use super::commands::EapiCommand;
use super::transport::EapiTransport;
use miapd_core::error::EosError;
use serde::{Deserialize, Serialize};

/// eAPI's two response formats: `Json` gives structured, command-specific
/// output; `Text` gives the same text a human would see in the CLI. We
/// use `Text` for reconciliation reads (see `super::commands`) since its
/// shape is exactly the documented CLI syntax, not an undocumented
/// per-command JSON schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EapiFormat {
    Json,
    Text,
}

impl EapiFormat {
    fn as_str(self) -> &'static str {
        match self {
            EapiFormat::Json => "json",
            EapiFormat::Text => "text",
        }
    }
}

#[derive(Debug, Serialize)]
struct RunCmdsParams<'a> {
    version: u8,
    cmds: &'a [EapiCommand],
    format: &'static str,
}

#[derive(Debug, Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    method: &'static str,
    params: RunCmdsParams<'a>,
    id: &'a str,
}

#[derive(Debug, Deserialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    result: Option<Vec<serde_json::Value>>,
    error: Option<JsonRpcError>,
}

/// A typed client over one `EapiTransport`. Every method sends a single
/// `runCmds` request and returns the per-command results.
pub struct EapiClient<T: EapiTransport> {
    transport: T,
}

impl<T: EapiTransport> EapiClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Run `cmds` in order, in a single eAPI request, and return the
    /// per-command results as JSON values (for `EapiFormat::Text`, each
    /// value is a `{"output": "<text>"}` object per eAPI convention).
    pub async fn run_cmds(
        &self,
        cmds: &[EapiCommand],
        format: EapiFormat,
    ) -> Result<Vec<serde_json::Value>, EosError> {
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            method: "runCmds",
            params: RunCmdsParams {
                version: 1,
                cmds,
                format: format.as_str(),
            },
            id: "miapd",
        };
        let body = serde_json::to_vec(&request)
            .map_err(|e| EosError::Eapi(format!("encoding request: {e}")))?;
        let raw_response = self.transport.call(&body).await?;
        let response: JsonRpcResponse = serde_json::from_slice(&raw_response)
            .map_err(|e| EosError::Eapi(format!("decoding response: {e}")))?;

        if let Some(error) = response.error {
            return Err(EosError::Eapi(format!(
                "eAPI error {}: {}",
                error.code, error.message
            )));
        }
        response.result.ok_or_else(|| {
            EosError::Eapi("eAPI response carried neither result nor error".to_string())
        })
    }

    /// Run `cmds` in `Text` format and return each command's raw output.
    pub async fn run_cmds_text(&self, cmds: &[EapiCommand]) -> Result<Vec<String>, EosError> {
        let results = self.run_cmds(cmds, EapiFormat::Text).await?;
        results
            .into_iter()
            .map(|value| {
                value
                    .get("output")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        EosError::Eapi(format!("expected {{\"output\": ...}}, got {value}"))
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::transport::MockEapiTransport;
    use super::*;

    #[tokio::test]
    async fn run_cmds_text_extracts_output_field() {
        let mock = MockEapiTransport::new();
        mock.push_response(
            serde_json::json!({
                "result": [
                    { "output": "interface Ethernet1\n   ipv6 nd prefix 2001:db8::/64 3600 1800\n" }
                ]
            })
            .to_string(),
        );
        let client = EapiClient::new(mock);
        let outputs = client
            .run_cmds_text(&[EapiCommand::new(
                "show running-config section interface Ethernet1",
            )])
            .await
            .unwrap();
        assert_eq!(outputs.len(), 1);
        assert!(outputs[0].contains("ipv6 nd prefix"));
    }

    #[tokio::test]
    async fn run_cmds_surfaces_jsonrpc_error() {
        let mock = MockEapiTransport::new();
        mock.push_response(
            serde_json::json!({
                "error": { "code": 1000, "message": "invalid command" }
            })
            .to_string(),
        );
        let client = EapiClient::new(mock);
        let err = client
            .run_cmds(&[EapiCommand::new("bogus command")], EapiFormat::Json)
            .await
            .unwrap_err();
        assert!(matches!(err, EosError::Eapi(msg) if msg.contains("invalid command")));
    }

    #[tokio::test]
    async fn run_cmds_sends_expected_request_shape() {
        let mock = MockEapiTransport::new();
        mock.push_response(serde_json::json!({ "result": [{}] }).to_string());
        let client = EapiClient::new(mock);
        client
            .run_cmds(&[EapiCommand::new("enable")], EapiFormat::Json)
            .await
            .unwrap();

        let requests = client.transport().requests();
        let sent: serde_json::Value = serde_json::from_slice(&requests[0]).unwrap();
        assert_eq!(sent["method"], "runCmds");
        assert_eq!(sent["params"]["cmds"], serde_json::json!(["enable"]));
        assert_eq!(sent["params"]["format"], "json");
    }
}
