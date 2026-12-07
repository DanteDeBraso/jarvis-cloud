//! The voice assistant's tool gateway.
//!
//! The phone keeps every credential and sends the ones a request needs. This module lists the tools
//! of the connected T3 Code machines and MCP servers, lets OpenAI's Decisions API pick one for a
//! spoken request, fills identifiers from names, runs reads at once, and turns everything that
//! changes something into a confirmation the phone must approve.
//!
//! Nothing here is written to disk: the catalog and the per-conversation memory live in process
//! memory and are rebuilt from the machines when needed.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use futures_util::future::join_all;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::{
    App, Error, Result, bearer,
    catalog::{Tier, ToolDef},
    decide, mcp, owner, random,
    shape::{self, Kind, Refs, Shaper},
    t3,
};

/// How long a listed catalog is trusted before the machine is asked again.
const FRESH: Duration = Duration::from_secs(600);
const TALK_IDLE: Duration = Duration::from_secs(30 * 60);
const ACCOUNT_IDLE: Duration = Duration::from_secs(60 * 60);
const CONFIRM_WITHIN: Duration = Duration::from_secs(120);
/// At this confidence the first pick was right in every measured request; below it the model chooses.
const RUN_CONFIDENCE: f64 = 0.7;
const CANDIDATE_MIN: f64 = 0.03;
/// What the search tells the voice model when the picker found no tool for the request. Such a
/// request is mostly work for a coding agent, which the model otherwise tries to do with whatever
/// tool comes nearest.
const NO_TOOL: &str = "No tool does what the user asked. Use a match only if it does exactly that. \
    If the request is work in a project or on a server (check, fix, build, deploy), pass it to a coding \
    agent: find the thread with find_threads and send it there with send_to_thread. Otherwise tell the \
    user it cannot be done from here.";
/// Characters of JSON one answer may hand to the voice model.
const BUDGET: usize = 1500;
const MAX_SOURCES: usize = 16;
const PAGE: usize = 5;
/// The T3 tools that list the machines linked to one and that send a message to a thread, and
/// the argument that tells a tool which linked machine to act on.
const LINKS: &str = "t3_environment_links";
const SEND: &str = "t3_thread_send";
const ENVIRONMENT: &str = "environmentId";
/// Names of projects and repositories a machine reports for the voice model, and the length of one.
const NAMES: usize = 40;
const NAME: usize = 60;
/// Characters of an agent's latest reply that the voice model gets.
const REPLY: usize = 1500;
/// Threads in the list of recent ones: with several machines five say too little about a day.
const RECENT: usize = 8;
/// Times the top of a thread list is re-read to date its settled threads by their latest run.
const DATING_ROUNDS: usize = 3;
/// Recent threads looked through for a project or a repository that carries the spoken word.
const RELATED: usize = 50;
/// Machines one reading call asks at once.
const FAN_OUT: usize = 8;
/// How long a machine that did not answer is left alone before a request tries it again.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Arguments the backend owns.
const HIDDEN: [&str; 3] = ["environmentId", "clientRequestId", "cursor"];

pub(super) struct Tools {
    openai: Url,
    http: Client,
    slots: Semaphore,
    accounts: Mutex<HashMap<String, Account>>,
}

impl Tools {
    pub(super) fn new(
        openai_origin: Option<&str>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            openai: Url::parse(openai_origin.unwrap_or("https://api.openai.com"))
                .map_err(|_| "Invalid OpenAI origin")?,
            http: decide::client()?,
            slots: Semaphore::new(8),
            accounts: Mutex::new(HashMap::new()),
        })
    }
}

struct Account {
    used: Instant,
    sources: HashMap<String, Listed>,
    /// What each connected machine said about the machines linked to it.
    links: HashMap<String, Links>,
    /// Machines that did not answer: when, and why.
    down: HashMap<String, (Instant, &'static str)>,
    talks: HashMap<String, Talk>,
}

struct Listed {
    fingerprint: [u8; 32],
    at: Instant,
    tools: Arc<Vec<ToolDef>>,
    session: Option<String>,
    /// Tools the machine lists but refuses to this kind of client, as `(name, definition hash)`.
    refused: Vec<(String, String)>,
}

struct Links {
    fingerprint: [u8; 32],
    at: Instant,
    /// The machine's own environment, by which a link from another machine to it is recognised.
    own: Option<String>,
    /// The machines it can reach now, as `(environment, label)`.
    reachable: Vec<(String, String)>,
}

/// What one conversation remembers between tool calls.
struct Talk {
    used: Instant,
    refs: Refs,
    stored: HashMap<String, Stored>,
    pending: HashMap<String, Pending>,
    counter: u32,
}

struct Stored {
    rest: Vec<Value>,
    source: String,
    rows_are_projects: bool,
}

struct Pending {
    at: Instant,
    act: Act,
}

enum Act {
    Tool {
        source: String,
        tool: String,
        key: String,
        args: Value,
    },
    Send {
        source: String,
        thread: String,
        message: String,
    },
}

#[derive(Deserialize)]
pub(super) struct Invocation {
    #[serde(default)]
    sources: Vec<SourceIn>,
    #[serde(default)]
    conversation: String,
    /// Blocked tools the owner switched on, as `name@hash`.
    #[serde(default)]
    allow: Vec<String>,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
struct SourceIn {
    id: String,
    name: String,
    #[serde(default)]
    kind: SourceKind,
    url: String,
    #[serde(default)]
    token: String,
    /// T3 only: the session used to send a message to a thread as the user.
    #[serde(default)]
    send_token: String,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum SourceKind {
    #[default]
    T3,
    Mcp,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Sync,
    Find {
        openai_key: String,
        request: String,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        machine: String,
        /// Capabilities the phone runs itself, such as webhook plugins; they join the search only.
        #[serde(default)]
        extras: Vec<Extra>,
    },
    Call {
        tool: String,
        #[serde(default)]
        args: Value,
        #[serde(default)]
        machine: String,
    },
    Approve {
        id: String,
    },
    More {
        handle: String,
    },
    Threads {
        #[serde(default)]
        query: String,
        #[serde(default)]
        machine: String,
    },
    Thread {
        thread: String,
        #[serde(default)]
        machine: String,
    },
    Send {
        thread: String,
        message: String,
        #[serde(default)]
        machine: String,
    },
}

#[derive(Deserialize)]
struct Extra {
    key: String,
    does: String,
}

struct Source {
    id: String,
    name: String,
    t3: bool,
    /// T3 only: where messages are dispatched.
    origin: Option<Url>,
    endpoint: Url,
    token: String,
    send_token: String,
    fingerprint: [u8; 32],
    tools: Arc<Vec<ToolDef>>,
    session: Option<String>,
    refused: Vec<(String, String)>,
    problem: Option<&'static str>,
    /// Set for a machine reached through another one that is linked to it in T3 Code: the
    /// environment every call must name. Its endpoint and token are the connected machine's.
    environment: Option<String>,
}

/// One searchable tool. Machines that offer the same T3 tool share a card.
struct Card {
    key: String,
    source: usize,
    tool: usize,
    sources: Vec<usize>,
}

struct Plan {
    targets: Vec<(usize, Map<String, Value>)>,
    tier: Tier,
    /// Resolved names, shown to the owner instead of identifiers when a call needs confirmation.
    shown: Vec<(String, String)>,
    /// What the listener should know about how the request was carried out.
    note: Option<String>,
}

/// A thread or project on a machine: the machine's index, the identifier and the title.
type Named = (usize, String, String);

/// A request either fails as HTTP or ends with a message the voice model can act on.
enum Flow {
    Soft(Value),
    Hard(Error),
}

impl From<Error> for Flow {
    fn from(error: Error) -> Self {
        Flow::Hard(error)
    }
}

type Outcome = std::result::Result<Value, Flow>;

fn noun(kind: Kind) -> &'static str {
    if kind == Kind::Thread {
        "thread"
    } else {
        "project"
    }
}

fn soft(code: &str, say: &str) -> Flow {
    Flow::Soft(json!({"error": code, "say": say}))
}

fn blocked() -> Flow {
    soft(
        "blocked",
        "This is switched off for voice and cannot be done from here. It has to be done on the computer itself.",
    )
}

fn invalid() -> Error {
    Error(StatusCode::BAD_REQUEST, "tools_invalid_args")
}

pub(super) async fn execute(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Invocation>,
) -> Result<Json<Value>> {
    let token = bearer(&headers)?;
    let sources = body
        .sources
        .iter()
        .map(source)
        .collect::<Result<Vec<_>>>()?;
    if sources.is_empty() || sources.len() > MAX_SOURCES || !distinct(&sources) {
        return Err(invalid());
    }
    let talk = match body.conversation.as_str() {
        "" => "default".to_owned(),
        id if id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_graphic()) => id.to_owned(),
        _ => return Err(invalid()),
    };
    if body.allow.len() > 256 || body.allow.iter().any(|entry| entry.len() > 200) {
        return Err(invalid());
    }
    let origins: Vec<Url> = sources
        .iter()
        .filter_map(|source| source.origin.clone())
        .collect();
    let account = app
        .clone()
        .blocking(move |state| {
            state.db(|db| {
                let account = owner(db, &token)?;
                for origin in &origins {
                    t3::require_allowed(state, db, origin)?;
                }
                Ok(account)
            })
        })
        .await?;
    let mut gateway = Gateway {
        app: &app,
        account,
        talk,
        sources,
        allow: body.allow,
    };
    let outcome = match body.action {
        Action::Sync => gateway.sync().await,
        Action::Find {
            openai_key,
            request,
            names,
            machine,
            extras,
        } => {
            gateway
                .find(openai_key, request, names, machine, extras)
                .await
        }
        Action::Call {
            tool,
            args,
            machine,
        } => gateway.use_tool(tool, args, machine).await,
        Action::Approve { id } => gateway.approve(id).await,
        Action::More { handle } => gateway.more(handle),
        Action::Threads { query, machine } => gateway.threads(query, machine).await,
        Action::Thread { thread, machine } => gateway.thread(thread, machine).await,
        Action::Send {
            thread,
            message,
            machine,
        } => gateway.send(thread, message, machine).await,
    };
    match outcome {
        Ok(value) | Err(Flow::Soft(value)) => Ok(Json(value)),
        Err(Flow::Hard(error)) => Err(error),
    }
}

fn source(input: &SourceIn) -> Result<Source> {
    let graphic = |text: &str, max: usize| {
        text.len() <= max && text.bytes().all(|byte| byte.is_ascii_graphic())
    };
    let name = input.name.trim();
    if input.id.is_empty()
        || !graphic(&input.id, 64)
        || name.is_empty()
        || name.chars().count() > 40
        || name.chars().any(char::is_control)
        || !graphic(&input.token, 8192)
        || !graphic(&input.send_token, 8192)
    {
        return Err(invalid());
    }
    let (origin, endpoint) = match input.kind {
        SourceKind::T3 => {
            let origin = t3::parse_origin(&input.url)?;
            let endpoint = origin.join("/mcp").map_err(|_| invalid())?;
            (Some(origin), endpoint)
        }
        SourceKind::Mcp => (None, public_endpoint(&input.url)?),
    };
    let mut hash = Sha256::new();
    hash.update(endpoint.as_str().as_bytes());
    hash.update([0]);
    hash.update(input.token.as_bytes());
    Ok(Source {
        id: input.id.clone(),
        name: name.to_owned(),
        t3: input.kind == SourceKind::T3,
        origin,
        endpoint,
        token: input.token.clone(),
        send_token: input.send_token.clone(),
        fingerprint: hash.finalize().into(),
        tools: Arc::new(Vec::new()),
        session: None,
        refused: Vec::new(),
        problem: None,
        environment: None,
    })
}

/// Other MCP servers are reached over the public internet only: HTTPS with a certificate for a DNS
/// name, never an address inside the private network the backend sits in.
fn public_endpoint(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| invalid())?;
    let named = matches!(url.host(), Some(url::Host::Domain(domain)) if domain.contains('.') && domain != "localhost");
    if url.scheme() != "https"
        || !named
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error(StatusCode::BAD_REQUEST, "tools_invalid_server"));
    }
    Ok(url)
}

