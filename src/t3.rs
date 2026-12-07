use std::{collections::HashSet, time::Duration};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, RequestBuilder, Url, redirect::Policy};
use rusqlite::OptionalExtension;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{sync::Semaphore, time::timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{App, Error, Result, bearer, owner};

const SHELL_LIMIT: usize = 8 * 1024 * 1024;
const SMALL_LIMIT: usize = 64 * 1024;

pub(super) struct T3 {
    origins: HashSet<Url>,
    http: Client,
    slots: Semaphore,
}

impl T3 {
    pub(super) fn new(config: &str) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let origins = config
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| configured_origin(part).map_err(|_| "Invalid origin in JARVIS_T3_ORIGINS"))
            .collect::<std::result::Result<HashSet<_>, &str>>()?;
        let http = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(6))
            .pool_max_idle_per_host(1)
            .build()?;
        Ok(Self {
            origins,
            http,
            slots: Semaphore::new(4),
        })
    }

    pub(super) fn fixed_origins(&self) -> impl Iterator<Item = &Url> {
        self.origins.iter()
    }

    pub(super) fn http(&self) -> &Client {
        &self.http
    }

    /// Sends a message to a thread as the user, through the same path the T3 apps use.
    pub(super) async fn dispatch(
        &self,
        base: &Url,
        token: &str,
        thread_id: &str,
        message: &str,
    ) -> Result<Value> {
        let send = SendMessage {
            token: token.to_owned(),
            thread_id: thread_id.to_owned(),
            message: message.to_owned(),
            command_id: uuid()?,
            message_id: uuid()?,
        };
        self.send(base, send).await
    }

    pub(super) async fn probe(&self, base: &Url) -> Result<String> {
        let _permit = self
            .slots
            .try_acquire()
            .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "server_busy"))?;
        let descriptor: Descriptor = read(
            self.http.get(
                base.join("/.well-known/t3/environment")
                    .expect("static path"),
            ),
            SMALL_LIMIT,
        )
        .await?;
        if descriptor.environment_id.trim().is_empty()
            || descriptor.server_version.trim().is_empty()
            || descriptor.label.trim().is_empty()
            || descriptor.orchestration_protocol_version != 2
        {
            return Err(bad_upstream());
        }
        Ok(brief(&descriptor.label))
    }

    async fn pair(&self, base: &Url, code: &str, write: bool) -> Result<Value> {
        if code.trim().is_empty() || code.len() > 4096 {
            return Err(invalid_args());
        }
        let scope = if write {
            "orchestration:read orchestration:operate"
        } else {
            "orchestration:read"
        };
        let form = [
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", code),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("scope", scope),
            ("client_label", "Jarvis Android"),
            ("client_device_type", "mobile"),
            ("client_os", "Android"),
        ];
        let response: Grant = read(
            self.http
                .post(base.join("/oauth/token").expect("static path"))
                .form(&form),
            SMALL_LIMIT,
        )
        .await?;
        if !response.token_type.eq_ignore_ascii_case("bearer") {
            return Err(bad_upstream());
        }
        validate_token(&response.access_token).map_err(|_| bad_upstream())?;
        if !scope.split_whitespace().all(|required| {
            response
                .scope
                .split_whitespace()
                .any(|granted| granted == required)
        }) {
            return Err(Error(StatusCode::FORBIDDEN, "t3_access_denied"));
        }
        Ok(json!({"token": response.access_token}))
    }

    async fn shell(&self, base: &Url, token: &str) -> Result<Shell> {
        validate_token(token)?;
        let url = base
            .join("/api/orchestration/shell?omitIdleSubagents=1")
            .expect("static path");
        read(
            self.http
                .get(url)
                .bearer_auth(token)
                .header("x-t3-orchestration-protocol", "2"),
            SHELL_LIMIT,
        )
        .await
    }

    async fn ticket(&self, base: &Url, token: &str, path: &str) -> Result<Ticket> {
        read(
            self.http
                .post(base.join(path).expect("static path"))
                .bearer_auth(token)
                .body(""),
            SMALL_LIMIT,
        )
        .await
    }

    async fn send(&self, base: &Url, send: SendMessage) -> Result<Value> {
        validate_token(&send.token)?;
        if !valid_thread(&send.thread_id)
            || !valid_uuid(&send.command_id)
            || !valid_uuid(&send.message_id)
            || send.message.trim().is_empty()
            || send.message.chars().count() > 12_000
        {
            return Err(invalid_args());
        }
        let ticket = match self
            .ticket(base, &send.token, "/api/auth/websocket-ticket/rpc")
            .await
        {
            Err(Error(StatusCode::NOT_FOUND, _)) => {
                self.ticket(base, &send.token, "/api/auth/websocket-ticket")
                    .await?
            }
            other => other?,
        };
        let mut url = base.join("/ws").expect("static path");
        let scheme = if base.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        url.set_scheme(scheme).expect("validated base scheme");
        url.query_pairs_mut()
            .append_pair("orchestrationProtocol", "2")
            .append_pair("wsTicket", &ticket.ticket);
        let request = json!({
            "_tag": "Request", "id": "1", "tag": "orchestration.dispatchCommand", "headers": [],
            "payload": {
                "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
                "commandId": send.command_id, "messageId": send.message_id,
                "threadId": send.thread_id, "text": send.message, "attachments": [],
                "dispatchMode": {"type": "queue_after_active"},
            },
        });
        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(SMALL_LIMIT))
            .max_frame_size(Some(SMALL_LIMIT));
        let (mut socket, _) = timeout(
            Duration::from_secs(4),
            connect_async_with_config(url.as_str(), Some(ws_config), false),
        )
        .await
        .map_err(|_| unreachable())?
        .map_err(|_| unreachable())?;
        timeout(Duration::from_secs(8), async {
            socket
                .send(Message::Text(request.to_string().into()))
                .await
                .map_err(|_| unconfirmed())?;
            while let Some(message) = socket.next().await {
                match message.map_err(|_| unconfirmed())? {
                    Message::Text(text) => {
                        let event: Value =
                            serde_json::from_str(&text).map_err(|_| unconfirmed())?;
                        if event["_tag"] == "Exit"
                            && (event["requestId"] == "1" || event["requestId"] == 1)
                        {
                            return match event["exit"]["_tag"].as_str() {
                                Some("Success") => Ok(json!({"sent": true})),
                                Some("Failure") => {
                                    Err(Error(StatusCode::CONFLICT, "t3_dispatch_rejected"))
                                }
                                _ => Err(unconfirmed()),
                            };
                        }
                    }
                    Message::Ping(_) => socket.flush().await.map_err(|_| unconfirmed())?,
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Err(unconfirmed())
        })
        .await
        .map_err(|_| unconfirmed())?
    }
}

