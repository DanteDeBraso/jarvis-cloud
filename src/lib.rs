use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

mod admin;
mod catalog;
mod cors;
mod decide;
mod google;
mod journal;
mod mcp;
pub mod netbird;
mod shape;
mod t3;
mod tools;

const MAX_BLOB: usize = 256 * 1024;
const SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;
const WINDOW: Duration = Duration::from_secs(60);
// A valid Argon2id verifier used for unknown emails to incur the normal verification cost.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$amFydmlzLWR1bW15LXNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[derive(Clone)]
struct App(Arc<Inner>);

struct Inner {
    db: Mutex<Connection>,
    auth_slot: Arc<Semaphore>,
    work_slots: Arc<Semaphore>,
    attempts: Mutex<Attempts>,
    request_slots: Semaphore,
    credential_origin: Option<String>,
    public_origin: Option<String>,
    google: Option<google::GoogleAuth>,
    registration: Registration,
    t3: t3::T3,
    tools: tools::Tools,
    admin_code_hash: Option<[u8; 32]>,
    netbird: Option<netbird::Client>,
}

pub enum Registration {
    Open,
    Invite(String),
    Closed,
}

#[derive(Default)]
struct Attempts {
    emails: HashMap<String, (Instant, u8)>,
    total: Option<(Instant, u16)>,
}

impl Attempts {
    fn allow(&mut self, email: &str) -> bool {
        let now = Instant::now();
        let total = self.total.get_or_insert((now, 0));
        if now.duration_since(total.0) >= WINDOW {
            *total = (now, 0);
        }
        if total.1 >= 120 {
            return false;
        }
        self.emails
            .retain(|_, (since, _)| now.duration_since(*since) < WINDOW);
        let entry = self.emails.entry(email.to_owned()).or_insert((now, 0));
        if entry.1 >= 8 {
            return false;
        }
        entry.1 += 1;
        total.1 += 1;
        true
    }
}

#[derive(Debug)]
struct Error(StatusCode, &'static str);
type Result<T> = std::result::Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        internal()
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

fn internal() -> Error {
    Error(StatusCode::INTERNAL_SERVER_ERROR, "server_error")
}

fn unauthorized() -> Error {
    Error(StatusCode::UNAUTHORIZED, "unauthorized")
}

#[derive(Default)]
pub struct NetworkConfig<'a> {
    pub t3_origins: &'a str,
    pub admin_setup_code: Option<&'a str>,
    pub netbird_socket: Option<&'a Path>,
    pub credential_origin: Option<&'a str>,
    pub public_origin: Option<&'a str>,
    pub google_client_id: Option<&'a str>,
    /// Browser origins allowed to call the API from another origin, comma-separated. Empty leaves
    /// CORS off.
    pub web_origins: &'a str,
    /// Where the tool picker is reached; the OpenAI API unless a test replaces it.
    pub openai_origin: Option<&'a str>,
}

