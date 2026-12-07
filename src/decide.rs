//! Picks one catalog entry for a spoken request with OpenAI's Decisions API.
//!
//! The catalog travels in `input`, which is the cacheable prefix, and the request travels in the
//! question. Choices are bare names. This layout measured 96% first-pick accuracy on raw Ukrainian
//! requests; putting descriptions inside the choices measured 81% and is never cached.

use std::time::Duration;

use reqwest::{Client, StatusCode, Url};
use serde_json::{Value, json};

/// One question accepts at most 255 choices; larger catalogs are split across questions of one request.
const CHOICES_PER_QUESTION: usize = 250;
const NONE: &str = "none";
const MODEL: &str = "gpt-6-luna";
const ASK: &str = "Which tool performs the action the user asks for? If the request names a thread, \
    project or issue, assume it is found automatically and pick the tool for the action itself. \
    Answer `none` if the right tool is not among these choices. The user's request: ";

#[derive(Debug)]
pub(crate) enum Failure {
    Unreachable,
    KeyRejected,
    Malformed,
}

/// The ranked candidates, best first, with the model's probability for each.
#[derive(Debug, Default)]
pub(crate) struct Ranking {
    pub(crate) picks: Vec<(String, f64)>,
    /// How sure the model is about the first pick.
    pub(crate) confidence: f64,
    /// Whether the model named a tool. Otherwise it answered that none fits, and the picks are
    /// only the nearest ones.
    pub(crate) fits: bool,
}

pub(crate) fn client() -> reqwest::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .pool_max_idle_per_host(2)
        .build()
}

/// `entries` are `(name, what it does)` pairs in a stable order, so repeated requests share a cached prefix.
pub(crate) async fn rank(
    http: &Client,
    origin: &Url,
    key: &str,
    entries: &[(String, String)],
    request: &str,
) -> Result<Ranking, Failure> {
    let response = http
        .post(
            origin
                .join("/v1/decisions")
                .map_err(|_| Failure::Malformed)?,
        )
        .bearer_auth(key)
        .json(&body(entries, request))
        .send()
        .await
        .map_err(|_| Failure::Unreachable)?;
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Failure::KeyRejected),
        status if !status.is_success() => return Err(Failure::Malformed),
        _ => {}
    }
    let reply: Value = response.json().await.map_err(|_| Failure::Malformed)?;
    ranking(&reply).ok_or(Failure::Malformed)
}

fn body(entries: &[(String, String)], request: &str) -> Value {
    let mut catalog = String::from("Tool catalog, one per line as `name | what it does`:");
    for (name, does) in entries {
        catalog.push('\n');
        catalog.push_str(name);
        catalog.push_str(" | ");
        catalog.push_str(does);
    }
    let instructions = format!("{ASK}{request}");
    let questions: Vec<Value> = entries
        .chunks(CHOICES_PER_QUESTION)
        .enumerate()
        .map(|(index, part)| {
            let mut choices: Vec<Value> = part.iter().map(|(name, _)| json!({"value": name})).collect();
            choices.push(json!({"value": NONE}));
            json!({"type": "choice", "name": format!("part{index}"), "instructions": instructions, "choices": choices})
        })
        .collect();
    json!({
        "model": MODEL,
        "input": [{"role": "developer", "content": [{"type": "input_text", "text": catalog}]}],
        "questions": questions,
    })
}