#[derive(Deserialize)]
pub(super) struct Invocation {
    origin: String,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Pair { code: String, write: bool },
    Threads { token: String, filter: String },
    Status { token: String, thread_id: String },
    Send(SendMessage),
}

#[derive(Deserialize)]
struct SendMessage {
    token: String,
    thread_id: String,
    message: String,
    command_id: String,
    message_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    environment_id: String,
    label: String,
    server_version: String,
    orchestration_protocol_version: u32,
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    token_type: String,
    scope: String,
}

#[derive(Deserialize)]
struct Ticket {
    ticket: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shell {
    threads: Vec<Thread>,
    #[serde(default)]
    archived_threads: Vec<Thread>,
    #[serde(default)]
    projects: Vec<Project>,
}

#[derive(Deserialize)]
struct Project {
    id: String,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    title: String,
    project_id: Option<String>,
    status: Option<String>,
    delegated_from: Option<serde::de::IgnoredAny>,
    settled_at: Option<serde::de::IgnoredAny>,
    archived_at: Option<serde::de::IgnoredAny>,
}

impl Thread {
    fn status(&self) -> &str {
        if self.archived_at.is_some() {
            "archived"
        } else if self.settled_at.is_some() {
            "settled"
        } else {
            self.status.as_deref().unwrap_or("unknown")
        }
    }
}

pub(super) async fn execute(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Invocation>,
) -> Result<Json<Value>> {
    let jarvis_token = bearer(&headers)?;
    let origin = parse_origin(&body.origin)?;
    let allowed_origin = origin.clone();
    app.clone()
        .blocking(move |state| {
            state.db(|db| {
                owner(db, &jarvis_token)?;
                require_allowed(state, db, &allowed_origin)
            })
        })
        .await?;
    let t3 = &app.0.t3;
    let _permit = t3
        .slots
        .try_acquire()
        .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "server_busy"))?;
    match body.action {
        Action::Pair { code, write } => t3.pair(&origin, &code, write).await,
        Action::Threads { token, filter } => {
            if filter.chars().count() > 256 { return Err(invalid_args()); }
            let shell = t3.shell(&origin, &token).await?;
            let projects: std::collections::HashMap<_, _> =
                shell.projects.iter().map(|project| (project.id.as_str(), project.title.as_str())).collect();
            let needle = filter.to_lowercase();
            let matches: Vec<_> = shell.threads.iter()
                .filter(|thread| thread.delegated_from.is_none())
                .filter_map(|thread| {
                    let project = thread.project_id.as_deref().and_then(|id| projects.get(id)).copied().unwrap_or("");
                    format!("{} {}", thread.title, project).to_lowercase().contains(&needle)
                        .then(|| json!({"id": thread.id, "title": brief(&thread.title), "project": brief(project), "status": brief(thread.status())}))
                }).take(16).collect();
            Ok(json!({"threads": matches}))
        }
        Action::Status { token, thread_id } => {
            if !valid_thread(&thread_id) { return Err(invalid_args()); }
            let shell = t3.shell(&origin, &token).await?;
            let thread = shell.threads.iter().chain(&shell.archived_threads).find(|thread| thread.id == thread_id)
                .ok_or(Error(StatusCode::NOT_FOUND, "t3_thread_missing"))?;
            Ok(json!({"id": thread.id, "title": brief(&thread.title), "status": brief(thread.status())}))
        }
        Action::Send(send) => t3.send(&origin, send).await,
    }.map(Json)
}

