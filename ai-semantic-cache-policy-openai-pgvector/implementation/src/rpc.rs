// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.

//! Pure PostgREST RPC request/response helpers (no PDK types).

use ai_semantic_cache_core::error::StoreError;
use ai_semantic_cache_core::key::CacheKey;
use ai_semantic_cache_core::store::{CachedPayload, Match};
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) const FN_MATCH: &str = "semantic_cache_match_v1";
pub(crate) const FN_UPSERT: &str = "semantic_cache_upsert_v1";
pub(crate) const FN_GET_EXACT: &str = "semantic_cache_get_exact_v1";
pub(crate) const FN_DELETE: &str = "semantic_cache_delete_v1";

const MAX_ERR_BODY: usize = 512;

pub(crate) fn rpc_path(base_path: &str, function: &str) -> String {
    format!("{}/rpc/{}", base_path.trim_end_matches('/'), function)
}

pub(crate) fn upsert_body(
    key: &CacheKey,
    vector: &[f32],
    payload: &CachedPayload,
    ttl: Duration,
) -> Result<Value, StoreError> {
    let p_payload = serde_json::to_value(payload)
        .map_err(|e| StoreError::Malformed(format!("payload encode: {e}")))?;
    let ttl_secs = ttl.as_secs().min(i32::MAX as u64);
    Ok(json!({
        "p_namespace": key.namespace,
        "p_model": key.model,
        "p_prompt_sha": key.prompt_sha,
        "p_embedding": vector,
        "p_payload": p_payload,
        "p_ttl_seconds": ttl_secs,
    }))
}

pub(crate) fn match_body(namespace: &str, model: &str, vector: &[f32], k: usize) -> Value {
    json!({
        "p_namespace": namespace,
        "p_model": model,
        "p_embedding": vector,
        "p_k": k,
    })
}

pub(crate) fn key_body(key: &CacheKey) -> Value {
    json!({
        "p_namespace": key.namespace,
        "p_model": key.model,
        "p_prompt_sha": key.prompt_sha,
    })
}

pub(crate) fn headers(api_key: Option<&str>, jwt: &str, schema: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("authorization".to_string(), format!("Bearer {jwt}")),
    ];
    if let Some(k) = api_key {
        h.push(("apikey".to_string(), k.to_string()));
    }
    if schema != "public" {
        h.push(("accept-profile".to_string(), schema.to_string()));
        h.push(("content-profile".to_string(), schema.to_string()));
    }
    h
}

pub(crate) fn check_status(status: u16, body: &[u8]) -> Result<(), StoreError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let end = body.len().min(MAX_ERR_BODY);
    Err(StoreError::Upstream {
        status,
        body: String::from_utf8_lossy(&body[..end]).into_owned(),
    })
}

pub(crate) fn parse_match_rows(body: &[u8]) -> Result<Vec<Match>, StoreError> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| StoreError::Malformed(format!("match response: {e}")))?;
    let rows = v
        .as_array()
        .ok_or_else(|| StoreError::Malformed("match response is not an array".into()))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(score) = row.get("score").and_then(Value::as_f64) else {
            continue;
        };
        // Cosine similarity is in [-1, 2]; a value that overflows f32 is corrupt.
        let score = score as f32;
        if !score.is_finite() {
            continue;
        }
        let Some(payload) = row
            .get("payload")
            .and_then(|p| serde_json::from_value::<CachedPayload>(p.clone()).ok())
        else {
            continue;
        };
        let field = |n: &str| row.get(n).and_then(Value::as_str).map(str::to_string);
        let (Some(namespace), Some(model), Some(prompt_sha)) =
            (field("namespace"), field("model"), field("prompt_sha"))
        else {
            continue;
        };
        out.push(Match {
            key: CacheKey {
                namespace,
                model,
                prompt_sha,
            },
            score,
            payload,
        });
    }
    Ok(out)
}

