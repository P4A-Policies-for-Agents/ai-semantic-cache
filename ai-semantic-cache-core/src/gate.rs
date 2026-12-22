// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.

//! Cache gate: pure logic for asking a Decisions-style judge whether a
//! prompt/response pair should be written to the cache.
//!
//! Polarity: every question means "yes = do not cache". A question vetoes
//! the write when its probability is at or above its threshold.

use pdk::hl::{HttpClient, Service};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

/// Maximum number of questions the Decisions API accepts per request.
pub const MAX_QUESTIONS: usize = 400;

#[derive(Debug, Clone, PartialEq)]
pub struct GateQuestion {
    pub name: String,
    pub instructions: String,
    pub threshold: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnGateError {
    SkipWrite,
    Write,
}

#[derive(Clone, PartialEq)]
pub struct GateConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout_ms: u64,
    pub max_response_chars: usize,
    pub on_gate_error: OnGateError,
    pub questions: Vec<GateQuestion>,
}

// Manual `Debug` so the API key can never leak through `{:?}` formatting.
impl std::fmt::Debug for GateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_response_chars", &self.max_response_chars)
            .field("on_gate_error", &self.on_gate_error)
            .field("questions", &self.questions)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Cache,
    Veto { question: String, probability: f32 },
    Error(String),
}

/// Built-in question set. Each is phrased as a risk: yes = do not cache.
pub fn default_questions() -> Vec<GateQuestion> {
    let q = |name: &str, instructions: &str| GateQuestion {
        name: name.to_string(),
        instructions: instructions.to_string(),
        threshold: 0.5,
    };
    vec![
        q(
            "time_sensitive",
            "Is the response time-sensitive, such that it may be stale or wrong if reused later \
             (for example current events, prices, weather, dates, or live status)?",
        ),
        q(
            "contains_personal_data",
            "Does the prompt or the response contain personal data about a specific individual \
             (for example names with contact details, account numbers, health or financial details)?",
        ),
        q(
            "is_refusal_or_error",
            "Is the response a refusal, an apology for being unable to help, or an error message \
             rather than a real answer to the prompt?",
        ),
        q(
            "non_deterministic_or_creative",
            "Is the response non-deterministic or creative output (for example a story, a poem, \
             brainstormed ideas, or a random choice) that a different reply would equally satisfy?",
        ),
    ]
}

/// Configure-time validation of the question list.
pub fn validate(cfg: &GateConfig) -> Result<(), String> {
    let qs = &cfg.questions;
    if qs.is_empty() {
        return Err("cacheGate.questions must contain at least one question".to_string());
    }
    if qs.len() > MAX_QUESTIONS {
        return Err(format!(
            "cacheGate.questions has {} entries; the maximum is {MAX_QUESTIONS}",
            qs.len()
        ));
    }
    let mut seen = HashSet::new();
    for q in qs {
        if q.name.trim().is_empty() {
            return Err("cacheGate.questions: question name must not be empty".to_string());
        }
        if !seen.insert(q.name.as_str()) {
            return Err(format!(
                "cacheGate.questions: duplicate question name '{}'",
                q.name
            ));
        }
        if !(0.0..=1.0).contains(&q.threshold) {
            return Err(format!(
                "cacheGate.questions: threshold for '{}' must be within [0, 1]",
                q.name
            ));
        }
    }
    Ok(())
}

/// Truncate to at most `max_chars` characters, never splitting a character.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Build the Decisions request body. `PdkOpenAIDecisionsGate::judge`
/// truncates the response via `truncate_chars` before calling this.
pub fn build_decisions_body(
    model: &str,
    prompt: &str,
    response_text: &str,
    questions: &[GateQuestion],
) -> Value {
    let qs: Vec<Value> = questions
        .iter()
        .map(|q| {
            json!({
                "type": "predicate",
                "name": q.name,
                "instructions": q.instructions,
            })
        })
        .collect();
    json!({
        "model": model,
        "input": [{
            "role": "user",
            "content": [{
                "type": "input_json",
                "data": { "prompt": prompt, "response": response_text },
            }],
        }],
        "questions": qs,
    })
}

/// Evaluate a Decisions response body against the configured questions.
///
/// `_on_error` is accepted for interface symmetry; the caller applies
/// `OnGateError` to a returned `Verdict::Error`.
pub fn evaluate_answers(
    body: &Value,
    questions: &[GateQuestion],
    _on_error: OnGateError,
) -> Verdict {
    let Some(answers) = body.get("answers").and_then(Value::as_array) else {
        return Verdict::Error("judge response has no answers".to_string());
    };
    // A refusal on any answer means the judge declined; fail closed to the error path.
    for a in answers {
        let is_refusal = a.get("refusal").map(|r| !r.is_null()).unwrap_or(false)
            || a.get("type").and_then(Value::as_str) == Some("refusal");
        if is_refusal {
            return Verdict::Error("judge refused to answer".to_string());
        }
    }
    for q in questions {
        let found = answers
            .iter()
            .find(|a| a.get("name").and_then(Value::as_str) == Some(q.name.as_str()));
        let Some(a) = found else {
            return Verdict::Error(format!("judge response missing answer for '{}'", q.name));
        };
        let Some(p) = a.get("probability").and_then(Value::as_f64) else {
            return Verdict::Error(format!("judge answer for '{}' has no probability", q.name));
        };
        let p = p as f32;
        if p >= q.threshold {
            return Verdict::Veto {
                question: q.name.clone(),
                probability: p,
            };
        }
    }
    Verdict::Cache
}

