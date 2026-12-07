use std::path::Path;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jarvis_cloud::{NetworkConfig, Registration, router};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn request(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    json: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let body = match json {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 512 * 1024).await.unwrap();
    let value = if body.is_empty() {
        Value::Null
    } else {
        // A refusal from the framework itself, such as an oversized body, is plain text.
        serde_json::from_slice(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()))
    };
    (status, value)
}

fn credentials(email: &str, proof: u8) -> Value {
    json!({"email": email, "proof": URL_SAFE_NO_PAD.encode([proof; 32])})
}

async fn register(app: &Router, email: &str, proof: u8) -> Value {
    let (status, account) = request(
        app,
        Method::POST,
        "/v1/auth/register",
        None,
        Some(credentials(email, proof)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{account}");
    account
}

#[tokio::test]
async fn account_vaults_are_isolated_and_concurrent_writes_use_revisions() {
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig::default(),
    )
    .unwrap();
    let first = register(&app, "Alice@example.com", 1).await;
    let second = register(&app, "bob@example.com", 2).await;
    let a = first["token"].as_str().unwrap();
    let b = second["token"].as_str().unwrap();
    assert_ne!(first["account_id"], second["account_id"]);

    let update = |fill: u8| {
        let mut bytes = [fill; 32];
        bytes[0] = 1;
        json!({"revision": 0, "blob": URL_SAFE_NO_PAD.encode(bytes)})
    };
    let (left, right) = tokio::join!(
        request(&app, Method::PUT, "/v1/vault", Some(a), Some(update(3))),
        request(&app, Method::PUT, "/v1/vault", Some(a), Some(update(4))),
    );
    assert!(matches!(
        (left.0, right.0),
        (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
    ));
    assert_eq!(left.1, right.1);
    assert_eq!(left.1["revision"], 1);

    assert_eq!(
        request(&app, Method::GET, "/v1/vault", Some(b), None).await,
        (StatusCode::OK, json!({"revision": 0, "blob": null}))
    );
    assert_eq!(
        request(&app, Method::PUT, "/v1/vault", Some(b), Some(update(5)))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, Method::GET, "/v1/vault", Some(a), None)
            .await
            .1,
        left.1
    );
    assert_eq!(
        request(&app, Method::GET, "/v1/vault", None, None).await.0,
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        request(&app, Method::POST, "/v1/auth/logout", Some(a), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, Method::GET, "/v1/vault", Some(a), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _) = request(
        &app,
        Method::POST,
        "/v1/auth/login",
        None,
        Some(credentials("alice@example.com", 9)),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, relogin) = request(
        &app,
        Method::POST,
        "/v1/auth/login",
        None,
        Some(credentials(" ALICE@example.com ", 1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(relogin["account_id"], first["account_id"]);
    assert_eq!(
        request(
            &app,
            Method::GET,
            "/v1/vault",
            relogin["token"].as_str(),
            None
        )
        .await
        .1,
        left.1
    );
}

#[tokio::test]
async fn an_invitation_is_required_only_to_register() {
    let app = router(
        Path::new(":memory:"),
        Registration::Invite("example-invite-token".into()),
        NetworkConfig::default(),
    )
    .unwrap();
    let (status, discovery) = request(&app, Method::GET, "/v1/connection", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(discovery["registration"], "invite");
    let mut body = credentials("alice@example.com", 7);
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/auth/register",
            None,
            Some(body.clone())
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    body["invite"] = json!("example-invite-token");
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/auth/register",
            None,
            Some(body.clone())
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        request(&app, Method::POST, "/v1/auth/register", None, Some(body))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/auth/login",
            None,
            Some(credentials("alice@example.com", 7))
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn t3_pairs_reads_and_dispatches_on_the_configured_remote() {
    use axum::{
        Json,
        extract::{WebSocketUpgrade, ws::Message},
        http::{HeaderMap, Uri},
        routing::{get, post},
    };
    use futures_util::StreamExt;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let t3_requests = Arc::new(AtomicUsize::new(0));
    let counted = t3_requests.clone();
    let remote = Router::new()
        .route(
            "/oauth/token",
            post(move |headers: HeaderMap, body: String| async move {
                counted.fetch_add(1, Ordering::SeqCst);
                assert!(!headers.contains_key("authorization"));
                assert!(body.contains("subject_token=pairing-code"));
                assert!(body.contains("scope=orchestration%3Aread+orchestration%3Aoperate"));
                Json(json!({"access_token": "remote-token", "token_type": "Bearer",
                    "scope": "orchestration:read orchestration:operate"}))
            }),
        )
        .route(
            "/api/orchestration/shell",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer remote-token");
                assert_eq!(headers["x-t3-orchestration-protocol"], "2");
                Json(json!({"projects": [{"id":"p","title":"Example"}], "threads": [
                    {"id":"thread","title":"Fix build","status":"running","projectId":"p"},
                    {"id":"child","title":"Fix build","status":"running","projectId":"p","delegatedFrom":{}}
                ], "archivedThreads": [{"id":"archived","title":"Review","archivedAt":"2026-11-24"}]}))
            }),
        )
        .route(
            "/api/auth/websocket-ticket/rpc",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer remote-token");
                Json(json!({"ticket": "rpc-ticket"}))
            }),
        )
        .route(
            "/ws",
            get(|uri: Uri, ws: WebSocketUpgrade| async move {
                assert_eq!(uri.query(), Some("orchestrationProtocol=2&wsTicket=rpc-ticket"));
                ws.on_upgrade(|mut socket| async move {
                    let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                        panic!("Expected a T3 request");
                    };
                    let dispatch: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(dispatch["tag"], "orchestration.dispatchCommand");
                    assert_eq!(dispatch["payload"]["threadId"], "thread");
                    assert_eq!(dispatch["payload"]["text"], "Fix the build");
                    assert_eq!(dispatch["payload"]["dispatchMode"]["type"], "queue_after_active");
                    assert_eq!(dispatch["payload"]["commandId"], "01010101-0000-0000-0000-000000000000");
                    let id = &dispatch["id"];
                    let reply = json!({"_tag":"Exit", "requestId":id,"exit":{"_tag":"Success"}});
                    socket.send(Message::Text(reply.to_string().into())).await.unwrap();
                })
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, remote).await.unwrap() });
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig {
            t3_origins: &address,
            ..NetworkConfig::default()
        },
    )
    .unwrap();
    let session = register(&app, "remote@example.test", 1).await;
    let token = session["token"].as_str().unwrap();

    let pair = |origin: &str| json!({"origin": origin, "action": "pair", "write": true, "code": "pairing-code"});
    assert_eq!(
        request(&app, Method::POST, "/v1/t3", None, Some(pair(&address)))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let denied = request(
        &app,
        Method::POST,
        "/v1/t3",
        Some(token),
        Some(pair(&address.replace("127.0.0.1", "localhost"))),
    )
    .await;
    assert_eq!(
        denied,
        (StatusCode::FORBIDDEN, json!({"error":"t3_origin_denied"}))
    );
    assert_eq!(t3_requests.load(Ordering::SeqCst), 0);

    let paired = request(
        &app,
        Method::POST,
        "/v1/t3",
        Some(token),
        Some(pair(&address)),
    )
    .await;
    assert_eq!(paired, (StatusCode::OK, json!({"token":"remote-token"})));
    let threads =
        json!({"origin": address, "action":"threads", "token":"remote-token","filter":"example"});
    assert_eq!(
        request(&app, Method::POST, "/v1/t3", Some(token), Some(threads)).await,
        (
            StatusCode::OK,
            json!({"threads":[{"id":"thread","title":"Fix build","project":"Example","status":"running"}]})
        )
    );
    let status =
        json!({"origin": address, "action":"status","token":"remote-token","thread_id":"archived"});
    assert_eq!(
        request(&app, Method::POST, "/v1/t3", Some(token), Some(status)).await,
        (
            StatusCode::OK,
            json!({"id":"archived","title":"Review","status":"archived"})
        )
    );
    let send = json!({"origin": address, "action":"send","token":"remote-token","thread_id":"thread","message":"Fix the build",
        "command_id":"01010101-0000-0000-0000-000000000000", "message_id":"02020202-0000-0000-0000-000000000000"});
    assert_eq!(
        request(&app, Method::POST, "/v1/t3", Some(token), Some(send)).await,
        (StatusCode::OK, json!({"sent":true}))
    );
    upstream.abort();
}

#[tokio::test]
async fn t3_never_follows_an_upstream_redirect_with_the_pairing_code() {
    use axum::{response::Redirect, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let redirected = Arc::new(AtomicUsize::new(0));
    let target = redirected.clone();
    let upstream = Router::new()
        .route(
            "/oauth/token",
            post(|| async { Redirect::temporary("/internal") }),
        )
        .route(
            "/internal",
            post(move || async move {
                target.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig {
            t3_origins: &address,
            ..NetworkConfig::default()
        },
    )
    .unwrap();
    let session = register(&app, "redirect@example.test", 1).await;
    let body = json!({"origin":address,"action":"pair","code":"sensitive-fixture","write":false});
    let response = request(
        &app,
        Method::POST,
        "/v1/t3",
        session["token"].as_str(),
        Some(body),
    )
    .await;
    assert_eq!(response.0, StatusCode::BAD_GATEWAY);
    assert_eq!(redirected.load(Ordering::SeqCst), 0);
    fixture.abort();
}

#[tokio::test]
async fn administrator_can_change_t3_origins_and_changes_survive_restart() {
    use axum::{Json, routing::get};
    let upstream = Router::new()
        .route("/.well-known/t3/environment", get(|| async {
            Json(json!({"environmentId":"fixture-env","label":"Private T3","serverVersion":"0.1.11",
                "orchestrationProtocolVersion":2}))
        }))
        .route("/api/orchestration/shell", get(|| async {
            Json(json!({"threads":[]}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let file = data.path().join("test.sqlite3");
    let setup = "integration-bootstrap-1234567890-alphabet";
    let app = router(
        &file,
        Registration::Open,
        NetworkConfig {
            admin_setup_code: Some(setup),
            ..NetworkConfig::default()
        },
    )
    .unwrap();
    let first = register(&app, "admin@example.test", 1).await;
    let second = register(&app, "ordinary@example.test", 2).await;
    let admin = first["token"].as_str();
    let ordinary = second["token"].as_str();
    assert_eq!(
        request(&app, Method::GET, "/v1/account", None, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, enrollment) = request(&app, Method::GET, "/v1/account", admin, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(enrollment["claim_available"], true);
    assert_eq!(enrollment["google_linked"], false);
    let address = json!({"origin":origin});
    let claim = json!({"setup_code":setup});
    let threads = json!({"action":"threads", "origin":origin, "token":"remote-token", "filter":""});

    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/claim",
            None,
            Some(claim.clone())
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/claim",
            ordinary,
            Some(json!({"setup_code":"wrong"}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/claim",
            admin,
            Some(claim.clone())
        )
        .await
        .0,
        StatusCode::OK
    );
    for (token, expected) in [(admin, true), (ordinary, false)] {
        let (status, capabilities) = request(&app, Method::GET, "/v1/account", token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(capabilities["administrator"], expected);
        assert_eq!(capabilities["claim_available"], false);
    }
    assert_eq!(
        request(&app, Method::POST, "/v1/admin/claim", ordinary, Some(claim))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/t3",
            ordinary,
            Some(address.clone())
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/t3",
            ordinary,
            Some(threads.clone())
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/t3",
            admin,
            Some(address.clone())
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    drop(app);

    let app = router(&file, Registration::Closed, NetworkConfig::default()).unwrap();
    let admin_view = request(&app, Method::GET, "/v1/admin", admin, None).await.1;
    assert_eq!(admin_view["administrator"], true);
    assert_eq!(admin_view["origins"][0]["label"], "Private T3");
    assert_eq!(
        request(&app, Method::GET, "/v1/admin", ordinary, None)
            .await
            .1["origins"],
        json!([])
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/t3",
            ordinary,
            Some(threads.clone())
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, Method::DELETE, "/v1/admin/t3", admin, Some(address))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, Method::POST, "/v1/t3", ordinary, Some(threads))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    fixture.abort();
}

#[tokio::test]
async fn netbird_enrollment_is_forwarded_only_for_the_administrator() {
    use axum::{Json, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let data = tempfile::tempdir().unwrap();
    let socket = data.path().join("bridge.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let enrollments = Arc::new(AtomicUsize::new(0));
    let watched = enrollments.clone();
    let bridge = Router::new().route(
        "/network",
        post(move |Json(body): Json<Value>| async move {
            watched.fetch_add(1, Ordering::SeqCst);
            assert_eq!(body["setup_key"], "fixture-key-123456789");
            assert_eq!(body["management_url"], "https://private-net.example.test");
            Json(
                json!({"connected":true,"state":"Connected","address":"100.90.0.1/16",
            "management_url":"https://private-net.example.test"}),
            )
        }),
    );
    let fixture = tokio::spawn(async move { axum::serve(listener, bridge).await.unwrap() });
    let setup = "integration-bootstrap-1234567890-alphabet";
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig {
            admin_setup_code: Some(setup),
            netbird_socket: Some(&socket),
            ..NetworkConfig::default()
        },
    )
    .unwrap();
    let first = register(&app, "netbird-admin@example.test", 1).await;
    let second = register(&app, "netbird-user@example.test", 2).await;
    let admin = first["token"].as_str();
    let ordinary = second["token"].as_str();
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/claim",
            admin,
            Some(json!({"setup_code":setup}))
        )
        .await
        .0,
        StatusCode::OK
    );
    let join = json!({"setup_key":"fixture-key-123456789", "management_url":"https://private-net.example.test"});
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/v1/admin/netbird",
            ordinary,
            Some(join.clone())
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(enrollments.load(Ordering::SeqCst), 0);
    let (status, response) =
        request(&app, Method::POST, "/v1/admin/netbird", admin, Some(join)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["address"], "100.90.0.1/16");
    assert!(response.get("setup_key").is_none());
    assert_eq!(enrollments.load(Ordering::SeqCst), 1);
    fixture.abort();
}

fn journal(id: &str, started: i64, said: &str) -> Value {
    json!({"id": id, "started": started, "model": "gpt-realtime",
        "entries": [{"t": 0, "k": "open"}, {"t": 900, "k": "user", "text": said}]})
}

#[tokio::test]
async fn a_conversation_journal_is_kept_for_its_account_until_the_owner_deletes_it() {
    let data = tempfile::tempdir().unwrap();
    let file = data.path().join("test.sqlite3");
    let app = router(&file, Registration::Open, NetworkConfig::default()).unwrap();
    let first = register(&app, "alice@example.com", 1).await;
    let second = register(&app, "bob@example.com", 2).await;
    let a = first["token"].as_str().unwrap();
    let b = second["token"].as_str().unwrap();
    let id = "0b0f6a52-6f0e-4c58-9f5e-0a5f3f1f7c11";
    let post = |token, body| request(&app, Method::POST, "/v1/journal", token, Some(body));
    let summary = |token| request(&app, Method::GET, "/v1/journal", Some(token), None);

    assert_eq!(
        post(None, journal(id, 1_000, "привіт")).await.0,
        StatusCode::UNAUTHORIZED
    );
    for invalid in [
        json!({"id": id, "started": 1_000}),
        json!({"id": "../etc", "started": 1_000, "entries": []}),
        json!({"id": id, "started": "now", "entries": []}),
    ] {
        assert_eq!(
            post(Some(a), invalid.clone()).await,
            (StatusCode::BAD_REQUEST, json!({"error": "journal_invalid"})),
            "{invalid}"
        );
    }
    assert_eq!(
        summary(a).await,
        (StatusCode::OK, json!({"count": 0, "latest": null}))
    );

    // The same conversation sent again replaces the earlier upload.
    assert_eq!(
        post(Some(a), journal(id, 1_000, "привіт")).await.0,
        StatusCode::NO_CONTENT
    );
    let complete = journal(id, 1_000, "який статус треду?");
    assert_eq!(
        post(Some(a), complete.clone()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(Some(a), journal("second-conversation", 2_000, "дякую"))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(summary(a).await.1, json!({"count": 2, "latest": 2_000}));
    // What the owner later reads on the server is the conversation as the phone sent it.
    let stored: String = rusqlite::Connection::open(&file)
        .unwrap()
        .query_row("SELECT body FROM journals WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), complete);

    // Another account neither sees these conversations nor deletes them, even with the same id.
    assert_eq!(summary(b).await.1, json!({"count": 0, "latest": null}));
    assert_eq!(
        post(Some(b), journal(id, 3_000, "hello")).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, Method::DELETE, "/v1/journal", Some(b), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(summary(b).await.1, json!({"count": 0, "latest": null}));
    assert_eq!(summary(a).await.1, json!({"count": 2, "latest": 2_000}));

    assert_eq!(
        request(&app, Method::DELETE, "/v1/journal", Some(a), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(summary(a).await.1, json!({"count": 0, "latest": null}));
}

#[tokio::test]
async fn the_journal_takes_a_long_conversation_and_keeps_only_the_newest_hundred() {
    let data = tempfile::tempdir().unwrap();
    let file = data.path().join("test.sqlite3");
    let app = router(&file, Registration::Open, NetworkConfig::default()).unwrap();
    let account = register(&app, "alice@example.com", 1).await;
    let token = account["token"].as_str().unwrap();
    let post = |body| request(&app, Method::POST, "/v1/journal", Some(token), Some(body));

    // Longer than a vault may be, as a conversation with many tool results is.
    let long = "щ".repeat(200 * 1024);
    assert_eq!(
        post(journal("conversation-000", 1, &long)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(journal("conversation-big", 1, &"щ".repeat(600 * 1024)))
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    for number in 1..=100 {
        let id = format!("conversation-{number:03}");
        assert_eq!(
            post(journal(&id, number + 1, "ще одна")).await.0,
            StatusCode::NO_CONTENT
        );
    }
    let db = rusqlite::Connection::open(&file).unwrap();
    let (count, oldest): (i64, String) = db
        .query_row("SELECT COUNT(*), MIN(id) FROM journals", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!((count, oldest.as_str()), (100, "conversation-001"));
}

const WEB: &str = "https://web.example.test";

/// What a page on `origin` sends, answered with the status and the response headers.
async fn from_page(
    app: &Router,
    origin: &str,
    request: axum::http::request::Builder,
    body: Option<Value>,
) -> (StatusCode, HeaderMap) {
    let request = request.header("origin", origin);
    let request = match body {
        Some(value) => request
            .header("content-type", "application/json")
            .body(Body::from(value.to_string())),
        None => request.body(Body::empty()),
    };
    let response = app.clone().oneshot(request.unwrap()).await.unwrap();
    (response.status(), response.headers().clone())
}

fn preflight(path: &str, method: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(Method::OPTIONS)
        .uri(path)
        .header("access-control-request-method", method)
        .header(
            "access-control-request-headers",
            "authorization,content-type",
        )
}

fn call(method: Method, path: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(path)
}

fn allowed_origin(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("access-control-allow-origin")
        .map(|value| value.to_str().unwrap())
}

fn listed(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .flat_map(|value| value.to_str().unwrap().split(','))
        .map(|item| item.trim().to_ascii_lowercase())
        .collect()
}

#[tokio::test]
async fn listed_browser_origins_may_call_the_api_and_read_its_refusals() {
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig {
            // Written the way people paste it; browsers send the serialized form.
            web_origins: " HTTPS://Web.Example.test/ , http://localhost:5173,",
            ..NetworkConfig::default()
        },
    )
    .unwrap();

    let (status, headers) = from_page(&app, WEB, preflight("/v1/vault", "PUT"), None).await;
    assert!(status.is_success(), "{status}");
    assert_eq!(allowed_origin(&headers), Some(WEB));
    for method in ["get", "post", "put", "delete", "options"] {
        assert!(
            listed(&headers, "access-control-allow-methods").contains(&method.to_owned()),
            "{method}: {headers:?}"
        );
    }
    assert_eq!(
        listed(&headers, "access-control-allow-headers"),
        ["authorization", "content-type"]
    );
    assert!(!headers.contains_key("access-control-allow-credentials"));

    let (status, headers) = from_page(
        &app,
        "http://localhost:5173",
        call(Method::POST, "/v1/auth/register"),
        Some(credentials("web@example.test", 1)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(allowed_origin(&headers), Some("http://localhost:5173"));
    assert!(listed(&headers, "vary").contains(&"origin".to_owned()));

    // A page has to read why a call failed, whether a handler or the router refused it.
    for (path, refused) in [
        ("/v1/vault", StatusCode::UNAUTHORIZED),
        ("/v1/missing", StatusCode::NOT_FOUND),
    ] {
        let (status, headers) = from_page(&app, WEB, call(Method::GET, path), None).await;
        assert_eq!(status, refused, "{path}");
        assert_eq!(allowed_origin(&headers), Some(WEB), "{path}");
    }

    // Origins match exactly: scheme, host and port.
    for stranger in [
        "https://other.example.test",
        "http://web.example.test",
        "http://localhost:3000",
    ] {
        let (status, headers) =
            from_page(&app, stranger, call(Method::GET, "/v1/connection"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(allowed_origin(&headers), None, "{stranger}");
        let (_, headers) = from_page(&app, stranger, preflight("/v1/vault", "PUT"), None).await;
        assert_eq!(allowed_origin(&headers), None, "{stranger}");
    }
}

#[tokio::test]
async fn without_web_origins_the_api_sends_no_cors_headers() {
    let app = router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig::default(),
    )
    .unwrap();
    let (status, headers) = from_page(&app, WEB, preflight("/v1/vault", "PUT"), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(allowed_origin(&headers), None);
    let (status, headers) = from_page(&app, WEB, call(Method::GET, "/v1/connection"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .keys()
            .all(|name| !name.as_str().starts_with("access-control-")),
        "{headers:?}"
    );
}

#[tokio::test]
async fn web_origins_must_be_https_except_on_the_developers_machine() {
    let start = |web_origins: &str| {
        router(
            Path::new(":memory:"),
            Registration::Open,
            NetworkConfig {
                web_origins,
                ..NetworkConfig::default()
            },
        )
    };
    for accepted in [
        "",
        "https://web.example.test:8443",
        "http://localhost, http://127.0.0.1:5173, https://localhost:4443",
    ] {
        assert!(start(accepted).is_ok(), "{accepted}");
    }
    for refused in [
        "http://web.example.test",
        "http://192.168.1.20:5173",
        "https://web.example.test/app",
        "https://web.example.test/?page=1",
        "https://user@web.example.test",
        "web.example.test",
        "*",
        "null",
        "https://web.example.test, http://other.example.test",
    ] {
        assert!(start(refused).is_err(), "{refused}");
    }
}
