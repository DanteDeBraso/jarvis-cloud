//! Shrinks a tool result to something a voice model can read aloud: short strings, few items,
//! no opaque identifiers. Threads and projects get short references that later calls can use.

use serde_json::{Map, Value};

/// Item count, string length and nesting depth, tried from generous to tight until the budget fits.
const CAPS: [(usize, usize, usize); 5] = [
    (5, 300, 4),
    (4, 200, 4),
    (3, 140, 3),
    (2, 90, 3),
    (1, 60, 2),
];
const MAX_REFS: usize = 300;
const MAX_IDS: usize = 500;
/// Identifiers that point at internals of a run, never at something a person would name.
const NOISE_IDS: [&str; 13] = [
    "environmentId",
    "currentThreadId",
    "latestRunId",
    "activeRunId",
    "runId",
    "messageId",
    "itemId",
    "sourceThreadId",
    "senderThreadId",
    "parentThreadId",
    "providerInstanceId",
    "subagentId",
    "callId",
];
/// Bookkeeping fields that say nothing a listener needs.
const NOISE: [&str; 22] = [
    "link",
    "visibility",
    "textTruncated",
    "createdBy",
    "creationSource",
    "providerInstanceId",
    "interactionMode",
    "faviconPath",
    "projectIcon",
    "workspaceRoot",
    "worktreePath",
    "createdAt",
    "requestedAt",
    "startedAt",
    "itemCount",
    "runCount",
    "ordinal",
    "hasMore",
    "total",
    "repositoryIdentity",
    "defaultModelSelection",
    "scripts",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Thread,
    Project,
}

#[derive(Clone, Debug)]
pub(crate) struct Entity {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) title: String,
}

/// Short names such as `t2` or `p1` for things already mentioned in this conversation, and
/// tokens such as `#4` for any other identifier a later call may need.
#[derive(Default)]
pub(crate) struct Refs {
    threads: Vec<Entity>,
    projects: Vec<Entity>,
    ids: Vec<(String, String)>,
}

impl Refs {
    pub(crate) fn name(
        &mut self,
        kind: Kind,
        id: &str,
        source: &str,
        title: &str,
    ) -> Option<String> {
        let (prefix, list) = match kind {
            Kind::Thread => ('t', &mut self.threads),
            Kind::Project => ('p', &mut self.projects),
        };
        let index = match list
            .iter()
            .position(|entity| entity.id == id && entity.source == source)
        {
            Some(index) => {
                if !title.is_empty() {
                    list[index].title = title.to_owned();
                }
                index
            }
            None if list.len() < MAX_REFS => {
                list.push(Entity {
                    id: id.to_owned(),
                    source: source.to_owned(),
                    title: title.to_owned(),
                });
                list.len() - 1
            }
            None => return None,
        };
        Some(format!("{prefix}{}", index + 1))
    }

    /// A token for an identifier too long to say, with the title of what it names.
    pub(crate) fn token(&mut self, value: &str, label: &str) -> Option<String> {
        let index = match self.ids.iter().position(|(known, _)| known == value) {
            Some(index) => {
                if !label.is_empty() {
                    self.ids[index].1 = label.to_owned();
                }
                index
            }
            None if self.ids.len() < MAX_IDS => {
                self.ids.push((value.to_owned(), label.to_owned()));
                self.ids.len() - 1
            }
            None => return None,
        };
        Some(format!("#{}", index + 1))
    }

    /// The identifier and title behind a token.
    pub(crate) fn identifier(&self, token: &str) -> Option<(&str, &str)> {
        let index: usize = token.strip_prefix('#')?.parse().ok()?;
        self.ids
            .get(index.checked_sub(1)?)
            .map(|(value, label)| (value.as_str(), label.as_str()))
    }

    fn title(&self, kind: Kind, id: &str, source: &str) -> Option<String> {
        let list = if kind == Kind::Thread {
            &self.threads
        } else {
            &self.projects
        };
        list.iter()
            .find(|entity| entity.id == id && entity.source == source)
            .map(|entity| entity.title.clone())
            .filter(|title| !title.is_empty())
    }

