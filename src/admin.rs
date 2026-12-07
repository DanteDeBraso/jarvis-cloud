use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{App, Error, Inner, Result, bearer, netbird, owner, t3};

#[derive(Serialize)]
pub(super) struct Overview {
    administrator: bool,
    claim_available: bool,
    netbird_available: bool,
    origins: Vec<Origin>,
}

#[derive(Serialize)]
struct Origin {
    origin: String,
    label: String,
    removable: bool,
}

pub(super) fn administrator(db: &Connection) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT account_id FROM administrator WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

fn require_admin(db: &Connection, token: &[u8; 32]) -> Result<()> {
    let account = owner(db, token)?;
    if administrator(db)?.as_deref() == Some(account.as_str()) {
        Ok(())
    } else {
        Err(Error(StatusCode::FORBIDDEN, "administrator_required"))
    }
}

fn overview_for(state: &Inner, db: &Connection, account: &str) -> Result<Overview> {
    let admin = administrator(db)?;
    let is_admin = admin.as_deref() == Some(account);
    let mut result = Overview {
        administrator: is_admin,
        claim_available: admin.is_none() && state.admin_code_hash.is_some(),
        netbird_available: is_admin && state.netbird.is_some(),
        origins: Vec::new(),
    };
    if is_admin {
        result
            .origins
            .extend(state.t3.fixed_origins().map(|url| Origin {
                origin: url.to_string(),
                label: String::new(),
                removable: false,
            }));
        let mut entries = db.prepare("SELECT origin, label FROM t3_origins ORDER BY origin")?;
        let rows = entries.query_map([], |row| {
            Ok(Origin {
                origin: row.get(0)?,
                label: row.get(1)?,
                removable: true,
            })
        })?;
        for row in rows {
            let row = row?;
            if !result
                .origins
                .iter()
                .any(|fixed| fixed.origin == row.origin)
            {
                result.origins.push(row);
            }
        }
    }
    Ok(result)
}

pub(super) async fn overview(State(app): State<App>, headers: HeaderMap) -> Result<Json<Overview>> {
    let token = bearer(&headers)?;
    app.blocking(move |state| state.db(|db| overview_for(state, db, &owner(db, &token)?)))
        .await
        .map(Json)
}

#[derive(Deserialize)]
pub(super) struct Claim {
    setup_code: String,
}

pub(super) async fn claim(
    State(app): State<App>,
    headers: HeaderMap,
    Json(claim): Json<Claim>,
) -> Result<Json<Overview>> {
    let token = bearer(&headers)?;
    app.blocking(move |state| {
        state.db(|db| {
            let account = owner(db, &token)?;
            match administrator(db)? {
                Some(existing) if existing == account => return overview_for(state, db, &account),
                Some(_) => return Err(Error(StatusCode::CONFLICT, "administrator_already_set")),
                None => {}
            }
            let hash = state
                .admin_code_hash
                .ok_or(Error(StatusCode::FORBIDDEN, "administrator_setup_disabled"))?;
            let candidate: [u8; 32] = Sha256::digest(claim.setup_code.as_bytes()).into();
            if claim.setup_code.len() > 256 || !bool::from(hash.ct_eq(&candidate)) {
                return Err(Error(StatusCode::FORBIDDEN, "administrator_setup_invalid"));
            }
            db.execute(
                "INSERT INTO administrator(singleton, account_id) VALUES(1, ?1)",
                [&account],
            )?;
            overview_for(state, db, &account)
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub(super) struct T3Origin {
    origin: String,
}

pub(super) async fn add_t3(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<T3Origin>,
) -> Result<StatusCode> {
    let token = bearer(&headers)?;
    app.clone()
        .blocking(move |state| state.db(|db| require_admin(db, &token)))
        .await?;
    let origin = t3::configured_origin(body.origin.trim())?;
    let label = app.0.t3.probe(&origin).await?;
    if !app.0.t3.fixed_origins().any(|url| url == &origin) {
        app.blocking(move |state| {
            state.db(|db| {
                require_admin(db, &token)?;
                db.execute(
                    "INSERT INTO t3_origins(origin, label) VALUES(?1, ?2)
                 ON CONFLICT(origin) DO UPDATE SET label = excluded.label",
                    [origin.as_str(), &label],
                )?;
                Ok(())
            })
        })
        .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn remove_t3(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<T3Origin>,
) -> Result<StatusCode> {
    let token = bearer(&headers)?;
    app.blocking(move |state| {
        state.db(|db| {
            require_admin(db, &token)?;
            let url = t3::configured_origin(body.origin.trim())?;
            if state.t3.fixed_origins().any(|fixed| fixed == &url) {
                return Err(Error(StatusCode::CONFLICT, "t3_origin_fixed"));
            }
            db.execute("DELETE FROM t3_origins WHERE origin = ?1", [url.as_str()])?;
            Ok(StatusCode::NO_CONTENT)
        })
    })
    .await
}

pub(super) async fn netbird_status(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<netbird::Status>> {
    let token = bearer(&headers)?;
    app.clone()
        .blocking(move |state| state.db(|db| require_admin(db, &token)))
        .await?;
    Ok(Json(netbird_client(&app)?.status().await?))
}

pub(super) async fn netbird_join(
    State(app): State<App>,
    headers: HeaderMap,
    Json(join): Json<netbird::Join>,
) -> Result<Json<netbird::Status>> {
    let token = bearer(&headers)?;
    app.clone()
        .blocking(move |state| state.db(|db| require_admin(db, &token)))
        .await?;
    Ok(Json(netbird_client(&app)?.join(&join).await?))
}

fn netbird_client(app: &App) -> Result<&netbird::Client> {
    app.0.netbird.as_ref().ok_or(Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "netbird_not_configured",
    ))
}
