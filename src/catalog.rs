//! Tool definitions as the backend keeps them: a short card for the picker, the argument schema,
//! and how much confirmation a call needs.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const DOES_LIMIT: usize = 140;
/// Arguments the backend owns; the voice model never sees or fills them.
const HIDDEN: [&str; 3] = ["environmentId", "clientRequestId", "cursor"];
/// Verbs that end work or cut access. A tool named with one stays off voice until the owner allows it.
const BLOCKED_WORDS: [&str; 10] = [
    "delete",
    "remove",
    "unlink",
    "merge",
    "destroy",
    "drop",
    "purge",
    "revoke",
    "uninstall",
    "reset",
];
const BLOCKED_T3: [&str; 2] = ["t3_environment_link", "t3_environment_preferences_update"];
/// A position past any thread's end: `t3_thread_read` then returns the newest items.
pub(crate) const LATEST: u64 = 2_000_000_000;

/// Ordered from the least to the most caution, so the strictest of several can be taken.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Tier {
    /// Runs without asking.
    Read,
    /// Changes something: the phone asks first.
    Write,
    /// Marked destructive or not annotated at all: the phone asks with a warning.
    Destructive,
    /// Not available by voice until allowed in the app.
    Blocked,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolDef {
    pub(crate) name: String,
    /// One line for the picker and for candidates shown to the voice model.
    pub(crate) does: String,
    pub(crate) schema: Value,
    read_only: bool,
    destructive: bool,
    /// Changes when the server changes the definition, so an earlier approval stops matching.
    pub(crate) hash: String,
}

impl ToolDef {
    pub(crate) fn parse(raw: &Value) -> Option<ToolDef> {
        let name = raw.get("name")?.as_str()?;
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return None;
        }
        let annotations = raw.get("annotations");
        let hint = |key: &str| {
            annotations
                .and_then(|value| value.get(key))
                .and_then(Value::as_bool)
        };
        let title = annotations
            .and_then(|value| value.get("title"))
            .or_else(|| raw.get("title"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let description = raw
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let does = one_line(
            if description.trim().is_empty() {
                title
            } else {
                description
            },
            DOES_LIMIT,
        );
        let schema = raw
            .get("inputSchema")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let digest =
            Sha256::digest(format!("{name}\n{description}\n{schema}\n{annotations:?}").as_bytes());
        Some(ToolDef {
            name: name.to_owned(),
            does: if does.is_empty() {
                name.replace('_', " ")
            } else {
                does
            },
            schema,
            read_only: hint("readOnlyHint") == Some(true),
            // MCP treats a missing hint as destructive.
            destructive: hint("destructiveHint") != Some(false),
            hash: digest
                .iter()
                .take(4)
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        })
    }

    pub(crate) fn properties(&self) -> Option<&Map<String, Value>> {
        self.schema.get("properties").and_then(Value::as_object)
    }

    pub(crate) fn has(&self, param: &str) -> bool {
        self.properties()
            .is_some_and(|properties| properties.contains_key(param))
    }

    pub(crate) fn required(&self) -> impl Iterator<Item = &str> {
        self.schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    }

    /// `t3` marks tools of T3 Code machines, which carry a few known corrections to their annotations.
    pub(crate) fn tier(&self, t3: bool, args: &Map<String, Value>, allowed: bool) -> Tier {
        let action = args.get("action").and_then(Value::as_str);
        let lists = matches!(self.name.as_str(), "t3_pending_request" | "t3_queue")
            && matches!(action, Some("list" | "read"));
        let reads = self.read_only || (t3 && (self.name == "t3_thread_read" || lists));
        if reads {
            // A read-only hint is the server's own claim. T3 Code is the owner's machine; any other
            // server is believed only after the owner allowed that exact definition.
            return if t3 || allowed {
                Tier::Read
            } else {
                Tier::Write
            };
        }
        let name = self.name.to_ascii_lowercase();
        let blocked = BLOCKED_WORDS.iter().any(|word| name.contains(word))
            || t3 && BLOCKED_T3.contains(&self.name.as_str());
        if blocked && !allowed {
            Tier::Blocked
        } else if self.destructive {
            Tier::Destructive
        } else {
            Tier::Write
        }
    }

    /// Fills what the caller left out with values that suit a spoken answer.
    pub(crate) fn defaults(&self, t3: bool, args: &mut Map<String, Value>) {
        let scoped_to_project = args.contains_key("projectId");
        let positioned = args.contains_key("beforePosition") || args.contains_key("afterPosition");
        let mut set = |key: &str, value: Value| {
            if self.has(key) && !args.contains_key(key) {
                args.insert(key.to_owned(), value);
            }
        };
        if t3 {
            match self.name.as_str() {
                "t3_thread_list" => {
                    if !scoped_to_project {
                        set("allProjects", json!(true));
                    }
                }
                "t3_thread_read" => {
                    // Without a position T3 reads from the first message; a listener wants the latest.
                    if !positioned {
                        set("beforePosition", json!(LATEST));
                    }
                    set("view", json!("messages"));
                    set("limit", json!(3));
                    set("runLimit", json!(1));
                    set("maxCharsPerItem", json!(600));
                }
                "t3_pending_request" | "t3_queue" => set("action", json!("list")),
                _ => {}
            }
        }
        if self
            .properties()
            .and_then(|properties| properties.get("limit"))
            .is_some_and(|limit| accepts(limit, "integer"))
        {
            set("limit", json!(5));
        }
    }

    /// The arguments as short hints for the voice model, required ones first.
    pub(crate) fn signature(&self) -> Value {
        let required: Vec<&str> = self.required().collect();
        let mut names: Vec<&String> = self
            .properties()
            .into_iter()
            .flat_map(Map::keys)
            .filter(|name| !HIDDEN.contains(&name.as_str()))
            .collect();
        names.sort_by_key(|name| !required.contains(&name.as_str()));
        let mut out = Map::new();
        for name in names.into_iter().take(8) {
            let property = &self.properties().expect("listed from properties")[name];
            let mut hint = match name.as_str() {
                "threadId" => "thread title or ref".to_owned(),
                "projectId" => "project name or ref".to_owned(),
                _ => kind(property),
            };
            if required.contains(&name.as_str()) {
                hint.push_str(", required");
            }
            let description = property
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !description.is_empty() {
                hint.push_str(". ");
                hint.push_str(&one_line(description, 80));
            }
            out.insert(name.clone(), Value::String(hint));
        }
        Value::Object(out)
    }

    /// Checks arguments against the schema, converting the near-misses a voice model produces
    /// (a number sent as text, a flag sent as "true"). The message names what to fix.
    pub(crate) fn validate(&self, args: &mut Map<String, Value>) -> Result<(), String> {
        let Some(properties) = self.properties() else {
            return Ok(());
        };
        let unknown: Vec<&str> = args
            .keys()
            .map(String::as_str)
            .filter(|name| !properties.contains_key(*name))
            .collect();
        if !unknown.is_empty() {
            let allowed: Vec<&str> = properties
                .keys()
                .map(String::as_str)
                .filter(|name| !HIDDEN.contains(name))
                .collect();
            return Err(format!(
                "unknown argument {}; allowed: {}",
                unknown.join(", "),
                allowed.join(", ")
            ));
        }
        let missing: Vec<&str> = self
            .required()
            .filter(|name| !args.contains_key(*name))
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing argument {}", missing.join(", ")));
        }
        for (name, value) in args.iter_mut() {
            let property = &properties[name];
            if let Some(converted) = convert(property, value) {
                *value = converted;
            }
            if !fits(property, value) {
                return Err(format!("argument {name} must be {}", kind(property)));
            }
        }
        Ok(())
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        text
    } else {
        text.chars().take(limit).collect()
    }
}

