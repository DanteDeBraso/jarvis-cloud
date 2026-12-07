//! Conversation journals: what was heard, said, called and returned in one voice conversation.
//! A phone uploads them only after its owner turned recording on, so the owner can study a
//! conversation afterwards. They are stored as sent, readable on the server.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use rusqlite::params;
use serde::Serialize;
use serde_json::Value;

use super::{App, Error, Result, bearer, now, owner};

/// Larger than the vault limit: a long conversation carries many tool results.
pub(super) const MAX_BODY: usize = 1024 * 1024;
const KEPT: i64 = 100;
const KEPT_SECONDS: i64 = 30 * 24 * 60 * 60;

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS journals (
       account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
       id TEXT NOT NULL,
       started_at INTEGER NOT NULL,
       received_at INTEGER NOT NULL,
       body TEXT NOT NULL,
       PRIMARY KEY (account_id, id)
     );";

#[derive(Serialize)]
pub(super) struct Summary {
    count: i64,
    /// When the newest conversation started, in milliseconds since the epoch.
    latest: Option<i64>,
}

/// Stores one conversation, replacing an earlier upload of the same one, and drops what is older
/// than the newest hundred or than thirty days.
pub(super) async fn save(
    State(app): State<App>,
    headers: HeaderMap,
    Json(journal): Json<Value>,
) -> Result<StatusCode> {
    let token = bearer(&headers)?;
    let id = journal
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| {
            (8..=64).contains(&id.len())
                && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        .map(str::to_owned);
    let started = journal
        .get("started")
        .and_then(Value::as_i64)
        .filter(|started| *started > 0);
    let (Some(id), Some(started), Some(Value::Array(_))) = (id, started, journal.get("entries"))
    else {
        return Err(Error(StatusCode::BAD_REQUEST, "journal_invalid"));
    };
    let body = journal.to_string();
    app.blocking(move |app| {
        app.db(|db| {
            let account = owner(db, &token)?;
            let tx = db.transaction()?;
            tx.execute(
                "INSERT INTO journals(account_id, id, started_at, received_at, body)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id, id) DO UPDATE SET started_at = excluded.started_at,
                   received_at = excluded.received_at, body = excluded.body",
                params![account, id, started, now(), body],
            )?;
            tx.execute(
                "DELETE FROM journals WHERE account_id = ?1 AND (received_at < ?2 OR id NOT IN (
                   SELECT id FROM journals WHERE account_id = ?1
                   ORDER BY started_at DESC, id LIMIT ?3))",
                params![account, now() - KEPT_SECONDS, KEPT],
            )?;
            tx.commit()?;
            Ok(StatusCode::NO_CONTENT)
        })
    })
    .await
}

pub(super) async fn summary(State(app): State<App>, headers: HeaderMap) -> Result<Json<Summary>> {
    let token = bearer(&headers)?;
    app.blocking(move |app| {
        app.db(|db| {
            let account = owner(db, &token)?;
            Ok(db.query_row(
                "SELECT COUNT(*), MAX(started_at) FROM journals WHERE account_id = ?1",
                [&account],
                |row| {
                    Ok(Json(Summary {
                        count: row.get(0)?,
                        latest: row.get(1)?,
                    }))
                },
            )?)
        })
    })
    .await
}

pub(super) async fn clear(State(app): State<App>, headers: HeaderMap) -> Result<StatusCode> {
    let token = bearer(&headers)?;
    app.blocking(move |app| {
        app.db(|db| {
            let account = owner(db, &token)?;
            db.execute("DELETE FROM journals WHERE account_id = ?1", [&account])?;
            Ok(StatusCode::NO_CONTENT)
        })
    })
    .await
}