    pub(crate) fn lookup(&self, name: &str) -> Option<(Kind, &Entity)> {
        let (kind, list) = match name.as_bytes().first()? {
            b't' => (Kind::Thread, &self.threads),
            b'p' => (Kind::Project, &self.projects),
            _ => return None,
        };
        let digits = &name[1..];
        if digits.is_empty()
            || digits.len() > 3
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let index: usize = digits.parse().ok()?;
        list.get(index.checked_sub(1)?).map(|entity| (kind, entity))
    }
}

pub(crate) struct Shaped {
    pub(crate) value: Value,
    /// Raw items that did not fit, for a later `more` call.
    pub(crate) rest: Vec<Value>,
}

pub(crate) struct Shaper<'a> {
    pub(crate) refs: &'a mut Refs,
    pub(crate) source: &'a str,
    pub(crate) now: i64,
    /// Rows of this result are projects, whose identifier field is plain `id`.
    pub(crate) rows_are_projects: bool,
}

impl Shaper<'_> {
    pub(crate) fn shape(&mut self, raw: &Value, budget: usize) -> Shaped {
        let list = main_list(raw);
        for (index, caps) in CAPS.iter().enumerate() {
            let value = self.prune(raw, None, 0, *caps).unwrap_or(Value::Null);
            let text = value.to_string();
            if text.len() <= budget || index == CAPS.len() - 1 {
                let rest = list
                    .filter(|items| items.len() > caps.0)
                    .map(|items| items[caps.0..].to_vec())
                    .unwrap_or_default();
                let value = if text.len() <= budget {
                    value
                } else {
                    Value::String(cut(&text, budget))
                };
                return Shaped { value, rest };
            }
        }
        unreachable!("the last cap always returns")
    }

    fn prune(
        &mut self,
        value: &Value,
        key: Option<&str>,
        depth: usize,
        caps: (usize, usize, usize),
    ) -> Option<Value> {
        match value {
            Value::Null | Value::Bool(false) => None,
            Value::Bool(true) | Value::Number(_) => Some(value.clone()),
            Value::String(text) => self.text(text, key, caps.1),
            Value::Array(items) => {
                if depth >= caps.2 {
                    return None;
                }
                let kept: Vec<Value> = items
                    .iter()
                    .take(caps.0)
                    .filter_map(|item| self.prune(item, key, depth + 1, caps))
                    .collect();
                (!kept.is_empty()).then_some(Value::Array(kept))
            }
            Value::Object(fields) => {
                if depth >= caps.2 {
                    return None;
                }
                let mut out = Map::new();
                self.reference(fields, &mut out);
                let label = fields
                    .get("title")
                    .or_else(|| fields.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                for (name, field) in fields {
                    if name == "id" || name.ends_with("Id") {
                        if let Some(kept) = self.identifier(name, field, label) {
                            out.insert(name.clone(), kept);
                        }
                        continue;
                    }
                    if skipped(name) {
                        continue;
                    }
                    if let Some(kept) = self.prune(field, Some(name), depth + 1, caps) {
                        out.insert(name.clone(), kept);
                    }
                }
                (!out.is_empty()).then_some(Value::Object(out))
            }
        }
    }

    /// Gives a thread or project row its short reference, and names the project a row belongs to.
    fn reference(&mut self, fields: &Map<String, Value>, out: &mut Map<String, Value>) {
        let title = fields
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let found = if let Some(id) = fields.get("threadId").and_then(Value::as_str) {
            Some((Kind::Thread, id))
        } else if self.rows_are_projects && fields.contains_key("title") {
            fields
                .get("id")
                .and_then(Value::as_str)
                .map(|id| (Kind::Project, id))
        } else {
            None
        };
        if let Some((kind, id)) = found
            && let Some(name) = self.refs.name(kind, id, self.source, title)
        {
            out.insert("ref".to_owned(), Value::String(name));
        }
        if let Some(id) = fields.get("projectId").and_then(Value::as_str)
            && let Some(project) = self.refs.title(Kind::Project, id, self.source)
        {
            out.insert("project".to_owned(), Value::String(project));
        }
    }

    /// Identifiers are kept only when a later call could need them: short ones as they are,
    /// long ones as a token the gateway turns back into the real value.
    fn identifier(&mut self, name: &str, field: &Value, label: &str) -> Option<Value> {
        // A row's own thread is its `ref`; other thread links (parent, bound, sender) have no title to show.
        if NOISE_IDS.contains(&name)
            || name.ends_with("ThreadId")
            || name == "threadId"
            || name == "projectId"
            || (name == "id" && self.rows_are_projects)
        {
            return None;
        }
        let value = field.as_str().filter(|value| !value.is_empty())?;
        if value.len() <= 16 && !value.contains(':') && !value.contains(char::is_whitespace) {
            return Some(field.clone());
        }
        self.refs.token(value, label).map(Value::String)
    }

    fn text(&self, text: &str, key: Option<&str>, limit: usize) -> Option<Value> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if key.is_some_and(|key| key.ends_with("At") || key.ends_with("Until"))
            && let Some(then) = rfc3339(text)
        {
            return Some(Value::String(ago(self.now - then)));
        }
        if opaque(text) {
            return None;
        }
        Some(Value::String(cut(text, limit)))
    }
}

