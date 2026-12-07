use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordVerifier, password_hash::PasswordHash};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{
    App, Error, Inner, Result, Session, bearer, create_session, ensure_registration, hash_password,
    internal, normalize_email, owner, parse_proof, random,
};

const EXCHANGE_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING: usize = 256;

#[derive(Clone)]
struct Grant {
    subject: String,
    email: String,
    account: Option<String>,
    expires: Instant,
}

#[derive(Default)]
struct Pending {
    nonces: HashMap<String, Instant>,
    grants: HashMap<String, Grant>,
}

impl Pending {
    fn cleanup(&mut self) {
        let now = Instant::now();
        self.nonces.retain(|_, expires| *expires > now);
        self.grants.retain(|_, grant| grant.expires > now);
    }

    fn has_room(&self) -> bool {
        self.nonces.len() + self.grants.len() < MAX_PENDING
    }
}

pub(super) struct GoogleAuth {
    client_id: String,
    client: reqwest::Client,
    pending: Mutex<Pending>,
    keys: tokio::sync::Mutex<Option<(Instant, Vec<GoogleKey>)>>,
}

#[derive(Deserialize)]
struct GoogleKey {
    kid: String,
    kty: String,
    alg: String,
    n: String,
    e: String,
}

#[derive(Deserialize)]
struct KeySet {
    keys: Vec<GoogleKey>,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    email: String,
    email_verified: bool,
    nonce: String,
}

impl GoogleAuth {
    pub(super) fn new(client_id: &str) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        if !client_id.ends_with(".apps.googleusercontent.com")
            || client_id.len() > 200
            || !client_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
        {
            return Err("JARVIS_GOOGLE_CLIENT_ID must be a Google OAuth web client ID".into());
        }
        Ok(Self {
            client_id: client_id.to_owned(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            pending: Mutex::new(Pending::default()),
            keys: tokio::sync::Mutex::new(None),
        })
    }

    pub(super) fn client_id(&self) -> &str {
        &self.client_id
    }

    async fn verify(&self, token: &str, nonce: &str) -> Result<Claims> {
        if token.len() > 8192 {
            return Err(rejected());
        }
        let header = decode_header(token).map_err(|_| rejected())?;
        let kid = header
            .kid
            .filter(|id| id.len() <= 128)
            .ok_or_else(rejected)?;
        if header.alg != Algorithm::RS256 {
            return Err(rejected());
        }
        let key = self.key(&kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.client_id]);
        validation.set_issuer(&["accounts.google.com", "https://accounts.google.com"]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let claims = decode::<Claims>(token, &key, &validation)
            .map_err(|_| rejected())?
            .claims;
        if claims.sub.is_empty()
            || claims.sub.len() > 255
            || claims.nonce != nonce
            || !claims.email_verified
        {
            return Err(rejected());
        }
        Ok(claims)
    }

    async fn key(&self, id: &str) -> Result<DecodingKey> {
        let mut cache = self.keys.lock().await;
        if cache
            .as_ref()
            .is_none_or(|(expires, _)| *expires <= Instant::now())
        {
            let response = self
                .client
                .get("https://www.googleapis.com/oauth2/v3/certs")
                .send()
                .await
                .map_err(|_| unavailable())?
                .error_for_status()
                .map_err(|_| unavailable())?;
            let lifetime = response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    value
                        .split(',')
                        .find_map(|part| part.trim().strip_prefix("max-age=")?.parse::<u64>().ok())
                })
                .unwrap_or(3600)
                .clamp(1, 86_400);
            let set = response.json::<KeySet>().await.map_err(|_| unavailable())?;
            *cache = Some((Instant::now() + Duration::from_secs(lifetime), set.keys));
        }
        let key = cache
            .as_ref()
            .and_then(|(_, keys)| {
                keys.iter()
                    .find(|key| key.kid == id && key.alg == "RS256" && key.kty == "RSA")
            })
            .ok_or_else(rejected)?;
        DecodingKey::from_rsa_components(&key.n, &key.e).map_err(|_| unavailable())
    }
}

fn enabled(app: &Inner) -> Result<&GoogleAuth> {
    app.google.as_ref().ok_or(Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "google_not_configured",
    ))
}

fn unavailable() -> Error {
    Error(StatusCode::BAD_GATEWAY, "google_unavailable")
}

fn rejected() -> Error {
    Error(StatusCode::UNAUTHORIZED, "google_token_rejected")
}

fn expired() -> Error {
    Error(StatusCode::UNAUTHORIZED, "google_session_expired")
}

fn pending_full() -> Error {
    Error(StatusCode::TOO_MANY_REQUESTS, "try_again_later")
}

#[derive(Serialize)]
pub(super) struct Nonce {
    nonce: String,
    client_id: String,
}

pub(super) async fn nonce(State(app): State<App>) -> Result<Json<Nonce>> {
    let google = enabled(&app.0)?;
    let nonce = URL_SAFE_NO_PAD.encode(random::<32>()?);
    let mut pending = google.pending.lock().map_err(|_| internal())?;
    pending.cleanup();
    if !pending.has_room() {
        return Err(pending_full());
    }
    pending
        .nonces
        .insert(nonce.clone(), Instant::now() + EXCHANGE_TTL);
    Ok(Json(Nonce {
        nonce,
        client_id: google.client_id.clone(),
    }))
}

#[derive(Deserialize)]
pub(super) struct Token {
    nonce: String,
    id_token: String,
}

#[derive(Serialize)]
pub(super) struct Exchange {
    linked: bool,
    ticket: Option<String>,
    email: Option<String>,
    new_account: bool,
    invite_required: bool,
}