pub(crate) fn parse_exact_rows(body: &[u8]) -> Result<Option<CachedPayload>, StoreError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| StoreError::Malformed(format!("exact response: {e}")))?;
    match v {
        Value::Null => Ok(None),
        Value::Array(rows) => match rows.into_iter().next() {
            None => Ok(None),
            Some(p) => serde_json::from_value::<CachedPayload>(p)
                .map(Some)
                .map_err(|e| StoreError::Malformed(format!("exact payload: {e}"))),
        },
        _ => Err(StoreError::Malformed(
            "exact response is not an array".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_semantic_cache_core::error::StoreError;
    use ai_semantic_cache_core::key::{CacheKey, CanonicalPrompt};
    use ai_semantic_cache_core::store::CachedPayload;
    use serde_json::json;
    use std::time::Duration;

    fn key() -> CacheKey {
        CacheKey::new("ns", "gpt", &CanonicalPrompt::from_text("hello"))
    }

    fn payload() -> CachedPayload {
        CachedPayload {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: b"hi".to_vec(),
            usage_total_tokens: Some(7),
            written_at: 1,
        }
    }

    fn payload_json() -> serde_json::Value {
        serde_json::to_value(payload()).unwrap()
    }

    #[test]
    fn rpc_path_trims_trailing_slash() {
        assert_eq!(
            rpc_path("/rest/v1/", FN_MATCH),
            "/rest/v1/rpc/semantic_cache_match_v1"
        );
        assert_eq!(rpc_path("", FN_MATCH), "/rpc/semantic_cache_match_v1");
    }

    #[test]
    fn upsert_body_has_all_fields_and_base64_body() {
        let b = upsert_body(
            &key(),
            &[0.1, 0.2, 0.3],
            &payload(),
            Duration::from_secs(3600),
        )
        .unwrap();
        assert_eq!(b["p_namespace"], "ns");
        assert_eq!(b["p_model"], "gpt");
        assert_eq!(b["p_prompt_sha"], key().prompt_sha);
        assert_eq!(b["p_embedding"].as_array().unwrap().len(), 3);
        assert_eq!(b["p_payload"]["body"], "aGk=");
        assert_eq!(b["p_ttl_seconds"], 3600);
    }

    #[test]
    fn upsert_body_clamps_ttl_to_i32_max() {
        let b = upsert_body(&key(), &[0.1], &payload(), Duration::from_secs(u64::MAX)).unwrap();
        assert_eq!(b["p_ttl_seconds"], 2147483647);
    }

    #[test]
    fn match_body_and_key_body_shapes() {
        let m = match_body("ns", "gpt", &[0.5, 0.25], 3);
        assert_eq!(m["p_namespace"], "ns");
        assert_eq!(m["p_model"], "gpt");
        assert_eq!(m["p_embedding"], json!([0.5, 0.25]));
        assert_eq!(m["p_k"], 3);
        let k = key_body(&key());
        assert_eq!(k["p_namespace"], "ns");
        assert_eq!(k["p_model"], "gpt");
        assert_eq!(k["p_prompt_sha"], key().prompt_sha);
        assert_eq!(k.as_object().unwrap().len(), 3);
    }

    fn get<'a>(h: &'a [(String, String)], n: &str) -> Option<&'a str> {
        h.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str())
    }

    #[test]
    fn headers_include_bearer_and_content_type() {
        let h = headers(None, "jwt1", "public");
        assert_eq!(get(&h, "content-type"), Some("application/json"));
        assert_eq!(get(&h, "authorization"), Some("Bearer jwt1"));
    }

    #[test]
    fn headers_add_apikey_only_when_set() {
        assert_eq!(get(&headers(None, "j", "public"), "apikey"), None);
        assert_eq!(
            get(&headers(Some("ak"), "j", "public"), "apikey"),
            Some("ak")
        );
    }

    #[test]
    fn headers_omit_profile_for_public_schema() {
        let h = headers(None, "j", "public");
        assert_eq!(get(&h, "accept-profile"), None);
        assert_eq!(get(&h, "content-profile"), None);
    }

    #[test]
    fn headers_set_both_profiles_for_other_schema() {
        let h = headers(None, "j", "cache");
        assert_eq!(get(&h, "accept-profile"), Some("cache"));
        assert_eq!(get(&h, "content-profile"), Some("cache"));
    }

    #[test]
    fn check_status_maps_404_to_upstream_error() {
        assert!(matches!(
            check_status(404, b"{}"),
            Err(StoreError::Upstream { status: 404, .. })
        ));
    }

    #[test]
    fn check_status_ok_for_200_204() {
        assert!(check_status(200, b"").is_ok());
        assert!(check_status(204, b"").is_ok());
    }

    #[test]
    fn check_status_truncates_long_body() {
        let long = vec![b'a'; 2000];
        match check_status(500, &long) {
            Err(StoreError::Upstream { status, body }) => {
                assert_eq!(status, 500);
                assert_eq!(body.len(), 512);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn row(score: serde_json::Value, p: serde_json::Value) -> serde_json::Value {
        json!({"namespace":"ns","model":"gpt","prompt_sha":"abc","score":score,"payload":p})
    }

    #[test]
    fn parse_match_rows_happy_path() {
        let body = serde_json::to_vec(&json!([row(json!(0.97), payload_json())])).unwrap();
        let rows = parse_match_rows(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key.namespace, "ns");
        assert_eq!(rows[0].key.model, "gpt");
        assert_eq!(rows[0].key.prompt_sha, "abc");
        assert!((rows[0].score - 0.97).abs() < 1e-6);
        assert_eq!(rows[0].payload.body, b"hi");
    }

    #[test]
    fn parse_match_rows_empty_array_and_empty_body() {
        assert!(parse_match_rows(b"[]").unwrap().is_empty());
        assert!(matches!(
            parse_match_rows(b""),
            Err(StoreError::Malformed(_))
        ));
    }

    #[test]
    fn parse_match_rows_rejects_non_array() {
        assert!(matches!(
            parse_match_rows(b"{}"),
            Err(StoreError::Malformed(_))
        ));
        assert!(matches!(
            parse_match_rows(b"null"),
            Err(StoreError::Malformed(_))
        ));
    }

    #[test]
    fn parse_match_rows_skips_bad_rows() {
        let body = serde_json::to_vec(&json!([
            row(json!(0.9), json!({"status":"x"})),
            row(json!("high"), payload_json()),
            row(json!(0.8), payload_json()),
        ]))
        .unwrap();
        let rows = parse_match_rows(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert!((rows[0].score - 0.8).abs() < 1e-6);
    }

    #[test]
    fn parse_match_rows_skips_non_finite_score() {
        // 1e39 is a finite f64 but casts to +inf as f32.
        let body = serde_json::to_vec(&json!([
            row(json!(1e39), payload_json()),
            row(json!(-1e39), payload_json()),
            row(json!(0.8), payload_json()),
        ]))
        .unwrap();
        let rows = parse_match_rows(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert!((rows[0].score - 0.8).abs() < 1e-6);
    }

    #[test]
    fn parse_match_rows_skips_rows_missing_key_fields() {
        for missing in ["namespace", "model", "prompt_sha"] {
            let mut r = row(json!(0.9), payload_json());
            r.as_object_mut().unwrap().remove(missing);
            let body = serde_json::to_vec(&json!([r])).unwrap();
            assert!(
                parse_match_rows(&body).unwrap().is_empty(),
                "row missing {missing} must be skipped"
            );
        }
    }

    #[test]
    fn parse_match_rows_skips_row_missing_score() {
        let mut r = row(json!(0.9), payload_json());
        r.as_object_mut().unwrap().remove("score");
        let body = serde_json::to_vec(&json!([r])).unwrap();
        assert!(parse_match_rows(&body).unwrap().is_empty());
    }

    #[test]
    fn parse_exact_rows_hit_miss_malformed() {
        let hit = serde_json::to_vec(&json!([payload_json()])).unwrap();
        assert!(parse_exact_rows(&hit).unwrap().is_some());
        assert!(parse_exact_rows(b"[]").unwrap().is_none());
        assert!(parse_exact_rows(b"null").unwrap().is_none());
        assert!(parse_exact_rows(b"").unwrap().is_none());
        assert!(matches!(
            parse_exact_rows(br#"[{"status":"x"}]"#),
            Err(StoreError::Malformed(_))
        ));
    }
}