fn ranking(reply: &Value) -> Option<Ranking> {
    let answers = reply.get("answers")?.as_array()?;
    let mut picks = Vec::new();
    let mut confidence = None;
    let mut fits = false;
    for answer in answers {
        for entry in answer
            .get("probabilities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let value = entry.get("value").and_then(Value::as_str)?;
            let probability = entry
                .get("probability")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if value != NONE {
                picks.push((value.to_owned(), probability));
            }
        }
        let named = answer.get("choice").and_then(Value::as_str) != Some(NONE);
        fits |= named;
        if answers.len() == 1 && named {
            confidence = answer.get("confidence").and_then(Value::as_f64);
        }
    }
    picks.sort_by(|left, right| right.1.total_cmp(&left.1));
    // With several questions each answer is sure only about its own part, so the best probability stands in.
    let confidence = confidence.unwrap_or_else(|| {
        if answers.len() == 1 {
            0.0
        } else {
            picks.first().map_or(0.0, |pick| pick.1)
        }
    });
    Some(Ranking {
        picks,
        confidence,
        fits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|index| (format!("tool_{index}"), "Does a thing.".to_owned()))
            .collect()
    }

    #[test]
    fn the_catalog_is_the_cacheable_input_and_choices_are_bare_names() {
        let body = body(&entries(3), "які задачі заплановані");
        assert_eq!(body["model"], "gpt-6-luna");
        let catalog = body["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(catalog.contains("tool_1 | Does a thing."));
        assert!(!catalog.contains("які задачі"));
        let question = &body["questions"][0];
        assert!(
            question["instructions"]
                .as_str()
                .unwrap()
                .ends_with("які задачі заплановані")
        );
        assert_eq!(
            question["choices"],
            json!([{"value":"tool_0"},{"value":"tool_1"},{"value":"tool_2"},{"value":"none"}])
        );
    }

    #[test]
    fn a_large_catalog_is_split_below_the_choice_limit() {
        let body = body(&entries(590), "request");
        let questions = body["questions"].as_array().unwrap();
        assert_eq!(questions.len(), 3);
        assert!(
            questions
                .iter()
                .all(|question| question["choices"].as_array().unwrap().len() <= 255)
        );
    }

    #[test]
    fn one_answer_keeps_its_confidence_and_drops_none() {
        let reply = json!({"answers": [{"type": "choice", "choice": "tool_1", "confidence": 0.93, "probabilities": [
            {"value": "tool_0", "probability": 0.03}, {"value": "tool_1", "probability": 0.95}, {"value": "none", "probability": 0.02}]}]});
        let ranking = ranking(&reply).unwrap();
        assert_eq!(
            ranking.picks,
            vec![("tool_1".to_owned(), 0.95), ("tool_0".to_owned(), 0.03)]
        );
        assert_eq!(ranking.confidence, 0.93);
        assert!(ranking.fits);
    }

    #[test]
    fn a_none_answer_has_no_confidence() {
        let reply = json!({"answers": [{"type": "choice", "choice": "none", "confidence": 0.9, "probabilities": [
            {"value": "tool_0", "probability": 0.1}, {"value": "none", "probability": 0.9}]}]});
        let ranking = ranking(&reply).unwrap();
        assert_eq!(ranking.confidence, 0.0);
        assert!(!ranking.fits);
        assert_eq!(ranking.picks, vec![("tool_0".to_owned(), 0.1)]);
    }

    #[test]
    fn several_answers_are_merged_by_probability() {
        let reply = json!({"answers": [
            {"choice": "none", "confidence": 0.9, "probabilities": [{"value": "tool_0", "probability": 0.05}, {"value": "none", "probability": 0.95}]},
            {"choice": "tool_300", "confidence": 0.8, "probabilities": [{"value": "tool_300", "probability": 0.85}, {"value": "none", "probability": 0.15}]}]});
        let ranking = ranking(&reply).unwrap();
        assert_eq!(ranking.picks[0].0, "tool_300");
        assert_eq!(ranking.confidence, 0.85);
        assert!(ranking.fits);
    }

    #[test]
    fn no_tool_fits_when_every_part_answers_none() {
        let reply = json!({"answers": [
            {"choice": "none", "confidence": 0.9, "probabilities": [{"value": "tool_0", "probability": 0.05}, {"value": "none", "probability": 0.95}]},
            {"choice": "none", "confidence": 0.8, "probabilities": [{"value": "tool_300", "probability": 0.2}, {"value": "none", "probability": 0.8}]}]});
        let ranking = ranking(&reply).unwrap();
        assert!(!ranking.fits);
        assert_eq!(ranking.picks[0].0, "tool_300");
    }
}
