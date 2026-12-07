//! The tool gateway against a stand-in T3 Code machine (MCP over HTTP) and a stand-in Decisions API.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jarvis_cloud::{NetworkConfig, Registration, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const OPENAI_KEY: &str = "sk-test-0123456789abcdef";

async fn tools(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/tools")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn register(app: &Router, email: &str) -> String {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/auth/register")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"email": email, "proof": URL_SAFE_NO_PAD.encode([7u8; 32])}).to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A T3 Code machine reduced to what the gateway uses: MCP with the real tool list, and the
/// message path the apps use for sending.
#[derive(Clone)]
struct Machine {
    token: &'static str,
    threads: Arc<Vec<Value>>,
    projects: Arc<Vec<Value>>,
    /// The machine's own environment; empty for a T3 Code that cannot list links.
    environment: &'static str,
    /// Machines linked to this one: the link as T3 reports it, then that machine's threads and projects.
    linked: Arc<Vec<(Value, Value, Value)>>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    sent: Arc<Mutex<Vec<Value>>>,
    /// Requests that reached the machine, accepted or not.
    asked: Arc<AtomicUsize>,
}

impl Machine {
    fn called(&self, tool: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.0 == tool)
            .map(|call| call.1.clone())
            .collect()
    }

    fn answer(&self, tool: &str, args: &Value) -> Option<Value> {
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase()
        };
        // Like T3: a tool told an environment answers for that linked machine.
        let (threads, projects): (&[Value], &[Value]) =
            match args.get("environmentId").and_then(Value::as_str) {
                Some(environment) => {
                    let (_, threads, projects) = self
                        .linked
                        .iter()
                        .find(|(link, _, _)| link["environmentId"] == environment)?;
                    (threads.as_array()?, projects.as_array()?)
                }
                None => (&self.threads, &self.projects),
            };
        // Like T3: a project narrows the rows, and helper threads can be left out.
        let titled = |needle: &str| -> Vec<Value> {
            threads
                .iter()
                .filter(|thread| {
                    thread["title"]
                        .as_str()
                        .unwrap()
                        .to_lowercase()
                        .contains(needle)
                        && (args.get("projectId").is_none()
                            || thread["projectId"] == args["projectId"])
                        && (args.get("includeSubagents") != Some(&json!(false))
                            || thread.get("relationshipToParent").is_none())
                })
                .cloned()
                .collect()
        };
        Some(match tool {
            "t3_thread_list" => {
                // Like T3: newest first by `updatedAt`, and no more rows than asked for.
                let mut rows = titled(&text("titleContains"));
                rows.sort_by(|left, right| {
                    right["updatedAt"].as_str().cmp(&left["updatedAt"].as_str())
                });
                let total = rows.len();
                rows.truncate(args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize);
                json!({"threads": rows, "total": total, "nextCursor": null})
            }
            "t3_thread_search" => {
                json!({"matches": if text("query") == "postgres" { titled("payments") } else { Vec::new() }})
            }
            "t3_thread_read" => {
                let thread = threads
                    .iter()
                    .find(|thread| thread["threadId"] == args["threadId"])?;
                // T3 returns a page oldest first; without a position it would start at the first message.
                assert_eq!(args["beforePosition"], 2_000_000_000u64);
                // Like T3, a text longer than the caller asked for is cut and marked.
                let reply = thread["reply"].as_str().unwrap_or("All 42 tests pass now.");
                let limit = args["maxCharsPerItem"].as_u64().unwrap() as usize;
                let shown: String = reply.chars().take(limit).collect();
                // Like T3: the latest run comes with the thread; a fixture names its end as `ran`.
                let runs: Vec<Value> = thread
                    .get("ran")
                    .map(|at| json!({"ordinal": 1, "status": "completed", "completedAt": at}))
                    .into_iter()
                    .collect();
                json!({"thread": thread, "hasMore": false, "recentRuns": runs, "items": [
                    {"type": "assistant_message", "status": "completed", "text": "Looking into it."},
                    {"type": "user_message", "status": "completed", "text": "Run the tests again"},
                    {"type": "assistant_message", "status": "completed", "text": shown,
                        "textTruncated": reply.chars().count() > limit, "itemId": "turn-item:provider:x:native-item:1"}]})
            }
            "list_scheduled_tasks" => json!({"tasks": (1..=12).map(|n| json!({
                "scheduledTaskId": format!("scheduled-task-0000000000000{n:02}"), "title": format!("Nightly job {n}"), "enabled": true})).collect::<Vec<_>>()}),
            "t3_project_list" => json!({"projects": projects}),
            "t3_environment_links" if !self.environment.is_empty() => json!({
                "environmentId": self.environment,
                "links": self.linked.iter().map(|(link, _, _)| link.clone()).collect::<Vec<_>>()}),
            "t3_thread_send" => {
                threads
                    .iter()
                    .find(|thread| thread["threadId"] == args["threadId"])?;
                json!({"status": "queued"})
            }
            "set_issue_state" => json!({"issue": {"title": "Login fails", "state": args["state"]}}),
            "list_issues" => {
                json!({"issues": [{"key": "ENG-12", "title": "Login fails", "state": "open"}]})
            }
            "t3_pending_request" => json!({"requests": []}),
            "t3_thread_interrupt" => json!({"interrupted": true}),
            "run_scheduled_task_now" => json!({"started": true}),
            _ => return None,
        })
    }
}

async fn mcp(
    State(machine): State<Machine>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    machine.asked.fetch_add(1, Ordering::SeqCst);
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some(&format!("Bearer {}", machine.token))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let reply =
        |result: Value| Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
    match message["method"].as_str().unwrap_or_default() {
        "initialize" => {
            assert!(!headers.contains_key("mcp-session-id"));
            let result = json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "T3 Code", "version": "0.1.11"}});
            ([("mcp-session-id", "session-1")], reply(result)).into_response()
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => {
            assert_eq!(headers["mcp-session-id"], "session-1");
            let tools: Value =
                serde_json::from_str(include_str!("fixtures/t3_tools.json")).unwrap();
            reply(json!({"tools": tools})).into_response()
        }
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap().to_owned();
            let args = message["params"]["arguments"].clone();
            machine
                .calls
                .lock()
                .unwrap()
                .push((name.clone(), args.clone()));
            if name == "read_issue" {
                // T3 0.1.11 lists the issue tools to outside apps but refuses to run them.
                return reply(json!({"isError": true, "content": [{"type": "text", "text": "MCP credential does not grant the issues capability."}]})).into_response();
            }
            match machine.answer(&name, &args) {
                Some(result) => reply(json!({"content": [{"type": "text", "text": result.to_string()}], "structuredContent": result})).into_response(),
                None => reply(json!({"isError": true, "content": [{"type": "text", "text": "{\"code\":\"not_found\",\"message\":\"No such thing.\"}"}]})).into_response(),
            }
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