fn variants(schema: &Value) -> Vec<&Value> {
    match schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
    {
        Some(options) => options.iter().collect(),
        None => vec![schema],
    }
}

fn accepts(schema: &Value, wanted: &str) -> bool {
    variants(schema)
        .iter()
        .any(|option| match option.get("type") {
            Some(Value::String(name)) => name == wanted,
            Some(Value::Array(names)) => names.iter().any(|name| name == wanted),
            _ => false,
        })
}

fn kind(schema: &Value) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let values: Vec<String> = values
            .iter()
            .take(8)
            .map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            })
            .collect();
        return format!("one of {}", values.join("|"));
    }
    let mut names: Vec<&str> = variants(schema)
        .iter()
        .filter_map(|option| option.get("type").and_then(Value::as_str))
        .filter(|name| *name != "null")
        .collect();
    names.dedup();
    if names.is_empty() {
        "value".to_owned()
    } else {
        names.join(" or ")
    }
}

fn convert(schema: &Value, value: &Value) -> Option<Value> {
    match value {
        Value::String(text) if !accepts(schema, "string") && schema.get("enum").is_none() => {
            if accepts(schema, "integer") {
                text.trim().parse::<i64>().ok().map(Value::from)
            } else if accepts(schema, "number") {
                text.trim().parse::<f64>().ok().map(Value::from)
            } else if accepts(schema, "boolean") {
                match text.trim().to_ascii_lowercase().as_str() {
                    "true" | "yes" => Some(Value::Bool(true)),
                    "false" | "no" => Some(Value::Bool(false)),
                    _ => None,
                }
            } else if accepts(schema, "object") || accepts(schema, "array") {
                serde_json::from_str(text).ok()
            } else {
                None
            }
        }
        Value::Number(number)
            if !accepts(schema, "number")
                && !accepts(schema, "integer")
                && accepts(schema, "string") =>
        {
            Some(Value::String(number.to_string()))
        }
        _ => None,
    }
}