fn distinct(sources: &[Source]) -> bool {
    sources.iter().enumerate().all(|(index, source)| {
        sources[..index].iter().all(|earlier| {
            earlier.id != source.id && !earlier.name.eq_ignore_ascii_case(&source.name)
        })
    })
}

struct Gateway<'a> {
    app: &'a App,
    account: String,
    talk: String,
    sources: Vec<Source>,
    allow: Vec<String>,
}

impl Gateway<'_> {
    fn tools(&self) -> &Tools {
        &self.app.0.tools
    }

    fn accounts(&self) -> MutexGuard<'_, HashMap<String, Account>> {
        self.tools()
            .accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn with_talk<T>(&self, use_talk: impl FnOnce(&mut Talk) -> T) -> T {
        let mut accounts = self.accounts();
        let now = Instant::now();
        let account = accounts
            .entry(self.account.clone())
            .or_insert_with(|| Account {
                used: now,
                sources: HashMap::new(),
                links: HashMap::new(),
                down: HashMap::new(),
                talks: HashMap::new(),
            });
        account.used = now;
        account
            .talks
            .retain(|_, talk| now.duration_since(talk.used) < TALK_IDLE);
        if account.talks.len() >= 8
            && !account.talks.contains_key(&self.talk)
            && let Some(oldest) = account
                .talks
                .iter()
                .min_by_key(|(_, talk)| talk.used)
                .map(|(id, _)| id.clone())
        {
            account.talks.remove(&oldest);
        }
        let talk = account
            .talks
            .entry(self.talk.clone())
            .or_insert_with(|| Talk {
                used: now,
                refs: Refs::default(),
                stored: HashMap::new(),
                pending: HashMap::new(),
                counter: 0,
            });
        talk.used = now;
        talk.pending
            .retain(|_, pending| now.duration_since(pending.at) < CONFIRM_WITHIN);
        use_talk(talk)
    }

    fn http(&self, source: &Source) -> &Client {
        if source.t3 {
            self.app.0.t3.http()
        } else {
            &self.tools().http
        }
    }

    async fn list(
        &self,
        source: &Source,
    ) -> std::result::Result<(Vec<ToolDef>, Option<String>), mcp::Failure> {
        let _permit = self.tools().slots.acquire().await;
        let mut session =
            mcp::Session::open(self.http(source), &source.endpoint, &source.token, None).await?;
        let raw = session.list_tools().await?;
        Ok((
            raw.iter().filter_map(ToolDef::parse).collect(),
            session.id().map(str::to_owned),
        ))
    }

    async fn call(
        &self,
        source: usize,
        tool: &str,
        args: &Value,
    ) -> std::result::Result<mcp::ToolResult, mcp::Failure> {
        let source = &self.sources[source];
        // A linked machine is the connected machine's tools, told where to act.
        let elsewhere = source.environment.as_ref().map(|environment| {
            let mut args = args.as_object().cloned().unwrap_or_default();
            args.insert(ENVIRONMENT.to_owned(), json!(environment));
            Value::Object(args)
        });
        let _permit = self.tools().slots.acquire().await;
        let mut session = mcp::Session::open(
            self.http(source),
            &source.endpoint,
            &source.token,
            source.session.clone(),
        )
        .await?;
        session
            .call_tool(tool, elsewhere.as_ref().unwrap_or(args))
            .await
    }

    /// Adds the machines that connected ones are linked to in T3 Code, so that connecting one
    /// machine reaches the rest. A machine that is also connected directly is not added twice.
    async fn link(&mut self, force: bool) -> Vec<Value> {
        let state = &self.app.0.tools;
        let now = Instant::now();
        let direct = self.sources.len();
        // Per connected machine: its own environment and the `(environment, label)` pairs it reaches.
        type Reach = (Option<String>, Vec<(String, String)>);
        let mut known: Vec<Option<Reach>> = vec![None; direct];
        let mut ask = Vec::new();
        {
            let accounts = state
                .accounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let account = accounts.get(&self.account);
            for (index, source) in self.sources.iter().enumerate() {
                if !source.t3
                    || source.problem.is_some()
                    || !source.tools.iter().any(|tool| tool.name == LINKS)
                {
                    continue;
                }
                match account.and_then(|account| account.links.get(&source.id)) {
                    Some(links)
                        if !force
                            && links.fingerprint == source.fingerprint
                            && now.duration_since(links.at) < FRESH =>
                    {
                        known[index] = Some((links.own.clone(), links.reachable.clone()));
                    }
                    _ => ask.push(index),
                }
            }
        }
        let nothing = json!({});
        let answers = join_all(ask.iter().map(|&index| self.call(index, LINKS, &nothing))).await;
        for (&index, answer) in ask.iter().zip(answers) {
            // A machine that cannot say is asked again next time.
            let Some(body) = answer.ok().and_then(|result| result.structured) else {
                continue;
            };
            let text = |value: &Value, key: &str| {
                value.get(key).and_then(Value::as_str).map(str::to_owned)
            };
            let own = text(&body, "environmentId");
            let reachable: Vec<(String, String)> = body
                .get("links")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|link| link.get("status").and_then(Value::as_str) == Some("reachable"))
                .filter_map(|link| Some((text(link, "environmentId")?, text(link, "label")?)))
                .collect();
            let source = &self.sources[index];
            let mut accounts = state
                .accounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(account) = accounts.get_mut(&self.account) {
                account.links.insert(
                    source.id.clone(),
                    Links {
                        fingerprint: source.fingerprint,
                        at: now,
                        own: own.clone(),
                        reachable: reachable.clone(),
                    },
                );
            }
            known[index] = Some((own, reachable));
        }
        let mut taken: Vec<String> = known
            .iter()
            .flatten()
            .filter_map(|(own, _)| own.clone())
            .collect();
        let mut reports = Vec::new();
        for (index, links) in known.iter().enumerate() {
            let Some((_, reachable)) = links else {
                continue;
            };
            for (environment, label) in reachable {
                if self.sources.len() >= MAX_SOURCES || taken.contains(environment) {
                    continue;
                }
                taken.push(environment.clone());
                let through = &self.sources[index];
                // Only tools that can be told where to act: the rest would act on the connected machine.
                let tools: Vec<ToolDef> = through
                    .tools
                    .iter()
                    .filter(|tool| tool.has(ENVIRONMENT))
                    .cloned()
                    .collect();
                let label: String = label
                    .chars()
                    .filter(|letter| !letter.is_control())
                    .take(40)
                    .collect();
                let label = label.trim();
                let name = if label.is_empty()
                    || self
                        .sources
                        .iter()
                        .any(|other| other.name.eq_ignore_ascii_case(label))
                {
                    format!(
                        "{} via {}",
                        if label.is_empty() { "Machine" } else { label },
                        through.name
                    )
                } else {
                    label.to_owned()
                };
                let source = Source {
                    id: format!("{}~{environment}", through.id),
                    name,
                    t3: true,
                    origin: None,
                    endpoint: through.endpoint.clone(),
                    token: through.token.clone(),
                    send_token: String::new(),
                    fingerprint: through.fingerprint,
                    tools: Arc::new(tools),
                    session: through.session.clone(),
                    refused: through.refused.clone(),
                    problem: None,
                    environment: Some(environment.clone()),
                };
                reports.push(
                    json!({"id": source.id, "name": source.name, "tools": source.tools.len(),
                    "through": through.name}),
                );
                self.sources.push(source);
            }
        }
        reports
    }

    /// Gives every source its tool list, from memory when it is fresh and from the machine otherwise.
    async fn load(&mut self, force: bool) -> Vec<Value> {
        // Borrowing the state through the app reference leaves `self.sources` free to change below.
        let state = &self.app.0.tools;
        // Linked machines are worked out afresh from the connected ones each time.
        self.sources.retain(|source| source.environment.is_none());
        let mut stale = Vec::new();
        {
            let mut accounts = state
                .accounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            accounts.retain(|_, account| now.duration_since(account.used) < ACCOUNT_IDLE);
            if accounts.len() >= 64
                && !accounts.contains_key(&self.account)
                && let Some(oldest) = accounts
                    .iter()
                    .min_by_key(|(_, account)| account.used)
                    .map(|(id, _)| id.clone())
            {
                accounts.remove(&oldest);
            }
            let known = accounts.get(&self.account);
            for (index, source) in self.sources.iter_mut().enumerate() {
                // Asking a machine that just failed to answer would cost every request the full wait.
                let down = known
                    .and_then(|account| account.down.get(&source.id))
                    .filter(|(at, _)| !force && now.duration_since(*at) < RETRY_AFTER);
                if let Some((_, problem)) = down {
                    source.problem = Some(*problem);
                    continue;
                }
                match known.and_then(|account| account.sources.get(&source.id)) {
                    Some(listed)
                        if !force
                            && listed.fingerprint == source.fingerprint
                            && now.duration_since(listed.at) < FRESH =>
                    {
                        source.tools = listed.tools.clone();
                        source.session = listed.session.clone();
                        source.refused = listed.refused.clone();
                    }
                    other => {
                        // A refusal stands until the machine changes that tool's definition.
                        source.refused = other
                            .map(|listed| listed.refused.clone())
                            .unwrap_or_default();
                        stale.push(index);
                    }
                }
            }
        }
        let listed = join_all(stale.iter().map(|&index| self.list(&self.sources[index]))).await;
        let mut reports: Vec<Value> = self
            .sources
            .iter()
            .map(
                |source| json!({"id": source.id, "name": source.name, "tools": source.tools.len()}),
            )
            .collect();
        let now = Instant::now();
        for (&index, listed) in stale.iter().zip(listed) {
            let source = &mut self.sources[index];
            match listed {
                Ok((tools, session)) => {
                    source.tools = Arc::new(tools);
                    source.session = session;
                }
                Err(failure) => source.problem = Some(failure_code(&failure)),
            }
            let mut accounts = state
                .accounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let account = accounts
                .entry(self.account.clone())
                .or_insert_with(|| Account {
                    used: now,
                    sources: HashMap::new(),
                    links: HashMap::new(),
                    down: HashMap::new(),
                    talks: HashMap::new(),
                });
            let report = &mut reports[index];
            if let Some(problem) = source.problem {
                // A machine that is offline keeps nothing cached and is left alone for a while.
                account.sources.remove(&source.id);
                account.down.insert(source.id.clone(), (now, problem));
                report["error"] = json!(problem);
                continue;
            }
            account.down.remove(&source.id);
            if let Some(before) = account.sources.get(&source.id) {
                let names = |from: &[ToolDef], other: &[ToolDef], changed: bool| -> Vec<String> {
                    from.iter()
                        .filter(|tool| {
                            match other.iter().find(|candidate| candidate.name == tool.name) {
                                Some(candidate) => changed && candidate.hash != tool.hash,
                                None => !changed,
                            }
                        })
                        .map(|tool| tool.name.clone())
                        .take(30)
                        .collect()
                };
                report["added"] = json!(names(&source.tools, &before.tools, false));
                report["removed"] = json!(names(&before.tools, &source.tools, false));
                report["changed"] = json!(names(&source.tools, &before.tools, true));
            }
            report["tools"] = json!(source.tools.len());
            source.refused.retain(|(name, hash)| {
                source
                    .tools
                    .iter()
                    .any(|tool| &tool.name == name && &tool.hash == hash)
            });
            account.sources.insert(
                source.id.clone(),
                Listed {
                    fingerprint: source.fingerprint,
                    at: now,
                    tools: source.tools.clone(),
                    session: source.session.clone(),
                    refused: source.refused.clone(),
                },
            );
        }
        reports.extend(self.link(force).await);
        reports
    }

    fn cards(&self) -> Vec<Card> {
        let mut cards: Vec<Card> = Vec::new();
        for (index, source) in self.sources.iter().enumerate() {
            for (position, tool) in source.tools.iter().enumerate() {
                if source
                    .refused
                    .iter()
                    .any(|(name, hash)| name == &tool.name && hash == &tool.hash)
                {
                    continue;
                }
                let key = if source.t3 {
                    tool.name.clone()
                } else {
                    format!("{}/{}", slug(&source.name), tool.name)
                };
                match cards.iter_mut().find(|card| card.key == key) {
                    Some(card) => card.sources.push(index),
                    None => cards.push(Card {
                        key,
                        source: index,
                        tool: position,
                        sources: vec![index],
                    }),
                }
            }
        }
        // A stable order keeps the picker's cached prefix identical between requests.
        cards.sort_by(|left, right| left.key.cmp(&right.key));
        cards
    }

    fn def(&self, card: &Card) -> &ToolDef {
        &self.sources[card.source].tools[card.tool]
    }

    /// The definition as a given machine has it; machines on different versions may disagree.
    fn def_on(&self, card: &Card, source: usize) -> &ToolDef {
        let name = &self.def(card).name;
        self.sources[source]
            .tools
            .iter()
            .find(|tool| &tool.name == name)
            .unwrap_or_else(|| self.def(card))
    }

    fn allowed(&self, card: &Card) -> bool {
        self.allowed_as(card, self.def(card))
    }

    /// An allowance names one definition; a machine whose definition differs is not covered by it.
    fn allowed_as(&self, card: &Card, def: &ToolDef) -> bool {
        self.allow.contains(&format!("{}@{}", card.key, def.hash))
    }

    fn machine(&self, name: &str) -> std::result::Result<Option<usize>, Flow> {
        let name = name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("any") {
            return Ok(None);
        }
        let wanted = name.to_lowercase();
        let named = |source: &Source| source.name.to_lowercase() == wanted;
        // A linked machine goes by its owner's label, such as "Alice's MacBook Air": part of a
        // name is enough when it fits one machine only.
        let partly = |source: &Source| {
            let known = source.name.to_lowercase();
            known.contains(&wanted) || wanted.contains(&known)
        };
        let mut partial = self
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| partly(source));
        let only = match (partial.next(), partial.next()) {
            (Some((index, _)), None) => Some(index),
            _ => None,
        };
        self.sources
            .iter()
            .position(named)
            .or(only)
            .map(Some)
            .ok_or_else(|| {
                Flow::Soft(json!({"error": "unknown_machine", "say": "No connected machine has that name.",
                    "machines": self.sources.iter().map(|source| &source.name).collect::<Vec<_>>()}))
            })
    }

    fn unavailable(&self) -> Vec<Value> {
        self.sources
            .iter()
            .filter_map(|source| {
                source
                    .problem
                    .map(|problem| json!({"machine": source.name, "error": problem}))
            })
            .collect()
    }

    async fn sync(&mut self) -> Outcome {
        let reports = self.load(true).await;
        let names = self.names().await;
        let cards = self.cards();
        let none = Map::new();
        let count = |wanted: fn(Tier) -> bool| {
            cards
                .iter()
                .filter(|card| {
                    wanted(self.def(card).tier(
                        self.sources[card.source].t3,
                        &none,
                        self.allowed(card),
                    ))
                })
                .count()
        };
        Ok(json!({
            "sources": reports,
            "names": names,
            "tools": cards.len(),
            "runs_at_once": count(|tier| tier == Tier::Read),
            "asks_first": count(|tier| matches!(tier, Tier::Write | Tier::Destructive)),
            "blocked": cards.iter()
                .filter(|card| self.def(card).tier(self.sources[card.source].t3, &none, false) == Tier::Blocked)
                .map(|card| json!({"tool": card.key, "allow": format!("{}@{}", card.key, self.def(card).hash),
                    "does": self.def(card).does, "allowed": self.allowed(card)}))
                .collect::<Vec<_>>(),
        }))
    }

    async fn find(
        &mut self,
        key: String,
        request: String,
        names: Vec<String>,
        machine: String,
        extras: Vec<Extra>,
    ) -> Outcome {
        let request = request.trim();
        let plugin = |extra: &Extra| {
            extra.key.starts_with("plugin/")
                && extra.key.len() <= 80
                && extra.key.bytes().all(|byte| byte.is_ascii_graphic())
                && extra.does.chars().count() <= 300
                && !extra.does.chars().any(char::is_control)
        };
        if extras.len() > 32 || !extras.iter().all(plugin) {
            return Err(invalid().into());
        }
        if key.len() < 20
            || key.len() > 300
            || !key.bytes().all(|byte| byte.is_ascii_graphic())
            || request.is_empty()
            || request.chars().count() > 2000
            || names.len() > 4
            || names.iter().any(|name| name.chars().count() > 200)
        {
            return Err(invalid().into());
        }
        self.load(false).await;
        let only = self.machine(&machine)?;
        let cards: Vec<Card> = self
            .cards()
            .into_iter()
            .filter(|card| only.is_none_or(|index| card.sources.contains(&index)))
            .collect();
        if cards.is_empty() && extras.is_empty() {
            return Err(self.nothing_listed());
        }
        let mut entries: Vec<(String, String)> = cards
            .iter()
            .map(|card| (card.key.clone(), self.def(card).does.clone()))
            .collect();
        entries.extend(
            extras
                .iter()
                .filter(|extra| cards.iter().all(|card| card.key != extra.key))
                .map(|extra| (extra.key.clone(), extra.does.clone())),
        );
        entries.sort();
        let ranking = decide::rank(
            &self.tools().http,
            &self.tools().openai,
            &key,
            &entries,
            request,
        )
        .await
        .map_err(|failure| match failure {
            decide::Failure::KeyRejected => Error(StatusCode::FORBIDDEN, "openai_key_rejected"),
            decide::Failure::Unreachable | decide::Failure::Malformed => {
                Error(StatusCode::BAD_GATEWAY, "picker_unavailable")
            }
        })?;
        // A pick is a tool on a machine, or something the phone runs itself.
        let picks: Vec<(std::result::Result<&Card, &Extra>, f64)> = ranking
            .picks
            .iter()
            .filter_map(|(value, probability)| {
                let card = cards.iter().find(|card| &card.key == value).map(Ok);
                card.or_else(|| extras.iter().find(|extra| &extra.key == value).map(Err))
                    .map(|pick| (pick, *probability))
            })
            .take(3)
            .collect();
        let names: Vec<String> = names
            .into_iter()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        // A sure pick that only reads runs here, which saves the voice model a whole turn.
        let mut tried = None;
        if let Some((Ok(card), _)) = picks.first()
            && ranking.confidence >= RUN_CONFIDENCE
            && let Ok(plan) = self.plan(card, Map::new(), &names, only).await
            && plan.tier == Tier::Read
        {
            match self.run(card, plan).await {
                // The machine refused: the model still gets the candidates and the reason.
                Err(Flow::Soft(refused)) => tried = Some(refused),
                done => return done,
            }
        }
        // What voice may not do is refused at once when that is what the user asked for.
        let fits = ranking.fits;
        if fits
            && let Some((Ok(card), _)) = picks.first()
            && self.blocked(card)
        {
            return Err(blocked());
        }
        let matches: Vec<Value> = picks
            .iter()
            .filter(|(_, probability)| *probability >= CANDIDATE_MIN)
            // What voice may not do is a dead end for the model, so it is not offered.
            .filter(|(pick, _)| !pick.is_ok_and(|card| self.blocked(card)))
            .map(|(pick, _)| match pick {
                Ok(card) => self.describe(card),
                Err(extra) => json!({"tool": extra.key, "does": extra.does, "confirm": "phone", "runs_on": "phone",
                    "args": {"input": "string, required. What to send to the plugin, as text or a JSON string"}}),
            })
            .collect();
        let mut out = json!({"matches": matches});
        // Small voice models tend to stop at the candidates, or to use the nearest one whatever it
        // does; the reply itself says what comes next.
        out["next"] = json!(if !fits {
            NO_TOOL
        } else if matches.is_empty() {
            "No tool was found for this. Tell the user so and ask what they meant."
        } else {
            "Nothing has run yet. Call use_tool with the fitting tool from matches and its args."
        });
        if !matches.is_empty() {
            out["confidence"] = json!((ranking.confidence * 100.0).round() / 100.0);
        }
        if let Some(tried) = tried {
            out["tried"] = tried;
        }
        Ok(out)
    }

    fn nothing_listed(&self) -> Flow {
        if self.sources.iter().all(|source| source.problem.is_some()) {
            Flow::Soft(
                json!({"error": "machines_unreachable", "say": "None of the connected machines answered.",
                "unavailable": self.unavailable()}),
            )
        } else {
            soft("no_tools", "The connected machines offer no tools.")
        }
    }

    /// Whether voice may not use the tool at all.
    fn blocked(&self, card: &Card) -> bool {
        let t3 = self.sources[card.source].t3;
        self.def(card).tier(t3, &Map::new(), self.allowed(card)) == Tier::Blocked
    }

    fn describe(&self, card: &Card) -> Value {
        let def = self.def(card);
        let t3 = self.sources[card.source].t3;
        let confirm = match def.tier(t3, &Map::new(), self.allowed(card)) {
            Tier::Read => "none",
            Tier::Write | Tier::Destructive => "phone",
            Tier::Blocked => "blocked",
        };
        let mut out = json!({"tool": card.key, "does": def.does, "args": def.signature(), "confirm": confirm});
        if card.sources.len() > 1 {
            out["machines"] = json!(
                card.sources
                    .iter()
                    .map(|&index| &self.sources[index].name)
                    .collect::<Vec<_>>()
            );
        }
        out
    }

    /// Turns what the model said into arguments each target machine accepts.
    async fn plan(
        &self,
        card: &Card,
        mut args: Map<String, Value>,
        names: &[String],
        only: Option<usize>,
    ) -> std::result::Result<Plan, Flow> {
        for hidden in HIDDEN {
            args.remove(hidden);
        }
        let def = self.def(card);
        let t3 = self.sources[card.source].t3;
        let mut sources: Vec<usize> = card
            .sources
            .iter()
            .copied()
            .filter(|index| only.is_none_or(|wanted| wanted == *index))
            .collect();
        if sources.is_empty() {
            return Err(soft(
                "not_on_machine",
                "That machine does not offer this tool.",
            ));
        }
        let mut shown = Vec::new();
        let mut note = None;
        // Tokens such as `#4` stand for identifiers the model saw in earlier answers.
        let tokens: Vec<(String, String)> = args
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_str()
                    .filter(|text| text.starts_with('#'))
                    .map(|text| (name.clone(), text.to_owned()))
            })
            .collect();
        for (name, token) in tokens {
            let known = self.with_talk(|talk| {
                talk.refs
                    .identifier(&token)
                    .map(|(value, label)| (value.to_owned(), label.to_owned()))
            });
            let Some((value, label)) = known else {
                return Err(soft(
                    "unknown_reference",
                    "That reference is not from this conversation. Look the item up again.",
                ));
            };
            if !label.is_empty() {
                shown.push((name.trim_end_matches("Id").to_owned(), label));
            }
            args.insert(name, json!(value));
        }
        let text = |args: &Map<String, Value>, key: &str| {
            args.get(key).and_then(Value::as_str).map(str::to_owned)
        };
        if t3 && def.has("threadId") && (args.contains_key("threadId") || !names.is_empty()) {
            let wanted = text(&args, "threadId")
                .or_else(|| names.first().cloned())
                .unwrap_or_default();
            let (source, id, title) = self.resolve(Kind::Thread, &wanted, &sources).await?;
            args.insert("threadId".to_owned(), json!(id));
            sources = vec![source];
            shown.push(("thread".to_owned(), title));
        } else {
            let query = ["query", "q", "search"]
                .into_iter()
                .find(|key| def.has(key) && !args.contains_key(*key));
            let explicit = text(&args, "projectId");
            let heard = names.first().cloned();
            if t3 && def.has("projectId") && (explicit.is_some() || heard.is_some()) {
                let wanted = explicit
                    .clone()
                    .or_else(|| heard.clone())
                    .unwrap_or_default();
                let about_threads =
                    matches!(def.name.as_str(), "t3_thread_list" | "t3_thread_search");
                match self.project(&wanted, &sources, about_threads).await {
                    Ok((source, id, title)) => {
                        args.insert("projectId".to_owned(), json!(id));
                        sources = vec![source];
                        shown.push(("project".to_owned(), title));
                    }
                    // Threads are not kept where the name points: look everywhere and say so.
                    Err(Flow::Soft(reply)) if reply["error"] == "no_threads" => {
                        args.remove("projectId");
                        if def.has("allProjects") {
                            args.insert("allProjects".to_owned(), json!(true));
                        }
                        note = reply["say"].as_str().map(str::to_owned);
                    }
                    // A name the user said that is no project is most likely what to search for.
                    Err(Flow::Soft(reply))
                        if explicit.is_none()
                            && reply["error"] == "not_found"
                            && query.is_some() =>
                    {
                        args.insert(query.unwrap_or_default().to_owned(), json!(wanted));
                    }
                    Err(other) => return Err(other),
                }
            } else if let (Some(query), Some(name)) = (query, heard) {
                args.insert(query.to_owned(), json!(name));
            }
        }
        sources.truncate(FAN_OUT);
        let mut targets = Vec::new();
        // Machines on different versions may define the tool differently: each is judged by its own
        // definition, and the strictest verdict decides how the whole call is treated.
        let mut tier = Tier::Read;
        for source in sources {
            let def = self.def_on(card, source);
            let mut args = args.clone();
            def.defaults(t3, &mut args);
            if let Err(problem) = def.validate(&mut args) {
                return Err(Flow::Soft(
                    json!({"error": "invalid_args", "say": problem, "tool": card.key, "args": def.signature()}),
                ));
            }
            tier = tier.max(def.tier(t3, &args, self.allowed_as(card, def)));
            targets.push((source, args));
        }
        // A tool voice may not use is refused before anything is asked about it.
        if !matches!(tier, Tier::Read | Tier::Blocked) {
            if targets.len() > 1 {
                return Err(Flow::Soft(
                    json!({"error": "machine_required", "say": "Say which machine to use.",
                    "machines": targets.iter().map(|(index, _)| &self.sources[*index].name).collect::<Vec<_>>()}),
                ));
            }
            for (source, args) in &mut targets {
                if self.def_on(card, *source).has("clientRequestId") {
                    // The same id on a retry lets the server recognise a repeated request.
                    args.insert("clientRequestId".to_owned(), json!(hex(&random::<12>()?)));
                }
            }
        }
        Ok(Plan {
            targets,
            tier,
            shown,
            note,
        })
    }

    /// Finds a thread or project from a short reference, an identifier or a spoken title.
    async fn resolve(
        &self,
        kind: Kind,
        wanted: &str,
        sources: &[usize],
    ) -> std::result::Result<Named, Flow> {
        if let Some(found) = self.direct(kind, wanted, sources)? {
            return Ok(found);
        }
        let found = self.titled(kind, wanted, sources).await;
        self.choose(kind, wanted, found)
    }

    /// Finds the project a tool should work in. Where the tool lists or searches threads, a
    /// project that holds none does not count; when none is left, `no_threads` names them.
    async fn project(
        &self,
        wanted: &str,
        sources: &[usize],
        holding_threads: bool,
    ) -> std::result::Result<Named, Flow> {
        let direct = self.direct(Kind::Project, wanted, sources)?;
        let certain = direct.is_some();
        let mut found = match direct {
            Some(found) => vec![found],
            None => self.titled(Kind::Project, wanted, sources).await,
        };
        if holding_threads && !found.is_empty() {
            found.truncate(FAN_OUT);
            let counted = join_all(
                found
                    .iter()
                    .map(|(source, id, _)| self.thread_count(*source, id)),
            )
            .await;
            let titles: Vec<String> = found.iter().map(|(_, _, title)| title.clone()).collect();
            let mut counted = counted.into_iter();
            // A count that could not be read leaves the project in.
            found.retain(|_| counted.next().flatten() != Some(0));
            if found.is_empty() {
                let (noun, verb) = if titles.len() == 1 {
                    ("project", "holds")
                } else {
                    ("projects", "hold")
                };
                return Err(Flow::Soft(json!({"error": "no_threads", "say": format!(
                    "The {noun} {} {verb} no threads, so every project was covered instead.",
                    titles.join(" and "))})));
            }
        }
        if certain {
            return Ok(found.swap_remove(0));
        }
        self.choose(Kind::Project, wanted, found)
    }

    async fn thread_count(&self, source: usize, project: &str) -> Option<u64> {
        let args = json!({"projectId": project, "limit": 1});
        let listed = self.call(source, "t3_thread_list", &args).await.ok()?;
        listed.structured?.get("total")?.as_u64()
    }

    /// What a short reference or an identifier points at, when `wanted` is one.
    fn direct(
        &self,
        kind: Kind,
        wanted: &str,
        sources: &[usize],
    ) -> std::result::Result<Option<Named>, Flow> {
        let wanted = wanted.trim();
        let what = noun(kind);
        if wanted.is_empty() {
            return Err(soft(
                "name_required",
                &format!("Say which {what} you mean."),
            ));
        }
        let known = self.with_talk(|talk| {
            talk.refs
                .lookup(wanted)
                .map(|(kind, entity)| (kind, entity.clone()))
        });
        if let Some((found, entity)) = known {
            let source = self
                .sources
                .iter()
                .position(|source| source.id == entity.source);
            return match source {
                Some(source) if found == kind && sources.contains(&source) => {
                    Ok(Some((source, entity.id, entity.title)))
                }
                _ => Err(soft(
                    "wrong_reference",
                    &format!("That reference is not a {what} on this machine."),
                )),
            };
        }
        if identifier(wanted) {
            return match sources {
                [source] => Ok(Some((*source, wanted.to_owned(), wanted.to_owned()))),
                _ => Err(soft("machine_required", "Say which machine that is on.")),
            };
        }
        Ok(None)
    }

    /// Threads or projects whose title carries the spoken words.
    async fn titled(&self, kind: Kind, wanted: &str, sources: &[usize]) -> Vec<Named> {
        let wanted = wanted.trim();
        if kind == Kind::Project {
            let needle = wanted.to_lowercase();
            let mut found = self
                .rows(
                    sources,
                    "t3_project_list",
                    &json!({"limit": 50}),
                    "projects",
                    "id",
                )
                .await;
            found.retain(|(_, _, title)| title.to_lowercase().contains(&needle));
            return found;
        }
        // The owner's own threads come first; a helper an agent spawned is found only by a title
        // nothing else carries; after that the words may come from the conversation itself.
        let lookups = [
            (
                "t3_thread_list",
                json!({"allProjects": true, "titleContains": wanted, "limit": PAGE, "includeSubagents": false}),
                "threads",
            ),
            (
                "t3_thread_list",
                json!({"allProjects": true, "titleContains": wanted, "limit": PAGE}),
                "threads",
            ),
            (
                "t3_thread_search",
                json!({"query": wanted, "limit": PAGE}),
                "matches",
            ),
        ];
        for (tool, args, rows) in lookups {
            let found = self.rows(sources, tool, &args, rows, "threadId").await;
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// The one entry a spoken title means, or a question about which.
    fn choose(
        &self,
        kind: Kind,
        wanted: &str,
        mut found: Vec<Named>,
    ) -> std::result::Result<Named, Flow> {
        let what = noun(kind);
        let wanted = wanted.trim();
        let exact: Vec<usize> = found
            .iter()
            .enumerate()
            .filter(|(_, row)| row.2.to_lowercase() == wanted.to_lowercase())
            .map(|(index, _)| index)
            .collect();
        let choice = match (found.len(), exact.as_slice()) {
            (1, _) => Some(0),
            (_, [index]) => Some(*index),
            _ => None,
        };
        if let Some(index) = choice {
            let (source, id, title) = found.swap_remove(index);
            self.with_talk(|talk| talk.refs.name(kind, &id, &self.sources[source].id, &title));
            return Ok((source, id, title));
        }
        if found.is_empty() {
            return Err(soft("not_found", &format!("No {what} matches that name.")));
        }
        let options: Vec<Value> = self.with_talk(|talk| {
            found
                .iter()
                .take(PAGE)
                .map(|(source, id, title)| {
                    let source = &self.sources[*source];
                    json!({"ref": talk.refs.name(kind, id, &source.id, title), "title": title, "machine": source.name})
                })
                .collect()
        });
        Err(Flow::Soft(
            json!({"error": "ambiguous", "say": format!("Several {what}s match. Ask which one."), "options": options}),
        ))
    }

    /// `args` without what this machine's version of the tool does not declare.
    fn fitted(&self, source: usize, tool: &str, args: &Value) -> Value {
        let def = self.sources[source]
            .tools
            .iter()
            .find(|def| def.name == tool);
        match (def, args) {
            (Some(def), Value::Object(given)) => Value::Object(
                given
                    .iter()
                    .filter(|(name, _)| def.has(name))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            ),
            _ => args.clone(),
        }
    }

    /// Rows of a list tool across machines as `(source, id, title)`.
    async fn rows(
        &self,
        sources: &[usize],
        tool: &str,
        args: &Value,
        rows: &str,
        id: &str,
    ) -> Vec<Named> {
        let offering: Vec<usize> = sources
            .iter()
            .copied()
            .filter(|&index| {
                self.sources[index].t3
                    && self.sources[index].tools.iter().any(|def| def.name == tool)
            })
            .collect();
        let results = join_all(offering.iter().map(|&index| {
            let args = self.fitted(index, tool, args);
            async move { self.call(index, tool, &args).await }
        }))
        .await;
        let mut found = Vec::new();
        for (&index, result) in offering.iter().zip(results) {
            let Ok(result) = result else { continue };
            let Some(list) = result
                .structured
                .as_ref()
                .and_then(|value| value.get(rows))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for row in list {
                if let (Some(id), Some(title)) = (
                    row.get(id).and_then(Value::as_str),
                    row.get("title").and_then(Value::as_str),
                ) && !found
                    .iter()
                    .any(|(source, known, _): &(usize, String, String)| {
                        *source == index && known == id
                    })
                {
                    found.push((index, id.to_owned(), title.to_owned()));
                }
            }
        }
        found
    }

    async fn run(&self, card: &Card, plan: Plan) -> Outcome {
        let def = self.def(card);
        let calls = plan.targets.iter().map(|(source, args)| {
            let args = Value::Object(args.clone());
            async move { self.call(*source, &def.name, &args).await }
        });
        let results = join_all(calls).await;
        let budget = BUDGET / plan.targets.len().max(1);
        let mut answers = Vec::new();
        let mut more = None;
        for ((source, _), result) in plan.targets.iter().zip(results) {
            let (value, handle) = self.answer(*source, &def.name, result, budget, more.is_none());
            more = more.or(handle);
            answers.push((self.sources[*source].name.clone(), value));
        }
        let mut out = json!({"ran": card.key});
        if let Some(note) = plan.note {
            out["note"] = json!(note);
        }
        if answers.len() == 1 {
            let (machine, value) = answers.remove(0);
            if let Some(error) = value
                .get("error")
                .filter(|_| value.get("ran_failed").is_some())
            {
                let mut refused = json!({"error": error, "tool": card.key, "machine": machine, "detail": value["detail"]});
                if let Some(say) = value.get("say") {
                    refused["say"] = say.clone();
                }
                return Err(Flow::Soft(refused));
            }
            if value.is_null() {
                out["empty"] = json!(true);
            }
            out["result"] = value;
            if self.sources.len() > 1 {
                out["machine"] = json!(machine);
            }
        } else {
            out["results"] = Value::Object(answers.into_iter().collect());
        }
        if let Some(handle) = more {
            out["more"] = json!(handle);
        }
        Ok(out)
    }

    /// One machine's reply as something to say, plus a handle when part of a list was held back.
    fn answer(
        &self,
        source: usize,
        tool: &str,
        result: std::result::Result<mcp::ToolResult, mcp::Failure>,
        budget: usize,
        keep_rest: bool,
    ) -> (Value, Option<String>) {
        let result = match result {
            Err(failure) => {
                return (
                    json!({"error": failure_code(&failure), "ran_failed": true, "detail": failure_detail(&failure)}),
                    None,
                );
            }
            Ok(result) if result.failed => {
                let mut failure = json!({"error": "tool_failed", "ran_failed": true, "detail": brief(&result.text, 300)});
                if result.text.contains("does not grant the") && result.text.contains("capability")
                {
                    // The machine lists this tool but refuses it to outside apps: stop offering it.
                    self.refuse(source, tool);
                    failure["say"] = json!("This machine does not let Jarvis use that capability.");
                }
                return (failure, None);
            }
            Ok(result) => result,
        };
        let raw = result
            .structured
            .or_else(|| serde_json::from_str(&result.text).ok())
            .unwrap_or(Value::String(result.text));
        let rows_are_projects = tool.starts_with("t3_project_");
        let source = &self.sources[source].id;
        self.with_talk(|talk| {
            let shaped = Shaper {
                refs: &mut talk.refs,
                source,
                now: super::now(),
                rows_are_projects,
            }
            .shape(&raw, budget);
            let handle = (keep_rest && !shaped.rest.is_empty()).then(|| {
                talk.counter += 1;
                if talk.stored.len() >= 8 {
                    talk.stored.clear();
                }
                let handle = format!("m{}", talk.counter);
                talk.stored.insert(
                    handle.clone(),
                    Stored {
                        rest: shaped.rest,
                        source: source.clone(),
                        rows_are_projects,
                    },
                );
                handle
            });
            (shaped.value, handle)
        })
    }

    fn refuse(&self, source: usize, tool: &str) {
        let source = &self.sources[source];
        let Some(hash) = source
            .tools
            .iter()
            .find(|def| def.name == tool)
            .map(|def| def.hash.clone())
        else {
            return;
        };
        if let Some(listed) = self
            .accounts()
            .get_mut(&self.account)
            .and_then(|account| account.sources.get_mut(&source.id))
            && !listed.refused.iter().any(|(name, _)| name == tool)
        {
            listed.refused.push((tool.to_owned(), hash));
        }
    }

    async fn use_tool(&mut self, tool: String, args: Value, machine: String) -> Outcome {
        self.load(false).await;
        let only = self.machine(&machine)?;
        let cards = self.cards();
        let Some(card) = cards.iter().find(|card| card.key == tool.trim()) else {
            return Err(if cards.is_empty() {
                self.nothing_listed()
            } else {
                soft(
                    "unknown_tool",
                    "No tool has that name. Use find_tool to get the exact name.",
                )
            });
        };
        let args = match args {
            Value::Object(args) => args,
            Value::Null => Map::new(),
            // Realtime models sometimes send nested arguments as a JSON string.
            Value::String(text) if text.trim().is_empty() => Map::new(),
            Value::String(text) => match serde_json::from_str(&text) {
                Ok(Value::Object(args)) => args,
                _ => return Err(soft("invalid_args", "Arguments must be a JSON object.")),
            },
            _ => return Err(soft("invalid_args", "Arguments must be a JSON object.")),
        };
        let plan = self.plan(card, args, &[], only).await?;
        match plan.tier {
            Tier::Read => self.run(card, plan).await,
            Tier::Blocked => Err(blocked()),
            tier => {
                let (source, args) = plan.targets.into_iter().next().ok_or_else(invalid)?;
                let machine = &self.sources[source];
                let mut lines = vec![format!("{} · {}", machine.name, card.key)];
                for (label, value) in &plan.shown {
                    lines.push(format!("{label}: {}", brief(value, 120)));
                }
                for (name, value) in args
                    .iter()
                    .filter(|(name, _)| !HIDDEN.contains(&name.as_str()) && !name.ends_with("Id"))
                    .take(6)
                {
                    let value = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    lines.push(format!("{name}: {}", brief(&value, 160)));
                }
                let act = Act::Tool {
                    source: machine.id.clone(),
                    tool: self.def(card).name.clone(),
                    key: card.key.clone(),
                    args: Value::Object(args),
                };
                self.confirm(
                    act,
                    lines.join("\n"),
                    if tier == Tier::Destructive {
                        "destructive"
                    } else {
                        "write"
                    },
                )
            }
        }
    }

    fn confirm(&self, act: Act, summary: String, risk: &str) -> Outcome {
        let id = hex(&random::<12>()?);
        self.with_talk(|talk| {
            if talk.pending.len() >= 8 {
                talk.pending.clear();
            }
            talk.pending.insert(
                id.clone(),
                Pending {
                    at: Instant::now(),
                    act,
                },
            );
        });
        Ok(json!({"confirm": {"id": id, "summary": summary, "risk": risk}}))
    }

    /// Runs an action the owner confirmed on the phone. An id works once and for two minutes.
    async fn approve(&mut self, id: String) -> Outcome {
        let Some(pending) = self.with_talk(|talk| talk.pending.remove(&id)) else {
            return Err(soft(
                "confirmation_expired",
                "That confirmation is no longer valid. Ask again.",
            ));
        };
        // Linked machines exist only once the connected ones are loaded.
        self.load(false).await;
        let position = |wanted: &str| self.sources.iter().position(|source| source.id == wanted);
        match pending.act {
            Act::Tool {
                source,
                tool,
                key,
                args,
            } => {
                let source = position(&source).ok_or_else(|| {
                    soft("machine_missing", "That machine is no longer connected.")
                })?;
                let result = self.call(source, &tool, &args).await;
                let (value, more) = self.answer(source, &tool, result, BUDGET, true);
                if value.get("ran_failed").is_some() {
                    return Err(Flow::Soft(
                        json!({"error": value["error"], "tool": key, "detail": value["detail"]}),
                    ));
                }
                let mut out = json!({"ran": key, "result": value});
                if let Some(handle) = more {
                    out["more"] = json!(handle);
                }
                Ok(out)
            }
            Act::Send {
                source,
                thread,
                message,
            } => {
                let source = position(&source).ok_or_else(|| {
                    soft("machine_missing", "That machine is no longer connected.")
                })?;
                if self.sources[source].environment.is_some() {
                    // A linked machine has no message path of its own here: T3's tool carries it.
                    let args = json!({"threadId": thread, "message": message});
                    let result = self.call(source, SEND, &args).await;
                    let (value, _) = self.answer(source, SEND, result, BUDGET, true);
                    if value.get("ran_failed").is_some() {
                        return Err(Flow::Soft(
                            json!({"error": value["error"], "detail": value["detail"],
                            "say": "T3 Code did not accept the message for that linked machine."}),
                        ));
                    }
                    return Ok(json!({"sent": true}));
                }
                let source = &self.sources[source];
                let origin = source.origin.as_ref().ok_or_else(invalid)?;
                self.app
                    .0
                    .t3
                    .dispatch(origin, &source.send_token, &thread, &message)
                    .await?;
                Ok(json!({"sent": true}))
            }
        }
    }

    fn more(&self, handle: String) -> Outcome {
        self.with_talk(|talk| {
            let Some(stored) = talk.stored.get_mut(&handle) else {
                return Err(soft(
                    "nothing_more",
                    "There is nothing more to read for that answer.",
                ));
            };
            let page: Vec<Value> = stored.rest.drain(..PAGE.min(stored.rest.len())).collect();
            let left = stored.rest.len();
            let (source, rows_are_projects) = (stored.source.clone(), stored.rows_are_projects);
            if left == 0 {
                talk.stored.remove(&handle);
            }
            let value = Shaper {
                refs: &mut talk.refs,
                source: &source,
                now: super::now(),
                rows_are_projects,
            }
            .shape(&Value::Array(page), BUDGET)
            .value;
            Ok(json!({"items": value, "left": left, "more": (left > 0).then_some(handle)}))
        })
    }

    /// What the user's work goes by on each machine: the titles of its projects and the
    /// repositories of recent pull requests. A voice model hears a name it has never seen as the
    /// nearest ordinary word, so the phone shows it these before the user speaks.
    async fn names(&self) -> Value {
        let sources = self.t3_sources(None, "t3_thread_list");
        let recent = json!({"allProjects": true, "limit": RELATED, "includeSubagents": false});
        let every = json!({"limit": 50});
        let (threads, projects) = tokio::join!(
            self.listed(&sources, &recent),
            self.rows(&sources, "t3_project_list", &every, "projects", "id"),
        );
        let mut names = Map::new();
        for &index in &sources {
            let titles = projects
                .iter()
                .filter(|(source, _, _)| *source == index)
                .map(|(_, _, title)| title.as_str());
            let repositories = threads
                .iter()
                .filter(|(source, _, _)| *source == index)
                .flat_map(|(_, threads, _)| threads.iter().flat_map(repositories))
                .map(|repository| repository.rsplit('/').next().unwrap_or(repository));
            let mut known: Vec<String> = Vec::new();
            for name in titles.chain(repositories) {
                let name: String = name.trim().chars().take(NAME).collect();
                if !name.is_empty() && !known.iter().any(|other| other.eq_ignore_ascii_case(&name))
                {
                    known.push(name);
                }
            }
            known.truncate(NAMES);
            if !known.is_empty() {
                names.insert(self.sources[index].name.clone(), json!(known));
            }
        }
        Value::Object(names)
    }

    fn t3_sources(&self, only: Option<usize>, tool: &str) -> Vec<usize> {
        (0..self.sources.len())
            .filter(|&index| only.is_none_or(|wanted| wanted == index))
            .filter(|&index| {
                self.sources[index].t3
                    && self.sources[index].tools.iter().any(|def| def.name == tool)
            })
            .collect()
    }

    /// Recent threads, or the threads a spoken word points at, on every machine at once. A word
    /// points at a thread through its title, through the project it lives in or through the
    /// repository of its pull requests; failing all of those, through the conversation itself.
    async fn threads(&mut self, query: String, machine: String) -> Outcome {
        let query = query.trim();
        if query.chars().count() > 200 {
            return Err(invalid().into());
        }
        self.load(false).await;
        let only = self.machine(&machine)?;
        let sources = self.t3_sources(only, "t3_thread_list");
        if sources.is_empty() {
            return Err(self.nothing_listed());
        }
        let gateway = &*self;
        // The helpers agents spawn for themselves would crowd out the owner's own threads.
        let own =
            |limit: usize| json!({"allProjects": true, "limit": limit, "includeSubagents": false});
        let mut found: Vec<(usize, Value)> = Vec::new();
        let mut total = 0;
        let page = if query.is_empty() { RECENT } else { PAGE };
        if query.is_empty() {
            // More than a page is read: T3 Code lists by `updatedAt`, which settling and housekeeping move.
            for (index, threads, count) in gateway.listed(&sources, &own(RELATED)).await {
                total += count;
                found.extend(threads.into_iter().map(|thread| (index, thread)));
            }
        } else {
            let mut titled = own(PAGE + 1);
            titled["titleContains"] = json!(query);
            let (recent, every) = (own(RELATED), json!({"limit": 50}));
            let (titled, recent, projects) = tokio::join!(
                gateway.listed(&sources, &titled),
                gateway.listed(&sources, &recent),
                gateway.rows(&sources, "t3_project_list", &every, "projects", "id"),
            );
            for (index, threads, count) in titled {
                total += count;
                found.extend(threads.into_iter().map(|thread| (index, thread)));
            }
            // A product is often the name of a project or a repository, not a word in the title.
            let needle = query.to_lowercase();
            let named = |text: &str| text.to_lowercase().contains(&needle);
            for (index, threads, _) in recent {
                for thread in threads {
                    let id = thread.get("threadId");
                    let project = thread.get("projectId").and_then(Value::as_str);
                    let related = repositories(&thread).any(named)
                        || projects.iter().any(|(source, project_id, title)| {
                            *source == index && Some(project_id.as_str()) == project && named(title)
                        });
                    let known = found
                        .iter()
                        .any(|(source, other)| *source == index && other.get("threadId") == id);
                    if related && !known {
                        total += 1;
                        found.push((index, thread));
                    }
                }
            }
        }
        // An open thread's date is its latest work. A settled thread's dates say when it was settled
        // or tidied, days after anything happened in it, so its latest run is read. Reading stops
        // once the page is made of threads whose time is known.
        let mut times: Vec<(i64, bool)> = found
            .iter()
            .map(|(_, thread)| (worked(thread).unwrap_or(0), settled(thread)))
            .collect();
        for _ in 0..DATING_ROUNDS {
            let mut order: Vec<usize> = (0..found.len()).collect();
            order.sort_by_key(|&row| std::cmp::Reverse(times[row].0));
            let unsure: Vec<usize> = order
                .into_iter()
                .take(page * 2)
                .filter(|&row| times[row].1)
                .collect();
            if unsure.is_empty() {
                break;
            }
            let runs = join_all(unsure.iter().map(|&row| {
                let (source, thread) = &found[row];
                gateway.last_run(*source, thread.get("threadId").and_then(Value::as_str))
            }))
            .await;
            for (row, run) in unsure.into_iter().zip(runs) {
                times[row] = (run.map_or(times[row].0, |at| at.min(times[row].0)), false);
            }
        }
        let now = super::now();
        let several = self.sources.len() > 1;
        let mut rows: Vec<(i64, Value)> = Vec::new();
        for ((index, thread), (updated, _)) in found.iter().zip(times) {
            let (Some(id), Some(title)) = (
                thread.get("threadId").and_then(Value::as_str),
                thread.get("title").and_then(Value::as_str),
            ) else {
                continue;
            };
            let source = &self.sources[*index];
            let mut row = json!({
                "ref": self.with_talk(|talk| talk.refs.name(Kind::Thread, id, &source.id, title)),
                "title": brief(title, 120),
                "state": state(thread),
                "updated": shape::ago(now - updated),
            });
            if let Some(repository) = repositories(thread).next() {
                row["repo"] = json!(repository.rsplit('/').next().unwrap_or(repository));
            }
            if several {
                row["machine"] = json!(source.name);
            }
            rows.push((updated, row));
        }
        if rows.is_empty() && !query.is_empty() {
            let found = self
                .rows(
                    &sources,
                    "t3_thread_search",
                    &json!({"query": query, "limit": PAGE}),
                    "matches",
                    "threadId",
                )
                .await;
            for (index, id, title) in found {
                let source = &self.sources[index];
                let mut row = json!({"ref": self.with_talk(|talk| talk.refs.name(Kind::Thread, &id, &source.id, &title)), "title": brief(&title, 120)});
                if several {
                    row["machine"] = json!(source.name);
                }
                rows.push((0, row));
            }
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row.0));
        let shown = rows.len().min(page);
        let mut out =
            json!({"threads": rows.into_iter().take(page).map(|row| row.1).collect::<Vec<_>>()});
        if total as usize > shown {
            out["more_exist"] = json!(total as usize - shown);
        }
        let unavailable = self.unavailable();
        if !unavailable.is_empty() {
            out["unavailable"] = json!(unavailable);
        }
        Ok(out)
    }

    /// The threads each machine lists for `args`, with how many it has in all.
    async fn listed(&self, sources: &[usize], args: &Value) -> Vec<(usize, Vec<Value>, u64)> {
        let answers = join_all(sources.iter().map(|&index| {
            let args = self.fitted(index, "t3_thread_list", args);
            async move { self.call(index, "t3_thread_list", &args).await }
        }))
        .await;
        sources
            .iter()
            .zip(answers)
            .filter_map(|(&index, answer)| {
                let body = answer.ok()?.structured?;
                let threads = body.get("threads")?.as_array()?.clone();
                let total = body.get("total").and_then(Value::as_u64).unwrap_or(0);
                Some((index, threads, total))
            })
            .collect()
    }

    /// When the latest run of a thread ended, read from its machine.
    async fn last_run(&self, source: usize, id: Option<&str>) -> Option<i64> {
        let args = json!({"threadId": id?, "view": "messages", "limit": 1, "runLimit": 1,
            "maxCharsPerItem": 50, "beforePosition": super::catalog::LATEST});
        let read = self.call(source, "t3_thread_read", &args).await.ok()?;
        ran(&read.structured?)
    }

    /// One thread's state and the agent's latest reply.
    async fn thread(&mut self, thread: String, machine: String) -> Outcome {
        if thread.chars().count() > 300 {
            return Err(invalid().into());
        }
        self.load(false).await;
        let only = self.machine(&machine)?;
        let sources = self.t3_sources(only, "t3_thread_read");
        if sources.is_empty() {
            return Err(self.nothing_listed());
        }
        let (source, id, title) = self.resolve(Kind::Thread, &thread, &sources).await?;
        let args = json!({"threadId": id, "view": "messages", "limit": 4, "runLimit": 1, "maxCharsPerItem": REPLY + 100,
            "beforePosition": super::catalog::LATEST});
        let result = match self.call(source, "t3_thread_read", &args).await {
            Ok(result) if !result.failed => result,
            Ok(result) => {
                return Err(Flow::Soft(
                    json!({"error": "tool_failed", "detail": brief(&result.text, 300)}),
                ));
            }
            Err(failure) => {
                return Err(Flow::Soft(
                    json!({"error": failure_code(&failure), "machine": self.sources[source].name}),
                ));
            }
        };
        let body = result.structured.unwrap_or(Value::Null);
        let info = &body["thread"];
        let title = info.get("title").and_then(Value::as_str).unwrap_or(&title);
        let machine = &self.sources[source];
        let mut out = json!({
            "ref": self.with_talk(|talk| talk.refs.name(Kind::Thread, &id, &machine.id, title)),
            "title": brief(title, 120),
            "state": state(info),
        });
        let run = if settled(info) { ran(&body) } else { None };
        if let Some(updated) = worked(info).map(|at| run.map_or(at, |run| run.min(at))) {
            out["updated"] = json!(shape::ago(super::now() - updated));
        }
        if info
            .get("pendingRequestCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
        {
            out["waiting_for_answer"] = json!(true);
        }
        // Items arrive oldest first, so the agent's latest words are the last assistant message.
        let reply = body
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .find(|item| {
                item.get("type").and_then(Value::as_str) == Some("assistant_message")
                    && item.get("text").is_some_and(Value::is_string)
            });
        if let Some(item) = reply {
            let text = item["text"].as_str().unwrap_or_default();
            out["last_reply"] = json!(brief(text, REPLY));
            if item.get("textTruncated").and_then(Value::as_bool) == Some(true)
                || text.trim().chars().count() > REPLY
            {
                out["reply_cut"] = json!(true);
            }
        }
        if self.sources.len() > 1 {
            out["machine"] = json!(machine.name);
        }
        Ok(out)
    }

    /// Prepares a message for a thread. Nothing is sent before the phone approves.
    async fn send(&mut self, thread: String, message: String, machine: String) -> Outcome {
        let message = message.trim();
        if message.is_empty() || message.chars().count() > 12_000 || thread.chars().count() > 300 {
            return Err(invalid().into());
        }
        self.load(false).await;
        let only = self.machine(&machine)?;
        let sources = self.t3_sources(only, "t3_thread_list");
        if sources.is_empty() {
            return Err(self.nothing_listed());
        }
        let (source, id, title) = self.resolve(Kind::Thread, &thread, &sources).await?;
        let machine = &self.sources[source];
        let through_link =
            machine.environment.is_some() && machine.tools.iter().any(|tool| tool.name == SEND);
        if machine.send_token.is_empty() && !through_link {
            return Err(soft(
                "read_only_machine",
                "That machine is connected without permission to send.",
            ));
        }
        let summary = format!(
            "T3 · {} / {}\n{}",
            machine.name,
            brief(&title, 120),
            message
        );
        self.confirm(
            Act::Send {
                source: machine.id.clone(),
                thread: id,
                message: message.to_owned(),
            },
            summary,
            "write",
        )
    }
}

/// The repositories of a thread's pull requests, as `owner/name`.
fn repositories(thread: &Value) -> impl Iterator<Item = &str> {
    thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|pull| pull.get("repository").and_then(Value::as_str))
}