fn skipped(name: &str) -> bool {
    name.ends_with("Ids")
        || name.ends_with("Cursor")
        || name.ends_with("Position")
        || name.ends_with("Offset")
        || NOISE.contains(&name)
}

/// Long unbroken tokens are identifiers, hashes or paths: unreadable aloud.
fn opaque(text: &str) -> bool {
    text.len() >= 24
        && !text.contains(char::is_whitespace)
        && (text.contains(':')
            || text.contains('/')
            || text
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
}

fn cut(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The list a listener most likely wants more of: the longest array of objects near the top.
fn main_list(raw: &Value) -> Option<&Vec<Value>> {
    fn lists<'a>(value: &'a Value, depth: usize, found: &mut Vec<&'a Vec<Value>>) {
        match value {
            Value::Array(items) => {
                if items.first().is_some_and(Value::is_object) {
                    found.push(items);
                }
            }
            Value::Object(fields) if depth < 2 => {
                for field in fields.values() {
                    lists(field, depth + 1, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    lists(raw, 0, &mut found);
    found.into_iter().max_by_key(|items| items.len())
}

pub(crate) fn ago(seconds: i64) -> String {
    match seconds.max(0) {
        s if s < 90 => "just now".to_owned(),
        s if s < 90 * 60 => format!("{} min ago", s / 60),
        s if s < 36 * 3600 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}

/// Seconds since the epoch for timestamps such as `2026-11-25T12:47:41.461Z`.
pub(crate) fn rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" | "z" => 0,
        zone if zone.len() == 6
            && (zone.starts_with('+') || zone.starts_with('-'))
            && &zone[3..4] == ":" =>
        {
            let minutes = zone[1..3].parse::<i64>().ok()? * 60 + zone[4..6].parse::<i64>().ok()?;
            if zone.starts_with('-') {
                -minutes * 60
            } else {
                minutes * 60
            }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shaper(refs: &mut Refs) -> Shaper<'_> {
        Shaper {
            refs,
            source: "studio",
            now: rfc3339("2026-11-25T13:00:00Z").unwrap(),
            rows_are_projects: false,
        }
    }

    #[test]
    fn timestamps_parse_with_fractions_and_offsets() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339("2026-11-25T12:47:41.461Z"), Some(1_795_610_861));
        assert_eq!(rfc3339("2026-11-25T14:47:41+02:00"), Some(1_795_610_861));
        assert_eq!(rfc3339("yesterday"), None);
    }

    #[test]
    fn a_thread_row_keeps_what_can_be_said_aloud() {
        let raw = json!({"threads": [{
            "threadId": "mcp:launch:cf918c3dbb129012265247438b84cd62", "projectId": "f40cae3c-31ed-4676-bca4-5370217af1a3",
            "title": "Fix login test", "link": "[Fix login test](t3-thread://v2/x/y)", "status": "running",
            "model": "claude-haiku-5-5", "settled": false, "snoozedUntil": null, "itemCount": 12,
            "latestRunId": "run:thread:abc:ordinal:1", "createdAt": "2026-11-25T10:00:00Z", "updatedAt": "2026-11-25T12:56:00Z"}],
            "nextCursor": 10, "total": 41});
        let mut refs = Refs::default();
        let shaped = shaper(&mut refs).shape(&raw, 1500);
        assert_eq!(
            shaped.value,
            json!({"threads": [{"ref": "t1", "title": "Fix login test", "status": "running",
            "model": "claude-haiku-5-5", "updatedAt": "4 min ago"}]})
        );
        let (kind, entity) = refs.lookup("t1").unwrap();
        assert_eq!(
            (
                kind,
                entity.id.as_str(),
                entity.source.as_str(),
                entity.title.as_str()
            ),
            (
                Kind::Thread,
                "mcp:launch:cf918c3dbb129012265247438b84cd62",
                "studio",
                "Fix login test"
            )
        );
        assert!(
            refs.lookup("t2").is_none()
                && refs.lookup("x1").is_none()
                && refs.lookup("t0").is_none()
        );
    }

    #[test]
    fn a_long_list_is_cut_and_the_rest_is_kept_for_later() {
        let rows: Vec<Value> = (0..12)
            .map(|n| json!({"threadId": format!("thread-{n}"), "title": format!("Thread {n}")}))
            .collect();
        let mut refs = Refs::default();
        let shaped = shaper(&mut refs).shape(&json!({"threads": rows}), 1500);
        assert_eq!(shaped.value["threads"].as_array().unwrap().len(), 5);
        assert_eq!(shaped.rest.len(), 7);
        assert_eq!(shaped.rest[0]["title"], "Thread 5");
    }

    #[test]
    fn a_tight_budget_shortens_before_it_truncates() {
        let rows: Vec<Value> = (0..5)
            .map(|n| json!({"title": format!("Thread {n}"), "text": "word ".repeat(200)}))
            .collect();
        let mut refs = Refs::default();
        let shaped = shaper(&mut refs).shape(&json!({"items": rows}), 600);
        assert!(shaped.value.to_string().len() <= 600);
        assert!(shaped.value["items"].as_array().unwrap().len() < 5);
        assert!(!shaped.rest.is_empty());
    }

    #[test]
    fn long_identifiers_become_tokens_and_short_ones_stay() {
        let raw = json!({"tasks": [{"scheduledTaskId": "scheduled-task-00000000000001", "title": "Nightly job", "runId": "run:thread:abc:ordinal:1",
            "boundThreadId": "mcp:launch:cf918c3dbb129012265247438b84cd62"}],
            "issue": {"id": "ENG-12", "title": "Login fails"}});
        let mut refs = Refs::default();
        let shaped = shaper(&mut refs).shape(&raw, 1500);
        assert_eq!(
            shaped.value,
            json!({"tasks": [{"scheduledTaskId": "#1", "title": "Nightly job"}], "issue": {"id": "ENG-12", "title": "Login fails"}})
        );
        assert_eq!(
            refs.identifier("#1"),
            Some(("scheduled-task-00000000000001", "Nightly job"))
        );
        assert_eq!(refs.identifier("#2"), None);
        assert_eq!(refs.identifier("1"), None);
    }

    #[test]
    fn a_row_names_its_project_once_the_project_is_known() {
        let mut refs = Refs::default();
        let row =
            json!({"threadId": "thread-1", "projectId": "project-1", "title": "Fix login test"});
        assert_eq!(
            shaper(&mut refs).shape(&row, 1500).value,
            json!({"ref": "t1", "title": "Fix login test"})
        );
        refs.name(Kind::Project, "project-1", "studio", "Jarvis");
        assert_eq!(
            shaper(&mut refs).shape(&row, 1500).value,
            json!({"ref": "t1", "title": "Fix login test", "project": "Jarvis"})
        );
    }

    #[test]
    fn project_rows_get_project_references() {
        let raw = json!({"projects": [{"id": "f40cae3c-31ed-4676-bca4-5370217af1a3", "title": "Jarvis", "workspaceRoot": "/Users/x/projects/jarvis"}]});
        let mut refs = Refs::default();
        let mut shaper = shaper(&mut refs);
        shaper.rows_are_projects = true;
        assert_eq!(
            shaper.shape(&raw, 1500).value,
            json!({"projects": [{"ref": "p1", "title": "Jarvis"}]})
        );
        assert_eq!(refs.lookup("p1").unwrap().1.title, "Jarvis");
    }
}