pub fn router(
    path: &Path,
    registration: Registration,
    network: NetworkConfig<'_>,
) -> std::result::Result<Router, Box<dyn std::error::Error>> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA cache_size = -512;
         CREATE TABLE IF NOT EXISTS accounts (
           id TEXT PRIMARY KEY, email TEXT NOT NULL UNIQUE, password TEXT NOT NULL,
           revision INTEGER NOT NULL DEFAULT 0, blob TEXT, updated_at INTEGER
         );
         CREATE TABLE IF NOT EXISTS sessions (
           token_hash BLOB PRIMARY KEY,
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           expires_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS sessions_expiry ON sessions(expires_at);
         CREATE TABLE IF NOT EXISTS google_accounts (
           subject TEXT PRIMARY KEY,
           account_id TEXT NOT NULL UNIQUE REFERENCES accounts(id) ON DELETE CASCADE,
           google_only INTEGER NOT NULL CHECK (google_only IN (0,1))
         );
         CREATE TABLE IF NOT EXISTS administrator (
           singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
           account_id TEXT NOT NULL REFERENCES accounts(id)
         );
         CREATE TABLE IF NOT EXISTS t3_origins (
           origin TEXT PRIMARY KEY, label TEXT NOT NULL
         );",
    )?;
    db.execute_batch(journal::SCHEMA)?;
    let admin_code_hash = network
        .admin_setup_code
        .map(|code| {
            if !(32..=256).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(
                    "JARVIS_ADMIN_SETUP_CODE must contain 32–256 printable ASCII characters",
                );
            }
            Ok(Sha256::digest(code.as_bytes()).into())
        })
        .transpose()?;
    let cors = cors::layer(network.web_origins)?;
    let app = App(Arc::new(Inner {
        db: Mutex::new(db),
        auth_slot: Arc::new(Semaphore::new(1)),
        work_slots: Arc::new(Semaphore::new(2)),
        attempts: Mutex::new(Attempts::default()),
        request_slots: Semaphore::new(16),
        credential_origin: network.credential_origin.map(str::to_owned),
        public_origin: network.public_origin.map(str::to_owned),
        google: network
            .google_client_id
            .map(google::GoogleAuth::new)
            .transpose()?,
        registration,
        t3: t3::T3::new(network.t3_origins)?,
        tools: tools::Tools::new(network.openai_origin)?,
        admin_code_hash,
        netbird: network
            .netbird_socket
            .map(netbird::Client::new)
            .transpose()?,
    }));
    let api = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/v1/connection", get(connection))
        .route("/v1/account", get(account_status))
        .route("/v1/auth/register", post(register))
        .route("/v1/auth/login", post(login))
        .route("/v1/auth/logout", post(logout))
        .route("/v1/auth/google/nonce", post(google::nonce))
        .route("/v1/auth/google/exchange", post(google::exchange))
        .route("/v1/auth/google/finish", post(google::finish))
        .route("/v1/vault", get(get_vault).put(put_vault))
        .route(
            "/v1/journal",
            get(journal::summary)
                .post(journal::save)
                .delete(journal::clear)
                .layer(DefaultBodyLimit::max(journal::MAX_BODY)),
        )
        .route("/v1/t3", post(t3::execute))
        .route("/v1/tools", post(tools::execute))
        .route("/v1/admin", get(admin::overview))
        .route("/v1/admin/claim", post(admin::claim))
        .route("/v1/admin/t3", post(admin::add_t3).delete(admin::remove_t3))
        .route(
            "/v1/admin/netbird",
            get(admin::netbird_status).post(admin::netbird_join),
        )
        // The same empty 404 as axum's default, but explicit: merging in a router with the default
        // fallback, as main.rs does for the connection page, then keeps this one and its layers.
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(DefaultBodyLimit::max(MAX_BLOB + 1024))
        .layer(middleware::from_fn_with_state(app.clone(), limit_requests))
        .with_state(app);
    // Outermost, so that refusals from the layers inside carry the headers too and preflights
    // never take a request slot.
    Ok(match cors {
        Some(cors) => api.layer(cors),
        None => api,
    })
}

async fn connection(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "service": "jarvis-cloud",
        "registration": match &app.0.registration {
            Registration::Open => "open",
            Registration::Invite(_) => "invite",
            Registration::Closed => "closed",
        },
        "credential_origin": app.0.credential_origin,
        "public_origin": app.0.public_origin,
        "google_client_id": app.0.google.as_ref().map(google::GoogleAuth::client_id),
    }))
}

#[derive(Serialize)]
struct AccountStatus {
    google_linked: bool,
    administrator: bool,
    claim_available: bool,
}

async fn account_status(State(app): State<App>, headers: HeaderMap) -> Result<Json<AccountStatus>> {
    let token = bearer(&headers)?;
    app.blocking(move |state| {
        state.db(|db| {
            let account = owner(db, &token)?;
            let administrator = admin::administrator(db)?;
            let google_linked = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM google_accounts WHERE account_id = ?1)",
                [&account],
                |row| row.get(0),
            )?;
            Ok(Json(AccountStatus {
                google_linked,
                administrator: administrator.as_deref() == Some(account.as_str()),
                claim_available: administrator.is_none() && state.admin_code_hash.is_some(),
            }))
        })
    })
    .await
}