/// The date T3 Code keeps for a thread. For an open thread it follows the latest work by minutes.
/// For a settled one it only bounds that work from above: settling and later housekeeping move it.
fn worked(thread: &Value) -> Option<i64> {
    let time = |key: &str| {
        thread
            .get(key)
            .and_then(Value::as_str)
            .and_then(shape::rfc3339)
    };
    let updated = time("updatedAt")?;
    Some(match time("settledAt") {
        Some(at) if settled(thread) && at < updated => at,
        _ => updated,
    })
}

fn settled(thread: &Value) -> bool {
    thread.get("settled").and_then(Value::as_bool) == Some(true)
}

/// When the latest run ended or, if it is still going, began: from a `t3_thread_read` answer.
fn ran(read: &Value) -> Option<i64> {
    let run = read.get("recentRuns")?.as_array()?.first()?;
    ["completedAt", "startedAt", "requestedAt"]
        .iter()
        .find_map(|key| run.get(*key).and_then(Value::as_str))
        .and_then(shape::rfc3339)
}

/// A thread's state in one word a listener understands.
fn state(thread: &Value) -> &str {
    if thread.get("archived").and_then(Value::as_bool) == Some(true) {
        "archived"
    } else if settled(thread) {
        "settled"
    } else {
        thread
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    }
}