const JARVIS_PROJECT: &str = "f40cae3c-31ed-4676-bca4-5370217af1a3";

async fn machine(token: &'static str, threads: Value) -> (String, Machine) {
    let projects = json!([
        {"id": JARVIS_PROJECT, "title": "Jarvis", "workspaceRoot": "/srv/jarvis"},
        {"id": "0b7c2a44-aaaa-4bbb-8ccc-1234567890ab", "title": "Website", "workspaceRoot": "/srv/site"}]);
    machine_with(token, threads, projects).await
}

async fn machine_with(token: &'static str, threads: Value, projects: Value) -> (String, Machine) {
    machine_in(token, "", threads, projects, Vec::new()).await
}

async fn machine_in(
    token: &'static str,
    environment: &'static str,
    threads: Value,
    projects: Value,
    linked: Vec<(Value, Value, Value)>,
) -> (String, Machine) {
    use axum::{
        extract::{WebSocketUpgrade, ws::Message},
        routing::get,
    };
    use futures_util::StreamExt;

    let machine = Machine {
        token,
        threads: Arc::new(threads.as_array().unwrap().clone()),
        projects: Arc::new(projects.as_array().unwrap().clone()),
        environment,
        linked: Arc::new(linked),
        calls: Arc::default(),
        sent: Arc::default(),
        asked: Arc::default(),
    };
    let sent = machine.sent.clone();
    let app = Router::new()
        .route("/mcp", post(mcp))
        .route("/api/auth/websocket-ticket/rpc", post(|| async { Json(json!({"ticket": "ticket"})) }))
        .route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let sent = sent.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let Some(Ok(Message::Text(text))) = socket.next().await else { return };
                        let dispatch: Value = serde_json::from_str(&text).unwrap();
                        let reply = json!({"_tag": "Exit", "requestId": dispatch["id"], "exit": {"_tag": "Success"}});
                        sent.lock().unwrap().push(dispatch);
                        let _ = socket.send(Message::Text(reply.to_string().into())).await;
                    })
                }
            }),
        )
        .with_state(machine.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, machine)
}

/// Words to look for in the request, the picks with their probabilities, and the confidence.
type Rule = (&'static str, Vec<(&'static str, f64)>, f64);

