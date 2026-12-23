// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.
//
// pdk-unit tests for the openai-pgvector variant. Configure-time
// validation only; the store round trip against a real PostgREST and
// pgvector is covered by the integration tests.

#[cfg(test)]
mod tests {
    use pdk_unit::{UnitHttpRequest, UnitHttpResponse, UnitTestBuilder};
    use serde_json::{json, Value};

    fn cfg_value(embedder_base_url: &str, vectordb_base_url: &str) -> Value {
        json!({
            "namespace": "test-ns",
            "embedder": {
                "baseUrl": embedder_base_url,
                "model": "text-embedding-3-small",
                "apiKey": "sk-test",
                "dimension": 3,
                "timeoutMs": 5000
            },
            "vectordb": {
                "baseUrl": vectordb_base_url,
                "jwt": "jwt-test",
                "apiKey": "anon-test",
                "timeoutMs": 5000
            },
            "similarityThreshold": 0.92,
            "ttlSeconds": 3600,
            "exactCaching": false,
            "bypassOnStream": true,
            "promptExtractor": "openai",
            "cacheResponseStatusCodes": [200],
            "failureMode": "fail_open"
        })
    }

    fn cfg(embedder_base_url: &str, vectordb_base_url: &str) -> String {
        cfg_value(embedder_base_url, vectordb_base_url).to_string()
    }

    fn run(config: &str) -> UnitHttpResponse {
        let mut tester = UnitTestBuilder::default()
            .with_config(config)
            .with_backend(
                UnitHttpResponse::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"ok":true}"#),
            )
            .with_entrypoint(crate::configure);
        tester.request(
            UnitHttpRequest::post()
                .with_path("/v1/chat/completions")
                .with_header("content-type", "application/json")
                .with_body(
                    r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#,
                ),
        )
    }

    fn cfg_with_vectordb(f: impl FnOnce(&mut Value)) -> String {
        let mut v = cfg_value("https://api.openai.com/v1", "http://postgrest:3000");
        f(&mut v["vectordb"]);
        v.to_string()
    }

    /// Base config plus an arbitrary `cacheGate` object.
    fn cfg_with_gate(gate: Value) -> String {
        let mut v = cfg_value("https://api.openai.com/v1", "http://postgrest:3000");
        v["cacheGate"] = gate;
        v.to_string()
    }

    #[test]
    fn configure_accepts_minimal_valid_config() {
        let response = run(&cfg("https://api.openai.com/v1", "http://postgrest:3000"));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_supabase_style_base_url_with_prefix() {
        let response = run(&cfg(
            "https://api.openai.com/v1",
            "https://p.supabase.co/rest/v1",
        ));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_custom_schema() {
        let response = run(&cfg_with_vectordb(|v| v["schema"] = json!("cache")));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_missing_jwt() {
        let response = run(&cfg_with_vectordb(|v| {
            v.as_object_mut().unwrap().remove("jwt");
        }));
        assert_ne!(
            response.status_code(),
            200,
            "vectordb.jwt is required and its absence must fail policy init"
        );
    }

    #[test]
    fn configure_rejects_base_url_ending_in_rpc() {
        let response = run(&cfg(
            "https://api.openai.com/v1",
            "http://postgrest:3000/rpc",
        ));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_base_url_ending_in_function_name() {
        let response = run(&cfg(
            "https://api.openai.com/v1",
            "http://postgrest:3000/rpc/semantic_cache_match_v1",
        ));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_base_url_ending_in_table_name() {
        let response = run(&cfg(
            "https://api.openai.com/v1",
            "http://postgrest:3000/semantic_cache_entries",
        ));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_empty_schema() {
        let response = run(&cfg_with_vectordb(|v| v["schema"] = json!("")));
        assert_ne!(
            response.status_code(),
            200,
            "empty vectordb.schema must fail policy init"
        );
    }

    #[test]
    fn configure_rejects_whitespace_schema() {
        let response = run(&cfg_with_vectordb(|v| v["schema"] = json!("  ")));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_empty_api_key() {
        // An empty apiKey is treated as unset, so no empty `apikey` header is sent.
        let response = run(&cfg_with_vectordb(|v| v["apiKey"] = json!("  ")));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_baseurl_ending_in_embeddings() {
        let response = run(&cfg(
            "https://api.openai.com/v1/embeddings",
            "http://postgrest:3000",
        ));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_valid_cache_gate() {
        let response = run(&cfg_with_gate(json!({
            "baseUrl": "https://api.openai.com/v1",
            "apiKey": "sk-gate",
            "questions": [
                {"name": "time_sensitive", "instructions": "Is it time sensitive?"},
                {"name": "pii", "instructions": "Personal data?", "threshold": 0.7}
            ]
        })));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_cache_gate_with_default_questions() {
        let response = run(&cfg_with_gate(json!({
            "baseUrl": "https://api.openai.com/v1"
        })));
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_cache_gate_with_empty_questions() {
        let response = run(&cfg_with_gate(json!({
            "baseUrl": "https://api.openai.com/v1",
            "questions": []
        })));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_cache_gate_with_duplicate_question_names() {
        let response = run(&cfg_with_gate(json!({
            "baseUrl": "https://api.openai.com/v1",
            "questions": [
                {"name": "dup", "instructions": "a"},
                {"name": "dup", "instructions": "b"}
            ]
        })));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_rejects_cache_gate_baseurl_ending_in_decisions() {
        let response = run(&cfg_with_gate(json!({
            "baseUrl": "https://api.openai.com/v1/decisions",
            "questions": [{"name": "q", "instructions": "x"}]
        })));
        assert_ne!(response.status_code(), 200);
    }

    #[test]
    fn configure_accepts_valid_config_in_local_mode() {
        let mut tester = UnitTestBuilder::default()
            .local_mode()
            .with_config(&cfg("https://api.openai.com/v1", "http://postgrest:3000"))
            .with_backend(
                UnitHttpResponse::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"ok":true}"#),
            )
            .with_entrypoint(crate::configure);
        let response = tester.request(
            UnitHttpRequest::post()
                .with_path("/v1/chat/completions")
                .with_header("content-type", "application/json")
                .with_body(
                    r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#,
                ),
        );
        assert_eq!(response.status_code(), 200);
    }

    #[test]
    fn every_forbidden_vectordb_suffix_is_rejected() {
        let forbidden = crate::forbidden_vectordb_suffixes();
        let refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
        let mut sorted = refs.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec![
                "/rpc",
                "/rpc/semantic_cache_delete_v1",
                "/rpc/semantic_cache_get_exact_v1",
                "/rpc/semantic_cache_match_v1",
                "/rpc/semantic_cache_upsert_v1",
                "/semantic_cache_entries",
            ],
            "forbidden suffix set changed"
        );
        for suffix in &refs {
            for path in [format!("/rest/v1{suffix}"), format!("/rest/v1{suffix}/")] {
                let err = ai_semantic_cache_core::driver::reject_service_path_with_suffix(
                    "vectordb.baseUrl",
                    &path,
                    &refs,
                )
                .expect_err(&format!("path {path} must be rejected"));
                assert!(
                    err.to_string().contains(suffix),
                    "error for {path} should name a forbidden suffix, got: {err}"
                );
            }
        }
    }
}