/// Identifiers are long unbroken tokens; titles have spaces or are short words.
fn identifier(text: &str) -> bool {
    !text.contains(char::is_whitespace)
        && (text.len() >= 24 || text.contains(':'))
        && text.bytes().all(|byte| byte.is_ascii_graphic())
}

fn slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug.trim_matches('-').to_owned()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn brief(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn failure_code(failure: &mcp::Failure) -> &'static str {
    match failure {
        mcp::Failure::Unreachable => "machine_unreachable",
        mcp::Failure::Denied => "machine_access_denied",
        mcp::Failure::Missing => "machine_endpoint_missing",
        mcp::Failure::Malformed | mcp::Failure::TooLarge => "machine_bad_response",
        mcp::Failure::Rpc { .. } => "tool_rejected",
    }
}

fn failure_detail(failure: &mcp::Failure) -> Value {
    match failure {
        mcp::Failure::Rpc { code, message } => json!(format!("{code}: {message}")),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_mcp_servers_must_be_public_https_names() {
        assert!(public_endpoint("https://mcp.example.com/mcp").is_ok());
        for refused in [
            "http://mcp.example.com/mcp",
            "https://100.90.0.12/mcp",
            "https://localhost/mcp",
            "https://intranet/mcp",
            "https://user:secret@mcp.example.com/mcp",
            "not a url",
        ] {
            assert!(public_endpoint(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn identifiers_and_titles_are_told_apart() {
        assert!(identifier("mcp:launch:cf918c3dbb129012265247438b84cd62"));
        assert!(identifier("9216d194-4870-49f6-9293-3d3d7f3ce560"));
        assert!(!identifier("Fix login test"));
        assert!(!identifier("payments"));
        assert!(!identifier("оплата"));
    }

    #[test]
    fn plugin_names_become_key_prefixes() {
        assert_eq!(slug("My Notes!"), "my-notes");
    }
}
