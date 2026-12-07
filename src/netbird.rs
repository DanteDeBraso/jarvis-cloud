use std::{
    env, fs,
    future::{Future, IntoFuture},
    io,
    os::unix::fs::{FileTypeExt, PermissionsExt, chown},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    routing::get,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncWriteExt, net::UnixListener, process::Command, sync::Mutex, time::timeout};

use crate::{Error, Result};

const SOCKET: &str = "/run/jarvis-netbird/bridge.sock";
const CLOUD_UID: u32 = 10001;

pub(super) struct Client(reqwest::Client);

impl Client {
    pub(super) fn new(socket: &Path) -> std::result::Result<Self, reqwest::Error> {
        Ok(Self(
            reqwest::Client::builder()
                .unix_socket(socket.to_owned())
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(30))
                .build()?,
        ))
    }

    pub(super) async fn status(&self) -> Result<Status> {
        receive(self.0.get("http://netbird-bridge/network")).await
    }

    pub(super) async fn join(&self, join: &Join) -> Result<Status> {
        receive(self.0.post("http://netbird-bridge/network").json(join)).await
    }
}

async fn receive(request: reqwest::RequestBuilder) -> Result<Status> {
    let response = request.send().await.map_err(|_| unavailable())?;
    let status = response.status();
    if status.is_success() {
        return response.json().await.map_err(|_| unavailable());
    }
    let code = match status {
        StatusCode::BAD_REQUEST => "netbird_invalid_settings",
        StatusCode::CONFLICT => "netbird_already_connected",
        StatusCode::BAD_GATEWAY => "netbird_join_failed",
        StatusCode::GATEWAY_TIMEOUT => "netbird_join_timeout",
        _ => "netbird_unavailable",
    };
    Err(Error(status, code))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Join {
    setup_key: String,
    management_url: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Status {
    connected: bool,
    state: String,
    address: String,
    management_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliStatus {
    daemon_status: String,
    netbird_ip: String,
    management: Management,
}

#[derive(Deserialize)]
struct Management {
    url: String,
}

impl From<CliStatus> for Status {
    fn from(value: CliStatus) -> Self {
        Self {
            connected: value.daemon_status == "Connected",
            state: value.daemon_status,
            address: value.netbird_ip,
            management_url: value.management.url,
        }
    }
}

async fn cli_status() -> Result<Status> {
    let mut command = Command::new("netbird");
    command
        .args(["status", "--json"])
        .kill_on_drop(true)
        .stderr(Stdio::null());
    let result = timeout(Duration::from_secs(3), command.output())
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    if !result.status.success() {
        return Err(unavailable());
    }
    serde_json::from_slice::<CliStatus>(&result.stdout)
        .map(Status::from)
        .map_err(|_| unavailable())
}

#[derive(Clone)]
struct Bridge {
    enrollment: Arc<Mutex<()>>,
    management_url: String,
}

async fn bridge_status(State(bridge): State<Bridge>) -> Result<Json<Status>> {
    let mut status = cli_status().await?;
    if status.state == "NeedsLogin" && status.address.is_empty() {
        status.management_url = bridge.management_url;
    }
    Ok(Json(status))
}

async fn bridge_join(State(bridge): State<Bridge>, Json(join): Json<Join>) -> Result<Json<Status>> {
    let _guard = bridge.enrollment.try_lock().map_err(|_| unavailable())?;
    let current = cli_status().await?;
    if current.connected || current.state == "Connecting" {
        return Err(Error(StatusCode::CONFLICT, "netbird_already_connected"));
    }
    let key = join.setup_key.trim();
    if !(16..=256).contains(&key.len()) || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(invalid_settings());
    }
    let url = join
        .management_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(&bridge.management_url);
    let url = validate_management_url(url)?;
    let mut command = Command::new("netbird");
    command
        .args([
            "up",
            "--no-browser",
            "--setup-key-file",
            "/proc/self/fd/0",
            "--hostname",
            "jarvis-cloud",
            "--disable-dns",
            "--block-inbound",
            "--disable-server-routes",
            "--management-url",
            url.as_str(),
        ])
        .env_remove("NB_SETUP_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut process = command.spawn().map_err(|_| unavailable())?;
    let mut stdin = process.stdin.take().ok_or_else(unavailable)?;
    stdin
        .write_all(key.as_bytes())
        .await
        .map_err(|_| unavailable())?;
    drop(stdin);
    let exit = timeout(Duration::from_secs(22), process.wait())
        .await
        .map_err(|_| Error(StatusCode::GATEWAY_TIMEOUT, "netbird_join_timeout"))?
        .map_err(|_| unavailable())?;
    if !exit.success() {
        return Err(Error(StatusCode::BAD_GATEWAY, "netbird_join_failed"));
    }
    cli_status().await.map(Json)
}

fn validate_management_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| invalid_settings())?;
    if url.scheme() != "https"
        || url.host().is_none()
        || url.port() == Some(0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid_settings());
    }
    Ok(url)
}

fn invalid_settings() -> Error {
    Error(StatusCode::BAD_REQUEST, "netbird_invalid_settings")
}

fn unavailable() -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, "netbird_unavailable")
}

pub async fn serve_bridge(
    shutdown: impl Future<Output = ()>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let path = env::var_os("JARVIS_NETBIRD_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(SOCKET));
    let management_url =
        env::var("NB_MANAGEMENT_URL").unwrap_or_else(|_| "https://api.netbird.io:443".into());
    validate_management_url(&management_url).map_err(|_| "Invalid NB_MANAGEMENT_URL")?;
    let parent = path.parent().ok_or("Invalid bridge socket path")?;
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err("Bridge socket path is already in use".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    chown(&path, Some(CLOUD_UID), Some(CLOUD_UID))?;

    let mut daemon = Command::new("netbird");
    let mut daemon = daemon
        .args(["service", "run", "--log-file", "console"])
        .env_remove("NB_SETUP_KEY")
        .kill_on_drop(true)
        .spawn()?;
    let bridge = Bridge {
        enrollment: Arc::new(Mutex::new(())),
        management_url,
    };
    let router = Router::new()
        .route("/network", get(bridge_status).post(bridge_join))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(bridge);
    let result: std::result::Result<(), Box<dyn std::error::Error>> = tokio::select! {
        result = axum::serve(listener, router).into_future() => result.map_err(Into::into),
        result = daemon.wait() => match result {
            Ok(status) => Err(format!("NetBird daemon exited with {status}").into()),
            Err(error) => Err(error.into()),
        },
        _ = shutdown => Ok(()),
    };
    if let Some(id) = daemon.id() {
        let _ = Command::new("kill")
            .args(["-TERM", &id.to_string()])
            .status()
            .await;
        if timeout(Duration::from_secs(5), daemon.wait())
            .await
            .is_err()
        {
            let _ = daemon.kill().await;
        }
    }
    let _ = fs::remove_file(path);
    result
}