async fn limit_requests(State(app): State<App>, request: Request, next: Next) -> Result<Response> {
    let _permit = app
        .0
        .request_slots
        .try_acquire()
        .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "server_busy"))?;
    Ok(next.run(request).await)
}

impl App {
    async fn blocking<T: Send + 'static>(
        self,
        operation: impl FnOnce(&Inner) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self
            .0
            .work_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "server_busy"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation(&self.0)
        })
        .await
        .map_err(|_| internal())?
    }
}

impl Inner {
    fn db<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut db = self.db.lock().map_err(|_| internal())?;
        operation(&mut db)
    }
}

#[derive(Deserialize)]
struct Credentials {
    email: String,
    proof: String,
    invite: Option<String>,
}

#[derive(Serialize)]
struct Session {
    account_id: String,
    email: String,
    token: String,
    expires_at: i64,
}

async fn register(
    State(app): State<App>,
    Json(request): Json<Credentials>,
) -> Result<(StatusCode, Json<Session>)> {
    authenticate(app, request, true)
        .await
        .map(|session| (StatusCode::CREATED, Json(session)))
}

async fn login(State(app): State<App>, Json(request): Json<Credentials>) -> Result<Json<Session>> {
    authenticate(app, request, false).await.map(Json)
}

async fn authenticate(app: App, request: Credentials, register: bool) -> Result<Session> {
    let email = normalize_email(&request.email)?;
    let proof = parse_proof(&request.proof)?;
    if register {
        ensure_registration(&app.0.registration, request.invite.as_deref().unwrap_or(""))?;
    }
    let permit = app
        .0
        .auth_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "auth_busy"))?;
    if !app.0.attempts.lock().map_err(|_| internal())?.allow(&email) {
        return Err(Error(StatusCode::TOO_MANY_REQUESTS, "try_again_later"));
    }
    app.blocking(move |app| {
        let _permit = permit;
        if register {
            let hash = hash_password(&proof)?;
            let account_id = URL_SAFE_NO_PAD.encode(random::<18>()?);
            return app.db(|db| {
                let tx = db.transaction()?;
                let added = tx.execute(
                    "INSERT INTO accounts(id, email, password) VALUES(?1, ?2, ?3)
                     ON CONFLICT(email) DO NOTHING",
                    params![account_id, email, hash],
                )?;
                if added == 0 {
                    return Err(Error(StatusCode::CONFLICT, "account_exists"));
                }
                let session = create_session(&tx, account_id, email)?;
                tx.commit()?;
                Ok(session)
            });
        }
        let account: Option<(String, String)> = app.db(|db| {
            Ok(db
                .query_row(
                    "SELECT id, password FROM accounts WHERE email = ?1
                       AND NOT EXISTS (SELECT 1 FROM google_accounts
                         WHERE account_id = accounts.id AND google_only = 1)",
                    [&email],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })?;
        let hash = account
            .as_ref()
            .map_or(DUMMY_HASH, |entry| entry.1.as_str());
        let parsed = PasswordHash::new(hash).map_err(|_| internal())?;
        if Argon2::default().verify_password(&proof, &parsed).is_err() {
            return Err(unauthorized());
        }
        let (account_id, _) = account.ok_or_else(unauthorized)?;
        app.db(|db| create_session(db, account_id, email))
    })
    .await
}

fn parse_proof(proof: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(proof)
        .ok()
        .filter(|bytes| bytes.len() == 32)
        .ok_or(Error(StatusCode::BAD_REQUEST, "invalid_credentials"))
}

fn ensure_registration(registration: &Registration, invite: &str) -> Result<()> {
    match registration {
        Registration::Closed => Err(Error(StatusCode::FORBIDDEN, "registration_closed")),
        Registration::Invite(expected)
            if !bool::from(
                Sha256::digest(invite.as_bytes()).ct_eq(&Sha256::digest(expected.as_bytes())),
            ) =>
        {
            Err(Error(StatusCode::FORBIDDEN, "invalid_invite"))
        }
        _ => Ok(()),
    }
}

fn normalize_email(input: &str) -> Result<String> {
    let email = input.trim().to_ascii_lowercase();
    let valid = email.split_once('@').is_some_and(|(name, domain)| {
        !name.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_`{|}~".contains(&c))
            && domain
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
    });
    if email.len() > 254 || !valid {
        return Err(Error(StatusCode::BAD_REQUEST, "invalid_email"));
    }
    Ok(email)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| internal())?;
    Ok(bytes)
}

fn hash_password(proof: &[u8]) -> Result<String> {
    let salt = SaltString::encode_b64(&random::<16>()?).map_err(|_| internal())?;
    Argon2::default()
        .hash_password(proof, &salt)
        .map(|value| value.to_string())
        .map_err(|_| internal())
}

fn create_session(db: &Connection, account_id: String, email: String) -> Result<Session> {
    let token = URL_SAFE_NO_PAD.encode(random::<32>()?);
    let expires_at = now() + SESSION_SECONDS;
    db.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now()])?;
    db.execute(
        "INSERT INTO sessions(token_hash, account_id, expires_at) VALUES(?1, ?2, ?3)",
        params![
            Sha256::digest(token.as_bytes()).as_slice(),
            account_id,
            expires_at
        ],
    )?;
    Ok(Session {
        account_id,
        email,
        token,
        expires_at,
    })
}

fn bearer(headers: &HeaderMap) -> Result<[u8; 32]> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| {
            value.len() == 43
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        })
        .ok_or_else(unauthorized)?;
    Ok(Sha256::digest(token.as_bytes()).into())
}

fn owner(db: &Connection, token: &[u8; 32]) -> Result<String> {
    db.query_row(
        "SELECT account_id FROM sessions WHERE token_hash = ?1 AND expires_at > ?2",
        params![token.as_slice(), now()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(unauthorized)
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Result<StatusCode> {
    let token = bearer(&headers)?;
    app.blocking(move |app| {
        app.db(|db| {
            db.execute(
                "DELETE FROM sessions WHERE token_hash = ?1",
                [token.as_slice()],
            )?;
            Ok(StatusCode::NO_CONTENT)
        })
    })
    .await
}

#[derive(Serialize)]
struct Vault {
    revision: i64,
    blob: Option<String>,
}

#[derive(Deserialize)]
struct VaultUpdate {
    revision: i64,
    blob: String,
}

fn vault(db: &Connection, account_id: &str) -> Result<Vault> {
    Ok(db.query_row(
        "SELECT revision, blob FROM accounts WHERE id = ?1",
        [account_id],
        |row| {
            Ok(Vault {
                revision: row.get(0)?,
                blob: row.get(1)?,
            })
        },
    )?)
}

async fn get_vault(State(app): State<App>, headers: HeaderMap) -> Result<Json<Vault>> {
    let token = bearer(&headers)?;
    app.blocking(move |app| app.db(|db| vault(db, &owner(db, &token)?)))
        .await
        .map(Json)
}

async fn put_vault(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<VaultUpdate>,
) -> Result<Response> {
    let token = bearer(&headers)?;
    if request.revision < 0
        || request.blob.len() > MAX_BLOB
        || !URL_SAFE_NO_PAD
            .decode(&request.blob)
            .is_ok_and(|raw| raw.len() >= 29 && raw[0] == 1)
    {
        return Err(Error(StatusCode::BAD_REQUEST, "invalid_vault"));
    }
    app.blocking(move |app| {
        app.db(|db| {
            let account_id = owner(db, &token)?;
            let changed = db.execute(
                "UPDATE accounts SET revision = revision + 1, blob = ?1, updated_at = ?2
             WHERE id = ?3 AND revision = ?4",
                params![request.blob, now(), account_id, request.revision],
            )?;
            let status = if changed == 0 {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            Ok((status, Json(vault(db, &account_id)?)).into_response())
        })
    })
    .await
}