/// A Decisions API that answers from a script: the first rule whose words occur in the request wins.
#[derive(Clone, Default)]
struct Picker {
    rules: Arc<Vec<Rule>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

async fn decisions(
    State(picker): State<Picker>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if headers["authorization"] != format!("Bearer {OPENAI_KEY}") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    picker.seen.lock().unwrap().push(body.clone());
    let question = &body["questions"][0];
    let asked = question["instructions"].as_str().unwrap();
    let offered = |value: &str| {
        question["choices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|choice| choice["value"] == value)
    };
    let answer = match picker.rules.iter().find(|rule| asked.contains(rule.0)) {
        Some((_, picks, confidence)) => {
            assert!(
                picks.iter().all(|pick| offered(pick.0)),
                "the picker was not offered {picks:?}"
            );
            json!({"type": "choice", "name": question["name"], "choice": picks[0].0, "confidence": confidence,
                "probabilities": picks.iter().map(|pick| json!({"value": pick.0, "probability": pick.1})).collect::<Vec<_>>()})
        }
        None => {
            json!({"type": "choice", "name": question["name"], "choice": "none", "confidence": 0.9,
            "probabilities": [{"value": "none", "probability": 0.97}]})
        }
    };
    Json(json!({"answers": [answer], "usage": {"input_tokens": 2500}})).into_response()
}

async fn picker(rules: Vec<Rule>) -> (String, Picker) {
    let picker = Picker {
        rules: Arc::new(rules),
        seen: Arc::default(),
    };
    let app = Router::new()
        .route("/v1/decisions", post(decisions))
        .with_state(picker.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, picker)
}

fn thread(id: &str, title: &str, status: &str, updated: &str) -> Value {
    json!({"threadId": id, "projectId": JARVIS_PROJECT, "title": title, "status": status,
        "link": format!("[{title}](t3-thread://v2/env/{id})"), "settled": false, "pendingRequestCount": 0,
        "model": "gpt-6.2-sol", "runtimeMode": "full-access", "createdAt": "2026-11-20T08:00:00Z", "updatedAt": updated})
}

fn gateway(origins: &str, openai: &str) -> Router {
    router(
        Path::new(":memory:"),
        Registration::Open,
        NetworkConfig {
            t3_origins: origins,
            openai_origin: Some(openai),
            ..NetworkConfig::default()
        },
    )
    .unwrap()
}

#[tokio::test]
async fn a_sure_read_runs_at_once_and_the_rest_come_back_as_candidates() {
    let (studio, remote) = machine("mcp-token", json!([])).await;
    let (openai, picker) = picker(vec![
        (
            "заплановані",
            vec![("list_scheduled_tasks", 0.96), ("schedule_task", 0.02)],
            0.95,
        ),
        (
            "закрий задачу",
            vec![("set_issue_state", 0.9), ("comment_on_issue", 0.06)],
            0.92,
        ),
        (
            "щось про задачі",
            vec![
                ("list_issues", 0.5),
                ("read_issue", 0.3),
                ("create_issue", 0.01),
            ],
            0.4,
        ),
        ("запити на злиття", vec![("pull_request_list", 0.9)], 0.9),
        ("світло", vec![("plugin/lights", 0.97)], 0.96),
    ])
    .await;
    let app = gateway(&studio, &openai);
    let token = register(&app, "tools@example.test").await;
    let sources = json!([{"id": "host-1", "name": "Studio", "url": studio, "token": "mcp-token"}]);
    let find = |request: &str| json!({"action": "find", "sources": sources, "conversation": "talk-1", "openai_key": OPENAI_KEY, "request": request});

    let (status, ran) = tools(&app, &token, find("які задачі в мене заплановані")).await;
    assert_eq!(status, StatusCode::OK, "{ran}");
    assert_eq!(ran["ran"], "list_scheduled_tasks");
    let tasks = ran["result"]["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 5, "a spoken answer carries a few items: {ran}");
    assert_eq!(
        tasks[0],
        json!({"title": "Nightly job 1", "enabled": true, "scheduledTaskId": "#1"}),
        "a long identifier becomes a token"
    );
    assert_eq!(remote.called("list_scheduled_tasks"), vec![json!({})]);

    // The catalog is the cacheable input; the request and the bare names form the question.
    let asked = picker.seen.lock().unwrap()[0].clone();
    assert_eq!(asked["model"], "gpt-6-luna");
    let catalog = asked["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(catalog.contains("\nlist_scheduled_tasks | "));
    assert!(!catalog.contains("заплановані"));
    assert!(
        asked["questions"][0]["instructions"]
            .as_str()
            .unwrap()
            .ends_with("які задачі в мене заплановані")
    );
    assert_eq!(
        asked["questions"][0]["choices"].as_array().unwrap().len(),
        63,
        "62 tools and `none`"
    );

    // The held-back items are read on request, a page at a time.
    let more = json!({"action": "more", "sources": sources, "conversation": "talk-1", "handle": ran["more"]});
    let (_, page) = tools(&app, &token, more.clone()).await;
    assert_eq!(page["items"][0]["title"], "Nightly job 6");
    assert_eq!(
        (page["items"].as_array().unwrap().len(), &page["left"]),
        (5, &json!(2))
    );
    let (_, last) = tools(&app, &token, more.clone()).await;
    assert_eq!(
        (last["items"].as_array().unwrap().len(), &last["more"]),
        (2, &Value::Null)
    );
    assert_eq!(tools(&app, &token, more).await.1["error"], "nothing_more");

    // A token from an answer names the item in a later call, and the phone sees its title.
    let run_now = json!({"action": "call", "sources": sources, "conversation": "talk-1", "tool": "run_scheduled_task_now", "args": {"taskId": "#3"}});
    let (_, asked) = tools(&app, &token, run_now).await;
    assert_eq!(
        asked["confirm"]["summary"], "Studio · run_scheduled_task_now\ntask: Nightly job 3",
        "{asked}"
    );
    let approve = json!({"action": "approve", "sources": sources, "conversation": "talk-1", "id": asked["confirm"]["id"]});
    assert_eq!(
        tools(&app, &token, approve).await.1["result"],
        json!({"started": true})
    );
    assert_eq!(
        remote.called("run_scheduled_task_now"),
        vec![json!({"taskId": "scheduled-task-000000000000003"})]
    );
    let stale = json!({"action": "call", "sources": sources, "conversation": "talk-1", "tool": "run_scheduled_task_now", "args": {"taskId": "#99"}});
    assert_eq!(
        tools(&app, &token, stale).await.1["error"],
        "unknown_reference"
    );

    // A sure pick that changes something is never run from the search.
    let (_, write) = tools(&app, &token, find("закрий задачу про логін")).await;
    assert_eq!(write["matches"][0]["tool"], "set_issue_state");
    assert_eq!(write["matches"][0]["confirm"], "phone");
    assert!(
        write["matches"][0]["args"]["state"]
            .as_str()
            .unwrap()
            .contains("required"),
        "{write}"
    );
    assert_eq!(write["matches"].as_array().unwrap().len(), 2);
    assert!(
        write["next"].as_str().unwrap().contains("use_tool"),
        "the reply says nothing has run yet"
    );
    assert!(remote.called("set_issue_state").is_empty());

    // An unsure pick hands the choice to the voice model; unlikely tools are left out.
    let (_, unsure) = tools(&app, &token, find("щось про задачі")).await;
    let names: Vec<&str> = unsure["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["tool"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["list_issues", "read_issue"]);
    assert_eq!(unsure["matches"][0]["confirm"], "none");
    assert!(remote.called("list_issues").is_empty());

    let (_, nothing) = tools(&app, &token, find("яка погода")).await;
    assert_eq!(nothing["matches"], json!([]));

    // A webhook plugin joins the search; the phone, which holds its address, is the one to run it.
    let mut lights = find("вимкни світло у вітальні");
    lights["extras"] =
        json!([{"key": "plugin/lights", "does": "Lights. Turns the lights at home on and off."}]);
    let (_, plugin) = tools(&app, &token, lights).await;
    assert_eq!(plugin["matches"][0]["tool"], "plugin/lights", "{plugin}");
    assert_eq!(
        (
            &plugin["matches"][0]["runs_on"],
            &plugin["matches"][0]["confirm"]
        ),
        (&json!("phone"), &json!("phone"))
    );
    let offered = picker.seen.lock().unwrap().last().unwrap()["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(offered.contains("\nplugin/lights | Lights. Turns the lights at home on and off."));

    // When the machine refuses a sure read, the model gets the reason and the candidates.
    let (_, refused) = tools(&app, &token, find("покажи запити на злиття")).await;
    assert_eq!(refused["tried"]["error"], "tool_failed", "{refused}");
    assert!(
        refused["tried"]["detail"]
            .as_str()
            .unwrap()
            .contains("No such thing.")
    );
    assert_eq!(refused["matches"][0]["tool"], "pull_request_list");
}

#[tokio::test]
async fn work_no_tool_does_goes_to_an_agent_and_what_voice_may_not_do_is_not_offered() {
    let (studio, first) = machine("studio-mcp", json!([])).await;
    let (vps, second) = machine("vps-mcp", json!([])).await;
    let (openai, _) = picker(vec![
        // No tool checks a deployment. Linking a machine only comes nearest, because the user named a server.
        (
            "задеплоїти",
            vec![
                ("none", 0.88),
                ("t3_environment_link", 0.08),
                ("t3_thread_launch", 0.04),
            ],
            0.9,
        ),
        ("прив'яжи", vec![("t3_environment_link", 0.95)], 0.93),
    ])
    .await;
    let app = gateway(&format!("{studio},{vps}"), &openai);
    let token = register(&app, "work@example.test").await;
    let ask = |mut body: Value| {
        body["sources"] = json!([
            {"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"},
            {"id": "host-2", "name": "VPS", "url": vps, "token": "vps-mcp"},
        ]);
        body["conversation"] = json!("talk");
        body
    };
    let find = |request: &str| {
        ask(json!({"action": "find", "openai_key": OPENAI_KEY, "request": request}))
    };

    // The words of the conversation that went wrong: the model was offered the tool that links a
    // machine, which voice may not use, and was told to call it.
    let request = "ми деплоїли Acme на VPS-ку, треба подивитися, чи актуальна там версія, і якщо ні, то задеплоїти";
    let (status, work) = tools(&app, &token, find(request)).await;
    assert_eq!(status, StatusCode::OK, "{work}");
    let offered: Vec<&str> = work["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["tool"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["t3_thread_launch"], "{work}");
    let next = work["next"].as_str().unwrap();
    assert!(
        next.contains("find_threads") && next.contains("send_to_thread"),
        "the reply sends the work to an agent's thread: {next}"
    );
    assert!(
        !next.contains("Call use_tool"),
        "nothing tells the model to use the nearest tool: {next}"
    );

    // Asked for in so many words, it is refused at once, and before any question about the machine.
    let (_, link) = tools(&app, &token, find("прив'яжи мій VPS")).await;
    assert_eq!(link["error"], "blocked", "{link}");
    let call =
        ask(json!({"action": "call", "tool": "t3_environment_link", "args": {"hint": "VPS"}}));
    let (_, refused) = tools(&app, &token, call).await;
    assert_eq!(refused["error"], "blocked", "{refused}");
    assert!(first.called("t3_environment_link").is_empty());
    assert!(second.called("t3_environment_link").is_empty());
}

#[tokio::test]
async fn a_write_waits_for_the_phone_and_runs_once() {
    let (studio, remote) = machine("mcp-token", json!([])).await;
    let (openai, _) = picker(Vec::new()).await;
    let app = gateway(&studio, &openai);
    let token = register(&app, "writes@example.test").await;
    let sources = json!([{"id": "host-1", "name": "Studio", "url": studio, "token": "mcp-token"}]);
    let call = |tool: &str, args: Value| json!({"action": "call", "sources": sources, "conversation": "c", "tool": tool, "args": args});

    let issue = json!({"key": "ENG-12", "state": "closed"});
    let (status, asked) = tools(&app, &token, call("set_issue_state", issue.clone())).await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let summary = asked["confirm"]["summary"].as_str().unwrap();
    assert_eq!(
        summary,
        "Studio · set_issue_state\nkey: ENG-12\nstate: closed"
    );
    assert_eq!(asked["confirm"]["risk"], "write");
    assert!(
        remote.called("set_issue_state").is_empty(),
        "nothing runs before the phone approves"
    );

    let approve = json!({"action": "approve", "sources": sources, "conversation": "c", "id": asked["confirm"]["id"]});
    let (_, done) = tools(&app, &token, approve.clone()).await;
    assert_eq!(
        done,
        json!({"ran": "set_issue_state", "result": {"issue": {"title": "Login fails", "state": "closed"}}})
    );
    let ran = remote.called("set_issue_state");
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0]["state"], "closed");
    assert_eq!(
        tools(&app, &token, approve.clone()).await.1["error"],
        "confirmation_expired",
        "an approval works once"
    );
    assert_eq!(remote.called("set_issue_state").len(), 1);

    // An approval belongs to the conversation that asked for it.
    let (_, again) = tools(&app, &token, call("set_issue_state", issue)).await;
    let elsewhere = json!({"action": "approve", "sources": sources, "conversation": "other", "id": again["confirm"]["id"]});
    assert_eq!(
        tools(&app, &token, elsewhere).await.1["error"],
        "confirmation_expired"
    );

    // Mistakes come back in words the voice model can act on.
    let (_, wrong) = tools(
        &app,
        &token,
        call(
            "set_issue_state",
            json!({"state": "closed", "colour": "red"}),
        ),
    )
    .await;
    assert_eq!(wrong["error"], "invalid_args");
    assert!(
        wrong["say"]
            .as_str()
            .unwrap()
            .starts_with("unknown argument colour"),
        "{wrong}"
    );
    assert_eq!(
        tools(&app, &token, call("no_such_tool", json!({}))).await.1["error"],
        "unknown_tool"
    );
    let (_, text_args) = tools(
        &app,
        &token,
        call("t3_thread_list", json!("{\"limit\": \"2\"}")),
    )
    .await;
    assert_eq!(
        (&text_args["ran"], &text_args["empty"]),
        (&json!("t3_thread_list"), &json!(true))
    );
    assert_eq!(
        remote.called("t3_thread_list"),
        vec![json!({"allProjects": true, "limit": 2})]
    );

    // A tool the machine lists but refuses to outside apps fails once with the reason, then leaves the search.
    let (_, refused) = tools(&app, &token, call("read_issue", json!({"key": "ENG-12"}))).await;
    assert_eq!(
        (&refused["error"], &refused["say"]),
        (
            &json!("tool_failed"),
            &json!("This machine does not let Jarvis use that capability.")
        )
    );
    assert_eq!(
        tools(&app, &token, call("read_issue", json!({"key": "ENG-12"})))
            .await
            .1["error"],
        "unknown_tool"
    );
    assert_eq!(
        tools(&app, &token, json!({"action": "sync", "sources": sources}))
            .await
            .1["tools"],
        61
    );

    // Deleting and merging stay off voice until the owner allows that exact definition.
    let delete = call(
        "delete_scheduled_task",
        json!({"scheduledTaskId": "task-1"}),
    );
    assert_eq!(
        tools(&app, &token, delete.clone()).await.1["error"],
        "blocked"
    );
    let (_, listed) = tools(&app, &token, json!({"action": "sync", "sources": sources})).await;
    assert_eq!(
        (&listed["tools"], &listed["runs_at_once"]),
        (&json!(61), &json!(19)),
        "read_issue was refused above"
    );
    let blocked = listed["blocked"].as_array().unwrap();
    let entry = blocked
        .iter()
        .find(|entry| entry["tool"] == "delete_scheduled_task")
        .unwrap();
    let mut allowed = delete;
    allowed["allow"] = json!([entry["allow"]]);
    assert!(tools(&app, &token, allowed).await.1["confirm"]["id"].is_string());
}

#[tokio::test]
async fn threads_are_found_by_name_across_machines_and_sent_to_as_the_user() {
    let mut helper = thread(
        "mcp:launch:dddddddddddddddddddddddddddddddd",
        "Audit regression tests",
        "completed",
        "2026-11-25T14:00:00Z",
    );
    helper["relationshipToParent"] = json!("subagent");
    let (studio, first) = machine(
        "studio-mcp",
        json!([
            thread(
                "mcp:launch:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "Fix login test",
                "running",
                "2026-11-25T12:00:00Z"
            ),
            thread(
                "mcp:launch:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "Payments refactor",
                "completed",
                "2026-11-24T09:00:00Z"
            ),
            // The newest thread is a helper that an agent spawned for itself.
            helper,
        ]),
    )
    .await;
    let mut wordy = thread(
        "mcp:launch:cccccccccccccccccccccccccccccccc",
        "Fix login page",
        "waiting",
        "2026-11-25T13:00:00Z",
    );
    wordy["reply"] = json!("Deployed. ".repeat(170));
    let (vps, second) = machine("vps-mcp", json!([wordy])).await;
    let (openai, _) = picker(vec![
        ("питання", vec![("t3_pending_request", 0.95)], 0.93),
        ("задачі", vec![("list_issues", 0.9)], 0.9),
    ])
    .await;
    let app = gateway(&format!("{studio},{vps}"), &openai);
    let token = register(&app, "threads@example.test").await;
    let sources = json!([
        {"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp", "send_token": "studio-send"},
        {"id": "host-2", "name": "VPS", "url": vps, "token": "vps-mcp"},
    ]);
    let ask = |mut body: Value| {
        body["sources"] = sources.clone();
        body["conversation"] = json!("talk");
        body
    };

    // One call lists the owner's threads on every machine, newest first, with states and short
    // references. The helper thread is newer than all of them and stays out.
    let (status, listed) = tools(&app, &token, ask(json!({"action": "threads"}))).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let rows = listed["threads"].as_array().unwrap();
    let brief: Vec<(&str, &str, &str, &str)> = rows
        .iter()
        .map(|row| {
            (
                row["ref"].as_str().unwrap(),
                row["title"].as_str().unwrap(),
                row["machine"].as_str().unwrap(),
                row["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [
            ("t3", "Fix login page", "VPS", "waiting"),
            ("t1", "Fix login test", "Studio", "running"),
            ("t2", "Payments refactor", "Studio", "completed"),
        ]
    );
    assert!(rows.iter().all(|row| row.get("threadId").is_none()));

    // A reference from the list is enough to read a thread.
    let (_, status_of) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": "t2"})),
    )
    .await;
    assert_eq!(status_of["title"], "Payments refactor");
    assert_eq!(
        (
            &status_of["state"],
            &status_of["last_reply"],
            &status_of["machine"]
        ),
        (
            &json!("completed"),
            &json!("All 42 tests pass now."),
            &json!("Studio")
        )
    );
    assert_eq!(
        first.called("t3_thread_read")[0]["threadId"],
        "mcp:launch:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    assert!(status_of.get("reply_cut").is_none());
    // A reply too long to listen to is cut and says so.
    let (_, long) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": "t3"})),
    )
    .await;
    let heard = long["last_reply"].as_str().unwrap();
    assert_eq!(
        (
            heard.chars().count(),
            heard.ends_with('…'),
            &long["reply_cut"]
        ),
        (1500, true, &json!(true))
    );
    // The helper can still be asked for by a title nothing else carries.
    let (_, spawned) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": "audit regression"})),
    )
    .await;
    assert_eq!(spawned["title"], "Audit regression tests", "{spawned}");

    // A spoken title that fits two threads is asked about, not guessed.
    let (_, unclear) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": "login"})),
    )
    .await;
    assert_eq!(unclear["error"], "ambiguous");
    let options: Vec<(&str, &str)> = unclear["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["ref"].as_str().unwrap(), o["machine"].as_str().unwrap()))
        .collect();
    assert_eq!(options, [("t1", "Studio"), ("t3", "VPS")]);
    // Words that occur only in the conversation are found too.
    let (_, by_text) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": "postgres"})),
    )
    .await;
    assert_eq!(by_text["title"], "Payments refactor");
    assert_eq!(
        tools(
            &app,
            &token,
            ask(json!({"action": "thread", "thread": "kubernetes"}))
        )
        .await
        .1["error"],
        "not_found"
    );

    // Sending goes through the phone, then through the path that acts as the user.
    let (_, prepared) = tools(&app, &token, ask(json!({"action": "send", "thread": "Payments refactor", "message": "Run the tests again"}))).await;
    assert_eq!(
        prepared["confirm"]["summary"],
        "T3 · Studio / Payments refactor\nRun the tests again"
    );
    assert!(first.sent.lock().unwrap().is_empty());
    let (_, sent) = tools(
        &app,
        &token,
        ask(json!({"action": "approve", "id": prepared["confirm"]["id"]})),
    )
    .await;
    assert_eq!(sent, json!({"sent": true}));
    let dispatched = first.sent.lock().unwrap()[0]["payload"].clone();
    assert_eq!(
        (
            &dispatched["threadId"],
            &dispatched["text"],
            &dispatched["createdBy"]
        ),
        (
            &json!("mcp:launch:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            &json!("Run the tests again"),
            &json!("user")
        )
    );
    // A machine connected without the sending token says so instead of failing later.
    let (_, read_only) = tools(
        &app,
        &token,
        ask(json!({"action": "send", "thread": "t3", "message": "Hello"})),
    )
    .await;
    assert_eq!(read_only["error"], "read_only_machine");

    // A name the model heard fills the identifier a tool needs, and the search runs the read.
    let find = |request: &str, names: Value| {
        ask(json!({"action": "find", "openai_key": OPENAI_KEY, "request": request, "names": names}))
    };
    let (_, pending) = tools(
        &app,
        &token,
        find("агент має питання в цій гілці?", json!(["t3"])),
    )
    .await;
    assert_eq!(pending["ran"], "t3_pending_request", "{pending}");
    assert_eq!(
        second.called("t3_pending_request"),
        vec![json!({"action": "list", "threadId": "mcp:launch:cccccccccccccccccccccccccccccccc"})]
    );
    // The project exists on both machines, so the sure read cannot run and the model gets the candidate.
    let (_, issues) = tools(&app, &token, find("які задачі відкриті", json!(["jarvis"]))).await;
    assert_eq!(issues["matches"][0]["tool"], "list_issues", "{issues}");
    let mut on_studio = find("які задачі відкриті", json!(["jarvis"]));
    on_studio["machine"] = json!("studio");
    let (_, issues) = tools(&app, &token, on_studio).await;
    assert_eq!(
        issues["result"]["issues"][0],
        json!({"key": "ENG-12", "title": "Login fails", "state": "open"}),
        "{issues}"
    );
    assert_eq!(
        first.called("list_issues"),
        vec![json!({"projectId": "f40cae3c-31ed-4676-bca4-5370217af1a3", "limit": 5})]
    );
    // A name that is no project becomes the search text.
    let mut searched = find("які задачі відкриті", json!(["логін"]));
    searched["machine"] = json!("VPS");
    assert_eq!(tools(&app, &token, searched).await.1["ran"], "list_issues");
    assert_eq!(
        second.called("list_issues"),
        vec![json!({"query": "логін", "limit": 5})]
    );

    // A write that could go to either machine asks which one.
    let interrupt =
        ask(json!({"action": "call", "tool": "t3_thread_interrupt", "args": {"threadId": "t1"}}));
    assert_eq!(
        tools(&app, &token, interrupt).await.1["confirm"]["summary"],
        "Studio · t3_thread_interrupt\nthread: Fix login test"
    );
    let (_, unknown) = tools(
        &app,
        &token,
        ask(json!({"action": "threads", "machine": "laptop"})),
    )
    .await;
    assert_eq!(
        (&unknown["error"], &unknown["machines"]),
        (&json!("unknown_machine"), &json!(["Studio", "VPS"]))
    );
}

#[tokio::test]
async fn access_is_limited_to_the_owner_and_to_allowed_machines() {
    let (studio, remote) = machine(
        "mcp-token",
        json!([thread(
            "mcp:launch:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "Fix login test",
            "running",
            "2026-11-25T12:00:00Z"
        )]),
    )
    .await;
    let (other, _) = machine("mcp-token", json!([])).await;
    let (openai, _) = picker(vec![(
        "заплановані",
        vec![("list_scheduled_tasks", 0.96)],
        0.95,
    )])
    .await;
    let app = gateway(&studio, &openai);
    let token = register(&app, "owner@example.test").await;
    let source = |url: &str, mcp_token: &str| json!([{"id": "host-1", "name": "Studio", "url": url, "token": mcp_token}]);
    let sync = |sources: Value| json!({"action": "sync", "sources": sources});

    assert_eq!(
        tools(&app, "not-a-session", sync(source(&studio, "mcp-token")))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        tools(&app, &token, sync(source(&other, "mcp-token"))).await,
        (StatusCode::FORBIDDEN, json!({"error": "t3_origin_denied"})),
        "a machine the administrator did not list is never contacted"
    );
    assert_eq!(
        tools(&app, &token, sync(json!([]))).await.0,
        StatusCode::BAD_REQUEST
    );
    let plugin = json!([{"id": "p", "name": "Notes", "kind": "mcp", "url": "http://10.0.0.5/mcp"}]);
    assert_eq!(
        tools(&app, &token, sync(plugin)).await,
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "tools_invalid_server"})
        )
    );

    // A revoked or mistyped machine token is reported per machine, in words.
    let (status, denied) = tools(&app, &token, sync(source(&studio, "wrong-token"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(denied["sources"][0]["error"], "machine_access_denied");
    assert_eq!(denied["tools"], 0);
    let (_, unreachable) = tools(
        &app,
        &token,
        json!({"action": "threads", "sources": source(&studio, "wrong-token")}),
    )
    .await;
    assert_eq!(unreachable["error"], "machines_unreachable");

    // The tool list is fetched once and reused; a changed token asks the machine again.
    let (_, first) = tools(&app, &token, sync(source(&studio, "mcp-token"))).await;
    assert_eq!(first["sources"][0]["tools"], 62);
    let threads = json!({"action": "threads", "sources": source(&studio, "mcp-token")});
    assert_eq!(
        tools(&app, &token, threads.clone()).await.1["threads"][0]["title"],
        "Fix login test"
    );
    assert_eq!(
        tools(&app, &token, threads).await.1["threads"][0]["ref"],
        "t1"
    );
    // Once for the names that come with the tool list, once for each of the two requests.
    assert_eq!(remote.called("t3_thread_list").len(), 3);

    // The picker's key is the caller's; a rejected key is an error, not an empty answer.
    let find = json!({"action": "find", "sources": source(&studio, "mcp-token"), "openai_key": "sk-wrong-0123456789abcdef", "request": "заплановані"});
    assert_eq!(
        tools(&app, &token, find).await,
        (
            StatusCode::FORBIDDEN,
            json!({"error": "openai_key_rejected"})
        )
    );
}

#[tokio::test]
async fn recent_threads_are_ordered_by_when_their_agents_last_ran() {
    // Seen on real machines: tidying up settled a dozen threads at once, which gave week-old chores
    // today's date, and T3 Code moved the date of threads settled long before. By those dates the
    // newest threads were ones nobody had worked in for days.
    let mut threads: Vec<Value> = (0..12)
        .map(|number| {
            let mut chore = thread(
                &format!("mcp:launch:{number:032x}"),
                &format!("Old chore {number}"),
                "completed",
                "2026-11-26T20:54:00Z",
            );
            chore["settled"] = json!(true);
            chore["settledAt"] = json!("2026-11-26T20:54:00Z");
            chore["ran"] = json!("2026-11-19T21:14:00Z");
            chore
        })
        .collect();
    let mut swept = thread(
        "mcp:launch:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "Settled last week, touched tonight",
        "completed",
        "2026-11-26T20:50:00Z",
    );
    swept["settled"] = json!(true);
    swept["settledAt"] = json!("2026-11-19T09:58:00Z");
    let mut finished = thread(
        "mcp:launch:dddddddddddddddddddddddddddddddd",
        "Finished and settled today",
        "completed",
        "2026-11-26T20:49:00Z",
    );
    finished["settled"] = json!(true);
    finished["settledAt"] = json!("2026-11-26T20:49:00Z");
    finished["ran"] = json!("2026-11-26T12:37:00Z");
    threads.extend([
        swept,
        finished,
        thread(
            "mcp:launch:ffffffffffffffffffffffffffffffff",
            "This morning's work",
            "completed",
            "2026-11-26T10:11:00Z",
        ),
    ]);
    let (studio, _) = machine("studio-mcp", json!(threads)).await;
    let (openai, _) = picker(vec![]).await;
    let app = gateway(&studio, &openai);
    let token = register(&app, "settled@example.test").await;
    let sources = json!([{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"}]);

    let recent = json!({"action": "threads", "sources": sources, "conversation": "talk"});
    let (status, listed) = tools(&app, &token, recent).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let titles: Vec<&str> = listed["threads"]
        .as_array()
        .unwrap()
        .iter()
        .take(4)
        .map(|row| row["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "Finished and settled today",
            "This morning's work",
            "Old chore 0",
            "Old chore 1",
        ],
        "{listed}"
    );
}

#[tokio::test]
async fn threads_are_looked_for_where_threads_are_kept() {
    let payments = thread(
        "mcp:launch:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "Payments refactor",
        "completed",
        "2026-11-24T09:00:00Z",
    );
    // The shop's threads live in the workspace project; the projects named after it are empty.
    let mut banner = thread(
        "mcp:launch:cccccccccccccccccccccccccccccccc",
        "Checkout banner",
        "completed",
        "2026-11-25T15:00:00Z",
    );
    banner["pullRequests"] = json!([{"repository": "acme/shop", "number": 7}]);
    let header = thread(
        "mcp:launch:dddddddddddddddddddddddddddddddd",
        "Shop header",
        "completed",
        "2026-11-20T10:00:00Z",
    );
    let mut rounding = thread(
        "mcp:launch:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "Fix rounding",
        "running",
        "2026-11-23T10:00:00Z",
    );
    rounding["projectId"] = json!("33333333-aaaa-4bbb-8ccc-1234567890ab");
    let projects = json!([
        {"id": JARVIS_PROJECT, "title": "Workspace", "workspaceRoot": "/srv/work"},
        {"id": "11111111-aaaa-4bbb-8ccc-1234567890ab", "title": "Shop mobile", "workspaceRoot": "/srv/mobile"},
        {"id": "22222222-aaaa-4bbb-8ccc-1234567890ab", "title": "Shop web", "workspaceRoot": "/srv/web"},
        {"id": "33333333-aaaa-4bbb-8ccc-1234567890ab", "title": "Billing", "workspaceRoot": "/srv/billing"}]);
    let (studio, remote) = machine_with(
        "studio-mcp",
        json!([payments, banner, header, rounding]),
        projects,
    )
    .await;
    let (openai, _) = picker(vec![]).await;
    let app = gateway(&studio, &openai);
    let token = register(&app, "projects@example.test").await;
    let call = |tool: &str, args: Value| {
        json!({"action": "call", "tool": tool, "args": args, "conversation": "talk",
            "sources": [{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"}]})
    };

    // The spoken name fits two projects and neither holds a thread: the search covers every
    // project and says so, instead of asking the owner to pick between two empty ones.
    let (_, found) = tools(
        &app,
        &token,
        call(
            "t3_thread_search",
            json!({"projectId": "shop", "query": "postgres"}),
        ),
    )
    .await;
    assert_eq!(found["ran"], "t3_thread_search", "{found}");
    assert!(
        found["result"].to_string().contains("Payments refactor"),
        "{found}"
    );
    assert_eq!(
        found["note"],
        "The projects Shop mobile and Shop web hold no threads, so every project was covered instead."
    );
    assert_eq!(
        remote.called("t3_thread_search"),
        vec![json!({"query": "postgres", "limit": 5})]
    );

    // The same holds for a list, even when the model asked for that project alone.
    let (_, listed) = tools(
        &app,
        &token,
        call(
            "t3_thread_list",
            json!({"projectId": "shop web", "allProjects": false}),
        ),
    )
    .await;
    assert!(
        listed["result"].to_string().contains("Payments refactor"),
        "{listed}"
    );
    assert_eq!(
        listed["note"],
        "The project Shop web holds no threads, so every project was covered instead."
    );
    assert_eq!(
        remote.called("t3_thread_list").last().unwrap(),
        &json!({"allProjects": true, "limit": 5})
    );

    // A project that does hold threads still narrows the search, without a note.
    let (_, narrowed) = tools(
        &app,
        &token,
        call(
            "t3_thread_search",
            json!({"projectId": "workspace", "query": "postgres"}),
        ),
    )
    .await;
    assert!(narrowed.get("note").is_none(), "{narrowed}");
    assert_eq!(
        remote.called("t3_thread_search").last().unwrap(),
        &json!({"projectId": JARVIS_PROJECT, "query": "postgres", "limit": 5})
    );

    // Anything that is not about threads still asks which project is meant.
    let (_, unclear) = tools(
        &app,
        &token,
        call("list_issues", json!({"projectId": "shop"})),
    )
    .await;
    assert_eq!(unclear["error"], "ambiguous", "{unclear}");

    // A product is often the name of a repository or a project, not a word in a title: its
    // threads are found through either, newest first.
    let about = |word: &str| {
        json!({"action": "threads", "query": word, "conversation": "talk",
            "sources": [{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"}]})
    };
    let (_, shop) = tools(&app, &token, about("shop")).await;
    let rows: Vec<(&str, Option<&str>)> = shop["threads"]
        .as_array()
        .unwrap_or_else(|| panic!("{shop}"))
        .iter()
        .map(|row| (row["title"].as_str().unwrap(), row["repo"].as_str()))
        .collect();
    assert_eq!(
        rows,
        [("Checkout banner", Some("shop")), ("Shop header", None)]
    );
    let (_, billing) = tools(&app, &token, about("billing")).await;
    assert_eq!(billing["threads"][0]["title"], "Fix rounding", "{billing}");
    assert_eq!(billing["threads"].as_array().unwrap().len(), 1);

    // The same names go to the voice model ahead of the conversation, so that it hears "shop" and
    // "Billing" as the user's things and not as the nearest ordinary words.
    let (_, synced) = tools(
        &app,
        &token,
        json!({"action": "sync", "conversation": "talk",
            "sources": [{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"}]}),
    )
    .await;
    assert_eq!(
        synced["names"],
        json!({"Studio": ["Workspace", "Shop mobile", "Shop web", "Billing", "shop"]}),
        "{synced}"
    );
}

#[tokio::test]
async fn a_machine_that_cannot_be_listed_is_left_alone_until_the_next_conversation() {
    let login = thread(
        "mcp:launch:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "Fix login test",
        "running",
        "2026-11-25T12:00:00Z",
    );
    let (awake, _) = machine("awake-mcp", json!([login])).await;
    let (stale, refusing) = machine("fresh-mcp", json!([])).await;
    let (openai, _) = picker(vec![]).await;
    let app = gateway(&format!("{awake},{stale}"), &openai);
    let token = register(&app, "offline@example.test").await;
    let ask = |action: &str| {
        json!({"action": action, "conversation": "talk", "sources": [
            {"id": "host-1", "name": "Awake", "url": awake, "token": "awake-mcp"},
            {"id": "host-2", "name": "Laptop", "url": stale, "token": "revoked-mcp"}]})
    };

    let (_, first) = tools(&app, &token, ask("threads")).await;
    assert_eq!(first["threads"][0]["title"], "Fix login test", "{first}");
    let missing = json!([{"machine": "Laptop", "error": "machine_access_denied"}]);
    assert_eq!(first["unavailable"], missing);
    let asked = refusing.asked.load(Ordering::SeqCst);
    assert!(asked > 0);

    // The next request answers from the machine that works and still names the one that does not,
    // without waiting for it again.
    let (_, second) = tools(&app, &token, ask("threads")).await;
    assert_eq!(second["threads"][0]["title"], "Fix login test");
    assert_eq!(second["unavailable"], missing);
    assert_eq!(refusing.asked.load(Ordering::SeqCst), asked);

    // A new conversation starts by asking every machine again.
    let (_, synced) = tools(&app, &token, ask("sync")).await;
    assert_eq!(
        synced["sources"][1]["error"], "machine_access_denied",
        "{synced}"
    );
    assert!(refusing.asked.load(Ordering::SeqCst) > asked);
}

#[tokio::test]
async fn a_read_reaches_all_five_connected_machines() {
    let names = ["Pro", "Air", "Gaming PC", "Build-01", "Mini"];
    let mut origins = Vec::new();
    for _ in names {
        origins.push(machine("fleet-mcp", json!([])).await.0);
    }
    let (openai, _) = picker(vec![]).await;
    let app = gateway(&origins.join(","), &openai);
    let token = register(&app, "fleet@example.test").await;
    let sources: Vec<Value> = names
        .iter()
        .zip(&origins)
        .enumerate()
        .map(|(index, (name, url))| {
            json!({"id": format!("host-{index}"), "name": name, "url": url, "token": "fleet-mcp"})
        })
        .collect();
    let (_, tasks) = tools(
        &app,
        &token,
        json!({"action": "call", "tool": "list_scheduled_tasks", "args": {}, "sources": sources}),
    )
    .await;
    let mut answered: Vec<&str> = tasks["results"]
        .as_object()
        .unwrap_or_else(|| panic!("{tasks}"))
        .keys()
        .map(String::as_str)
        .collect();
    answered.sort_unstable();
    assert_eq!(answered, ["Air", "Build-01", "Gaming PC", "Mini", "Pro"]);
}

#[tokio::test]
async fn machines_linked_to_a_connected_one_are_reached_through_it() {
    let atlas = "127987c0-3472-49f4-94bc-aadff6c6b41e";
    let mut nuget = thread(
        "6e8e7455-d100-4393-ab70-a16087f8d9f2",
        "NuGet package update",
        "completed",
        "2026-11-26T09:00:00Z",
    );
    nuget["projectId"] = json!(atlas);
    let air = (
        json!({"environmentId": "env-air", "label": "Alice’s MacBook Air", "status": "reachable"}),
        json!([nuget]),
        json!([{"id": atlas, "title": "atlas3", "workspaceRoot": "/Users/alice/projects/atlas3"}]),
    );
    let asleep = (
        json!({"environmentId": "env-old", "label": "Old PC", "status": "unreachable"}),
        json!([]),
        json!([]),
    );
    let login = thread(
        "mcp:launch:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "Fix login test",
        "running",
        "2026-11-26T08:00:00Z",
    );
    let (studio, remote) = machine_in(
        "studio-mcp",
        "env-studio",
        json!([login]),
        json!([{"id": JARVIS_PROJECT, "title": "Jarvis", "workspaceRoot": "/srv/jarvis"}]),
        vec![air, asleep],
    )
    .await;
    // The linked machine is also connected on its own: it must not show up twice.
    let (laptop, _) = machine_in("laptop-mcp", "env-air", json!([]), json!([]), Vec::new()).await;
    let (openai, _) = picker(vec![]).await;
    let app = gateway(&format!("{studio},{laptop}"), &openai);
    let token = register(&app, "links@example.test").await;
    let one = json!([{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"}]);
    let ask = |mut body: Value| {
        body["sources"] = one.clone();
        body["conversation"] = json!("talk");
        body
    };

    // Connecting one machine brings the machines it can reach now, under their owner's names.
    let (_, synced) = tools(&app, &token, ask(json!({"action": "sync"}))).await;
    let machines: Vec<(&str, Option<&str>)> = synced["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| (source["name"].as_str().unwrap(), source["through"].as_str()))
        .collect();
    assert_eq!(
        machines,
        [("Studio", None), ("Alice’s MacBook Air", Some("Studio"))],
        "{synced}"
    );
    assert_eq!(synced["names"]["Alice’s MacBook Air"], json!(["atlas3"]));

    // Its threads are found by the project's name, and by part of the machine's name.
    let (_, found) = tools(
        &app,
        &token,
        ask(json!({"action": "threads", "query": "atlas3"})),
    )
    .await;
    assert_eq!(
        found["threads"][0]["title"], "NuGet package update",
        "{found}"
    );
    assert_eq!(found["threads"][0]["machine"], "Alice’s MacBook Air");
    let (_, there) = tools(
        &app,
        &token,
        ask(json!({"action": "threads", "machine": "MacBook Air"})),
    )
    .await;
    assert_eq!(there["threads"].as_array().unwrap().len(), 1, "{there}");

    // Reading goes through the connected machine, told which machine is meant.
    let reference = found["threads"][0]["ref"].clone();
    let (_, status) = tools(
        &app,
        &token,
        ask(json!({"action": "thread", "thread": reference})),
    )
    .await;
    assert_eq!(status["last_reply"], "All 42 tests pass now.", "{status}");
    assert_eq!(
        remote.called("t3_thread_read")[0]["environmentId"],
        "env-air"
    );

    // So does a message, after the owner confirms it on the phone.
    let (_, asked) = tools(
        &app,
        &token,
        ask(json!({"action": "send", "thread": reference, "message": "Run the tests"})),
    )
    .await;
    let confirmation = asked["confirm"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{asked}"));
    assert!(remote.called("t3_thread_send").is_empty());
    let (_, sent) = tools(
        &app,
        &token,
        ask(json!({"action": "approve", "id": confirmation})),
    )
    .await;
    assert_eq!(sent, json!({"sent": true}));
    assert_eq!(
        remote.called("t3_thread_send"),
        [
            json!({"threadId": "6e8e7455-d100-4393-ab70-a16087f8d9f2", "message": "Run the tests", "environmentId": "env-air"})
        ]
    );

    // Connected on its own as well, the machine is listed once, under the name the phone gave it.
    let both = json!([{"id": "host-1", "name": "Studio", "url": studio, "token": "studio-mcp"},
        {"id": "host-2", "name": "Laptop", "url": laptop, "token": "laptop-mcp"}]);
    let (_, synced) = tools(
        &app,
        &token,
        json!({"action": "sync", "conversation": "talk", "sources": both}),
    )
    .await;
    let names: Vec<&str> = synced["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Studio", "Laptop"], "{synced}");
}