fn fits(schema: &Value, value: &Value) -> bool {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values.contains(value);
    }
    variants(schema).iter().any(|option| {
        if let Some(values) = option.get("enum").and_then(Value::as_array) {
            return values.contains(value);
        }
        if let Some(constant) = option.get("const") {
            return constant == value;
        }
        let matches = |name: &str| match name {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            "null" => value.is_null(),
            _ => true,
        };
        match option.get("type") {
            Some(Value::String(name)) => matches(name),
            Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).any(matches),
            _ => true,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<ToolDef> {
        let raw: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/t3_tools.json")).unwrap();
        raw.iter()
            .map(|tool| ToolDef::parse(tool).unwrap())
            .collect()
    }

    fn tool(name: &str) -> ToolDef {
        tools().into_iter().find(|tool| tool.name == name).unwrap()
    }

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn the_real_t3_catalog_sorts_into_tiers() {
        let none = Map::new();
        let count = |tier: Tier| {
            tools()
                .iter()
                .filter(|tool| tool.tier(true, &none, false) == tier)
                .count()
        };
        // 19 tools are annotated read-only; reading a thread is corrected to a read as well.
        assert_eq!(count(Tier::Read), 20);
        // Without that correction its own annotations make it a write that needs a tap.
        assert_eq!(
            tool("t3_thread_read").tier(false, &none, false),
            Tier::Write
        );
        // Another server's read-only hint is believed only once the owner allowed that definition.
        assert_eq!(
            tool("t3_thread_list").tier(false, &none, false),
            Tier::Write
        );
        assert_eq!(tool("t3_thread_list").tier(false, &none, true), Tier::Read);
        assert!(
            Tier::Read < Tier::Write
                && Tier::Write < Tier::Destructive
                && Tier::Destructive < Tier::Blocked
        );
        assert_eq!(
            tool("t3_thread_send").tier(true, &none, false),
            Tier::Destructive
        );
        for name in [
            "t3_project_delete",
            "pull_request_merge",
            "unlink_issue",
            "delete_scheduled_task",
            "t3_environment_link",
        ] {
            assert_eq!(tool(name).tier(true, &none, false), Tier::Blocked, "{name}");
            assert_ne!(tool(name).tier(true, &none, true), Tier::Blocked, "{name}");
        }
    }

    #[test]
    fn listing_pending_questions_is_a_read_and_answering_is_not() {
        let pending = tool("t3_pending_request");
        assert_eq!(
            pending.tier(true, &args(json!({"action": "list"})), false),
            Tier::Read
        );
        assert_eq!(
            pending.tier(true, &args(json!({"action": "respond"})), false),
            Tier::Destructive
        );
        assert_eq!(pending.tier(true, &Map::new(), false), Tier::Destructive);
    }

    #[test]
    fn defaults_suit_an_outside_voice_client() {
        let mut list = Map::new();
        tool("t3_thread_list").defaults(true, &mut list);
        assert_eq!(
            Value::Object(list),
            json!({"allProjects": true, "limit": 5})
        );
        let mut read = args(json!({"threadId": "x", "limit": 1}));
        tool("t3_thread_read").defaults(true, &mut read);
        assert_eq!(
            Value::Object(read),
            json!({"threadId": "x", "limit": 1, "view": "messages", "maxCharsPerItem": 600,
            "runLimit": 1, "beforePosition": 2_000_000_000u64})
        );
        let mut paged = args(json!({"threadId": "x", "afterPosition": 40}));
        tool("t3_thread_read").defaults(true, &mut paged);
        assert!(!paged.contains_key("beforePosition"));
    }

    #[test]
    fn the_signature_hides_backend_arguments_and_names_entities() {
        let signature = tool("t3_thread_send").signature();
        assert_eq!(signature["threadId"], "thread title or ref, required");
        assert_eq!(signature["message"], "string, required");
        assert_eq!(signature["mode"], "one of auto|queue|steer|restart");
        assert!(
            signature.get("environmentId").is_none() && signature.get("clientRequestId").is_none()
        );
    }

    #[test]
    fn validation_converts_near_misses_and_names_real_mistakes() {
        let read = tool("t3_thread_read");
        let mut good = args(json!({"threadId": "x", "limit": "3", "view": "messages"}));
        assert_eq!(read.validate(&mut good), Ok(()));
        assert_eq!(good["limit"], json!(3));
        assert_eq!(
            read.validate(&mut Map::new()),
            Err("missing argument threadId".to_owned())
        );
        let wrong_enum = read.validate(&mut args(json!({"threadId": "x", "view": "everything"})));
        assert_eq!(
            wrong_enum,
            Err("argument view must be one of messages|activity".to_owned())
        );
        let unknown = read
            .validate(&mut args(json!({"threadId": "x", "thread": "y"})))
            .unwrap_err();
        assert!(
            unknown.starts_with("unknown argument thread; allowed: "),
            "{unknown}"
        );
    }

    #[test]
    fn a_changed_definition_changes_its_hash() {
        let raw = json!({"name": "a", "description": "One.", "inputSchema": {"type": "object"}});
        let mut changed = raw.clone();
        changed["description"] = json!("Two.");
        assert_ne!(
            ToolDef::parse(&raw).unwrap().hash,
            ToolDef::parse(&changed).unwrap().hash
        );
        assert!(ToolDef::parse(&json!({"description": "No name."})).is_none());
    }
}