pub(super) async fn exchange(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<Token>,
) -> Result<Json<Exchange>> {
    let google = enabled(&app.0)?;
    {
        let mut pending = google.pending.lock().map_err(|_| internal())?;
        pending.cleanup();
        pending.nonces.remove(&request.nonce).ok_or_else(expired)?;
    }
    let claims = google.verify(&request.id_token, &request.nonce).await?;
    let email = normalize_email(&claims.email)?;
    let subject = claims.sub;
    if headers.contains_key(header::AUTHORIZATION) {
        let token = bearer(&headers)?;
        return app.blocking(move |app| app.db(|db| {
            let id = owner(db, &token)?;
            let account_email: String = db.query_row(
                "SELECT email FROM accounts WHERE id = ?1", [&id], |row| row.get(0),
            )?;
            if account_email != email {
                return Err(Error(StatusCode::CONFLICT, "google_wrong_account"));
            }
            db.execute("INSERT INTO google_accounts(subject, account_id, google_only) VALUES (?1, ?2, 0)
                ON CONFLICT DO NOTHING", params![subject, id])?;
            let linked: Option<String> = db.query_row("SELECT account_id FROM google_accounts WHERE subject = ?1",
                [&subject], |row| row.get(0)).optional()?;
            if linked.as_deref() != Some(id.as_str()) {
                return Err(Error(StatusCode::CONFLICT, "google_already_linked"));
            }
            Ok(Json(Exchange { linked: true, ticket: None, email: None, new_account: false, invite_required: false }))
        })).await;
    }

    app.blocking(move |app| {
        let (account, email) = app.db(|db| {
            let linked: Option<(String, String)> = db
                .query_row(
                    "SELECT accounts.id, accounts.email FROM google_accounts
                   JOIN accounts ON accounts.id = google_accounts.account_id WHERE subject = ?1",
                    [&subject],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((id, account_email)) = linked {
                return Ok((Some(id), account_email));
            }
            let collision = db
                .query_row("SELECT 1 FROM accounts WHERE email = ?1", [&email], |_| {
                    Ok(())
                })
                .optional()?
                .is_some();
            if collision {
                return Err(Error(StatusCode::CONFLICT, "google_link_required"));
            }
            if matches!(app.registration, crate::Registration::Closed) {
                return Err(Error(StatusCode::FORBIDDEN, "registration_closed"));
            }
            Ok((None, email))
        })?;
        let ticket = URL_SAFE_NO_PAD.encode(random::<32>()?);
        let new_account = account.is_none();
        let mut pending = enabled(app)?.pending.lock().map_err(|_| internal())?;
        pending.cleanup();
        if !pending.has_room() {
            return Err(pending_full());
        }
        pending.grants.insert(
            ticket.clone(),
            Grant {
                subject,
                email: email.clone(),
                account,
                expires: Instant::now() + EXCHANGE_TTL,
            },
        );
        Ok(Json(Exchange {
            linked: false,
            ticket: Some(ticket),
            email: Some(email),
            new_account,
            invite_required: new_account
                && matches!(app.registration, crate::Registration::Invite(_)),
        }))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct Finish {
    ticket: String,
    proof: String,
    invite: Option<String>,
}

pub(super) async fn finish(
    State(app): State<App>,
    Json(request): Json<Finish>,
) -> Result<Json<Session>> {
    let proof = parse_proof(&request.proof)?;
    let permit = app
        .0
        .auth_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::SERVICE_UNAVAILABLE, "auth_busy"))?;
    app.blocking(move |app| {
        let _permit = permit;
        let google = enabled(app)?;
        let grant = {
            let mut pending = google.pending.lock().map_err(|_| internal())?;
            pending.cleanup();
            pending.grants.remove(&request.ticket).ok_or_else(expired)?
        };
        let result = (|| {
            if !app.attempts.lock().map_err(|_| internal())?.allow(&grant.email) {
                return Err(pending_full());
            }
            if let Some(id) = &grant.account {
                let hash: String = app.db(|db| Ok(db.query_row(
                    "SELECT password FROM accounts WHERE id = ?1", [id], |row| row.get(0),
                )?))?;
                let parsed = PasswordHash::new(&hash).map_err(|_| internal())?;
                Argon2::default().verify_password(&proof, &parsed)
                    .map_err(|_| Error(StatusCode::FORBIDDEN, "google_vault_wrong"))?;
                return app.db(|db| create_session(db, id.clone(), grant.email.clone()));
            }
            ensure_registration(&app.registration, request.invite.as_deref().unwrap_or(""))?;
            let id = URL_SAFE_NO_PAD.encode(random::<18>()?);
            let hash = hash_password(&proof)?;
            app.db(|db| {
                let transaction = db.transaction()?;
                let inserted = transaction.execute(
                    "INSERT INTO accounts(id, email, password) VALUES(?1, ?2, ?3) ON CONFLICT(email) DO NOTHING",
                    params![id, grant.email, hash],
                )?;
                if inserted == 0 {
                    return Err(Error(StatusCode::CONFLICT, "account_exists"));
                }
                transaction.execute(
                    "INSERT INTO google_accounts(subject, account_id, google_only) VALUES(?1, ?2, 1)",
                    params![grant.subject, id],
                )?;
                let session = create_session(&transaction, id, grant.email.clone())?;
                transaction.commit()?;
                Ok(session)
            })
        })();
        if result.is_err() && grant.expires > Instant::now() {
            let mut pending = google.pending.lock().map_err(|_| internal())?;
            if pending.has_room() {
                pending.grants.insert(request.ticket, grant);
            }
        }
        result.map(Json)
    }).await
}