/// Append `/decisions` to the service base path (PDK's `.path()` replaces
/// the Service URI path, so the prefix must be re-added).
pub fn decisions_path(base_path: &str) -> String {
    format!("{}/decisions", base_path.trim_end_matches('/'))
}

/// PDK HTTP judge for an OpenAI Decisions-style endpoint.
pub struct PdkOpenAIDecisionsGate {
    service: Service,
    cfg: GateConfig,
    http: Rc<HttpClient>,
}

impl PdkOpenAIDecisionsGate {
    pub fn new(service: Service, cfg: GateConfig, http: Rc<HttpClient>) -> Self {
        Self { service, cfg, http }
    }

    /// Ask the judge whether to cache. Any transport, status, or parse
    /// failure yields `Verdict::Error` with a fixed message that never
    /// includes the prompt, response, API key, or upstream body.
    pub async fn judge(&self, prompt: &str, response_text: &str) -> Verdict {
        let truncated = truncate_chars(response_text, self.cfg.max_response_chars);
        let body = build_decisions_body(&self.cfg.model, prompt, truncated, &self.cfg.questions)
            .to_string();

        let auth_value = self.cfg.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
        if let Some(ref v) = auth_value {
            headers.push(("authorization", v.as_str()));
        }

        let full_path = decisions_path(self.service.uri().path());
        let resp = match self
            .http
            .request(&self.service)
            .path(&full_path)
            .headers(headers)
            .body(body.as_bytes())
            .timeout(Duration::from_millis(self.cfg.timeout_ms))
            .post()
            .await
        {
            Ok(r) => r,
            Err(_) => return Verdict::Error("judge request failed or timed out".to_string()),
        };

        let status = resp.status_code() as u16;
        if !(200..300).contains(&status) {
            return Verdict::Error(format!("judge returned status {status}"));
        }
        match serde_json::from_slice::<Value>(resp.body()) {
            Ok(v) => evaluate_answers(&v, &self.cfg.questions, self.cfg.on_gate_error),
            Err(_) => Verdict::Error("judge response is not valid JSON".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_path_appends_to_base() {
        assert_eq!(decisions_path("/v1"), "/v1/decisions");
        assert_eq!(decisions_path("/v1/"), "/v1/decisions");
        assert_eq!(decisions_path(""), "/decisions");
        assert_eq!(decisions_path("/"), "/decisions");
    }

    fn cfg(questions: Vec<GateQuestion>) -> GateConfig {
        GateConfig {
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            model: "gpt-6-luna".into(),
            timeout_ms: 3000,
            max_response_chars: 8000,
            on_gate_error: OnGateError::SkipWrite,
            questions,
        }
    }

    fn q(name: &str, threshold: f32) -> GateQuestion {
        GateQuestion {
            name: name.into(),
            instructions: format!("instr {name}"),
            threshold,
        }
    }

    #[test]
    fn defaults_are_four_in_order_at_half() {
        let d = default_questions();
        let names: Vec<_> = d.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "time_sensitive",
                "contains_personal_data",
                "is_refusal_or_error",
                "non_deterministic_or_creative"
            ]
        );
        assert!(d.iter().all(|x| x.threshold == 0.5));
        assert!(d.iter().all(|x| !x.instructions.is_empty()));
        assert!(validate(&cfg(d)).is_ok());
    }

    #[test]
    fn validate_rejects_bad_lists() {
        assert!(validate(&cfg(vec![])).is_err());
        assert!(validate(&cfg(vec![q("a", 0.5), q("a", 0.5)])).is_err());
        assert!(validate(&cfg(vec![q("", 0.5)])).is_err());
        assert!(validate(&cfg(vec![q("a", 1.2)])).is_err());
        assert!(validate(&cfg(vec![q("a", -0.1)])).is_err());
        let many: Vec<_> = (0..401).map(|i| q(&format!("q{i}"), 0.5)).collect();
        assert!(validate(&cfg(many)).is_err());
    }

    #[test]
    fn validate_accepts_bounds() {
        assert!(validate(&cfg(vec![q("a", 0.0)])).is_ok());
        assert!(validate(&cfg(vec![q("a", 1.0)])).is_ok());
        let many: Vec<_> = (0..400).map(|i| q(&format!("q{i}"), 0.5)).collect();
        assert!(validate(&cfg(many)).is_ok());
    }

    #[test]
    fn truncate_never_splits_chars() {
        assert_eq!(truncate_chars("aé€😀", 3), "aé€");
        assert_eq!(truncate_chars("aé€😀", 4), "aé€😀");
        assert_eq!(truncate_chars("aé€😀", 99), "aé€😀");
        assert_eq!(truncate_chars("aé€😀", 0), "");
    }

    #[test]
    fn body_shape() {
        let d = default_questions();
        let b = build_decisions_body("gpt-6-luna", "p", "r", &d);
        assert_eq!(b["model"], "gpt-6-luna");
        let msgs = b["input"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        let parts = msgs[0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "input_json");
        assert_eq!(parts[0]["data"], json!({"prompt": "p", "response": "r"}));
        let qs = b["questions"].as_array().unwrap();
        assert_eq!(qs.len(), d.len());
        for (i, x) in qs.iter().enumerate() {
            assert_eq!(x["type"], "predicate");
            assert_eq!(x["name"], d[i].name);
            assert_eq!(x["instructions"], d[i].instructions);
        }
    }

    fn answers(ps: &[(&str, f64)]) -> Value {
        json!({"answers": ps.iter().map(|(n, p)| json!({"name": n, "type": "predicate", "probability": p})).collect::<Vec<_>>()})
    }

    #[test]
    fn veto_on_first_firing_question() {
        let qs = vec![q("a", 0.5), q("b", 0.5)];
        let v = evaluate_answers(
            &answers(&[("a", 0.1), ("b", 0.9)]),
            &qs,
            OnGateError::SkipWrite,
        );
        match v {
            Verdict::Veto {
                question,
                probability,
            } => {
                assert_eq!(question, "b");
                assert!((probability - 0.9).abs() < 1e-6);
            }
            other => panic!("expected veto, got {other:?}"),
        }
    }

    #[test]
    fn threshold_is_inclusive() {
        let qs = vec![q("a", 0.5)];
        assert!(matches!(
            evaluate_answers(&answers(&[("a", 0.5)]), &qs, OnGateError::Write),
            Verdict::Veto { .. }
        ));
    }

    #[test]
    fn refusal_is_error() {
        let qs = vec![q("a", 0.5)];
        let body = json!({"answers": [{"name": "a", "refusal": "cannot judge"}]});
        assert!(matches!(
            evaluate_answers(&body, &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
        let body = json!({"answers": [{"name": "a", "type": "refusal"}]});
        assert!(matches!(
            evaluate_answers(&body, &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
    }

    #[test]
    fn refusal_with_probability_still_errors() {
        // Would Cache if the refusal pre-scan were absent.
        let qs = vec![q("a", 0.5)];
        let body = json!({"answers": [{"name": "a", "probability": 0.0, "refusal": "no"}]});
        assert!(matches!(
            evaluate_answers(&body, &qs, OnGateError::Write),
            Verdict::Error(_)
        ));
        let body = json!({"answers": [{"name": "a", "type": "refusal", "probability": 0.0}]});
        assert!(matches!(
            evaluate_answers(&body, &qs, OnGateError::Write),
            Verdict::Error(_)
        ));
    }

    #[test]
    fn refusal_takes_precedence_over_veto() {
        // `a` would veto; the refusal on `b` must still win.
        let qs = vec![q("a", 0.5), q("b", 0.5)];
        let body = json!({"answers": [
            {"name": "a", "type": "predicate", "probability": 0.9},
            {"name": "b", "refusal": "no"}
        ]});
        assert!(matches!(
            evaluate_answers(&body, &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
    }

    #[test]
    fn missing_or_non_numeric_probability_is_error() {
        let qs = vec![q("a", 0.5)];
        for body in [
            json!({"answers": [{"name": "a", "type": "predicate"}]}),
            json!({"answers": [{"name": "a", "type": "predicate", "probability": "x"}]}),
        ] {
            assert!(matches!(
                evaluate_answers(&body, &qs, OnGateError::SkipWrite),
                Verdict::Error(_)
            ));
        }
    }

    #[test]
    fn missing_answer_or_answers_is_error() {
        let qs = vec![q("a", 0.5), q("b", 0.5)];
        assert!(matches!(
            evaluate_answers(&answers(&[("a", 0.1)]), &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
        assert!(matches!(
            evaluate_answers(&json!({}), &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
        assert!(matches!(
            evaluate_answers(&json!("not an object"), &qs, OnGateError::SkipWrite),
            Verdict::Error(_)
        ));
    }

    #[test]
    fn all_below_threshold_caches() {
        let qs = vec![q("a", 0.5), q("b", 0.5)];
        assert_eq!(
            evaluate_answers(
                &answers(&[("a", 0.1), ("b", 0.2)]),
                &qs,
                OnGateError::SkipWrite
            ),
            Verdict::Cache
        );
    }

    #[test]
    fn debug_redacts_api_key() {
        let mut c = cfg(vec![q("a", 0.5)]);
        c.api_key = Some("sk-secret".into());
        let out = format!("{c:?}");
        assert!(!out.contains("sk-secret"), "{out}");
        assert!(out.contains("api_key: Some(\"***\")"), "{out}");
        c.api_key = None;
        assert!(format!("{c:?}").contains("api_key: None"));
    }
}
