//! A small MCP client for Streamable HTTP servers: initialize, list tools, call a tool.

use reqwest::{Client, StatusCode, Url, header};
use serde_json::{Value, json};

const PROTOCOL: &str = "2025-06-18";
pub(crate) const LIST_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const CALL_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Failure {
    /// The server could not be reached or the reply was not valid MCP.
    Unreachable,
    Malformed,
    TooLarge,
    /// The server refused the credential.
    Denied,
    /// The endpoint or the session is unknown to the server.
    Missing,
    /// A JSON-RPC error, such as an unknown tool or invalid parameters.
    Rpc {
        code: i64,
        message: String,
    },
}

pub(crate) struct Session<'a> {
    http: &'a Client,
    endpoint: &'a Url,
    token: &'a str,
    id: Option<String>,
    next: u64,
}

pub(crate) struct ToolResult {
    pub(crate) failed: bool,
    pub(crate) structured: Option<Value>,
    pub(crate) text: String,
}

impl<'a> Session<'a> {
    /// Opens a session, reusing `resume` when the caller still has an id from an earlier request.
    pub(crate) async fn open(
        http: &'a Client,
        endpoint: &'a Url,
        token: &'a str,
        resume: Option<String>,
    ) -> Result<Session<'a>, Failure> {
        let mut session = Session {
            http,
            endpoint,
            token,
            id: resume,
            next: 0,
        };
        if session.id.is_none() {
            session.initialize().await?;
        }
        Ok(session)
    }

    pub(crate) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    async fn initialize(&mut self) -> Result<(), Failure> {
        self.id = None;
        let params = json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "jarvis-cloud", "version": env!("CARGO_PKG_VERSION")},
        });
        let (result, id) = self
            .send("initialize", Some(params), 64 * 1024, true)
            .await?;
        if result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(Failure::Malformed);
        }
        self.id = id;
        let _ = self
            .send("notifications/initialized", None, 1024, false)
            .await;
        Ok(())
    }

    /// Runs a request, starting a fresh session once when the server forgot the resumed one.
    async fn request(
        &mut self,
        method: &str,
        params: Value,
        limit: usize,
    ) -> Result<Value, Failure> {
        let resumed = self.next == 0 && self.id.is_some();
        match self.send(method, Some(params.clone()), limit, true).await {
            Err(Failure::Missing) if resumed => {
                self.initialize().await?;
                self.send(method, Some(params), limit, true)
                    .await
                    .map(|reply| reply.0)
            }
            other => other.map(|reply| reply.0),
        }
    }

    pub(crate) async fn list_tools(&mut self) -> Result<Vec<Value>, Failure> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let mut page = self.request("tools/list", params, LIST_LIMIT).await?;
            match page.get_mut("tools").map(Value::take) {
                Some(Value::Array(items)) => tools.extend(items),
                _ => return Err(Failure::Malformed),
            }
            if tools.len() > 4000 {
                return Err(Failure::TooLarge);
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Err(Failure::TooLarge)
    }

    pub(crate) async fn call_tool(
        &mut self,
        name: &str,
        arguments: &Value,
    ) -> Result<ToolResult, Failure> {
        let params = json!({"name": name, "arguments": arguments});
        let mut result = self.request("tools/call", params, CALL_LIMIT).await?;
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        Ok(ToolResult {
            failed: result.get("isError").and_then(Value::as_bool) == Some(true),
            structured: result
                .get_mut("structuredContent")
                .map(Value::take)
                .filter(|value| !value.is_null()),
            text,
        })
    }

    async fn send(
        &mut self,
        method: &str,
        params: Option<Value>,
        limit: usize,
        expects_reply: bool,
    ) -> Result<(Value, Option<String>), Failure> {
        self.next += 1;
        let request_id = self.next;
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        if expects_reply {
            message["id"] = json!(request_id);
        }
        let mut request = self
            .http
            .post(self.endpoint.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&message);
        if !self.token.is_empty() {
            request = request.bearer_auth(self.token);
        }
        if let Some(id) = &self.id {
            request = request
                .header("mcp-session-id", id)
                .header("mcp-protocol-version", PROTOCOL);
        }
        let mut response = super::t3::send(request)
            .await
            .map_err(|_| Failure::Unreachable)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Failure::Denied),
            StatusCode::NOT_FOUND => return Err(Failure::Missing),
            status if !status.is_success() => return Err(Failure::Malformed),
            _ => {}
        }
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty() && value.len() <= 512)
            .map(str::to_owned);
        if !expects_reply {
            return Ok((Value::Null, session));
        }
        let stream = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if response
            .content_length()
            .is_some_and(|size| size > limit as u64)
        {
            return Err(Failure::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unreachable)? {
            if bytes.len() + chunk.len() > limit {
                return Err(Failure::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        let reply = if stream {
            reply_from_stream(&bytes, request_id)
        } else {
            serde_json::from_slice(&bytes).ok()
        }
        .ok_or(Failure::Malformed)?;
        take_result(reply).map(|result| (result, session))
    }
}

/// A streamed reply carries JSON-RPC messages in `data:` lines; the one answering `id` is the result.
fn reply_from_stream(bytes: &[u8], id: u64) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .find(|message| {
            message.get("id").and_then(Value::as_u64) == Some(id)
                && (message.get("result").is_some() || message.get("error").is_some())
        })
}

fn take_result(mut reply: Value) -> Result<Value, Failure> {
    if let Some(error) = reply.get("error") {
        return Err(Failure::Rpc {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect(),
        });
    }
    reply
        .get_mut("result")
        .map(Value::take)
        .ok_or(Failure::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_streamed_reply_is_found_among_other_events() {
        let body = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
            data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        let reply = reply_from_stream(body, 7).expect("reply");
        assert_eq!(take_result(reply).unwrap(), json!({"ok": true}));
        assert!(reply_from_stream(body, 8).is_none());
    }

    #[test]
    fn a_json_rpc_error_keeps_its_code() {
        let reply = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "Unknown tool"}});
        assert!(matches!(
            take_result(reply),
            Err(Failure::Rpc { code: -32602, ref message }) if message == "Unknown tool"
        ));
    }
}