/// A T3 machine may be contacted only when the deployment or the administrator listed its origin.
pub(super) fn require_allowed(
    state: &super::Inner,
    db: &rusqlite::Connection,
    origin: &Url,
) -> Result<()> {
    let allowed = state.t3.origins.contains(origin)
        || db
            .query_row(
                "SELECT 1 FROM t3_origins WHERE origin = ?1",
                [origin.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
    if allowed {
        Ok(())
    } else {
        Err(Error(StatusCode::FORBIDDEN, "t3_origin_denied"))
    }
}

fn uuid() -> Result<String> {
    let mut bytes = super::random::<16>()?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub(super) fn parse_origin(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| invalid_origin())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host().is_none()
        || url.port() == Some(0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_origin());
    }
    Ok(url)
}

pub(super) fn configured_origin(raw: &str) -> Result<Url> {
    let url = parse_origin(raw)?;
    if url.scheme() == "http" && !private_ip(&url) {
        return Err(invalid_origin());
    }
    Ok(url)
}

fn private_ip(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => {
            let [first, second, ..] = ip.octets();
            ip.is_private() || ip.is_loopback() || (first == 100 && (64..=127).contains(&second))
        }
        Some(url::Host::Ipv6(ip)) => ip.is_unique_local() || ip.is_loopback(),
        _ => false,
    }
}

/// Sends a request, trying once more when the connection could not be opened. A private-network
/// tunnel that went idle wakes on the first packet and may need longer than one connect timeout.
/// Nothing reached the machine in that case, so repeating is safe for writes too.
pub(super) async fn send(request: RequestBuilder) -> reqwest::Result<reqwest::Response> {
    let Some(again) = request.try_clone() else {
        return request.send().await;
    };
    match request.send().await {
        Err(error) if error.is_connect() => again.send().await,
        other => other,
    }
}

async fn read<T: DeserializeOwned>(request: RequestBuilder, limit: usize) -> Result<T> {
    let mut response = send(request).await.map_err(|_| unreachable())?;
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(Error(StatusCode::FORBIDDEN, "t3_access_denied"));
        }
        StatusCode::BAD_REQUEST => {
            return Err(Error(StatusCode::BAD_REQUEST, "t3_request_rejected"));
        }
        StatusCode::NOT_FOUND => return Err(Error(StatusCode::NOT_FOUND, "t3_endpoint_missing")),
        status if !status.is_success() => return Err(bad_upstream()),
        _ => {}
    }
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(bad_upstream());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unreachable())? {
        if bytes.len() + chunk.len() > limit {
            return Err(bad_upstream());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| bad_upstream())
}

fn validate_token(token: &str) -> Result<()> {
    if !token.is_empty() && token.len() <= 8192 && token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        Ok(())
    } else {
        Err(invalid_args())
    }
}

fn valid_thread(id: &str) -> bool {
    !id.is_empty() && id.len() <= 512 && id.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn brief(text: &str) -> String {
    text.chars().take(512).collect()
}

fn invalid_origin() -> Error {
    Error(StatusCode::BAD_REQUEST, "t3_invalid_origin")
}
fn invalid_args() -> Error {
    Error(StatusCode::BAD_REQUEST, "t3_invalid_args")
}
fn bad_upstream() -> Error {
    Error(StatusCode::BAD_GATEWAY, "t3_bad_response")
}
fn unreachable() -> Error {
    Error(StatusCode::BAD_GATEWAY, "t3_unreachable")
}
fn unconfirmed() -> Error {
    Error(StatusCode::GATEWAY_TIMEOUT, "t3_not_confirmed")
}
