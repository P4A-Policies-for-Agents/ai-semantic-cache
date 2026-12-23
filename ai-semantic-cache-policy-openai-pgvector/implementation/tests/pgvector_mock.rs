// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.
//
// CI integration tests for the pgvector variant. The embedder, the PostgREST
// RPC endpoints and the upstream are all httpmock endpoints on `backend:80`,
// so the tests need no service on the host (a real PostgREST + pgvector is
// covered by the `#[ignore]`d tests). The store is reached through
// `POST /rpc/semantic_cache_<fn>_v1`.
//
// Every case uses a distinct model and prompt so its mocks do not collide
// with another case's. The exact cache lives in the platform KV, not behind
// the RPC, so `semantic_cache_get_exact_v1` is never expected to be called.

#[allow(dead_code)]
mod common;

use base64::Engine as _;
use common::*;
use httpmock::{Mock, MockServer};
use pdk_test::services::flex::{ApiConfig, Flex, FlexConfig, PolicyConfig};
use pdk_test::services::httpmock::{HttpMock, HttpMockConfig};
use pdk_test::{pdk_test, TestComposite};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;

const API_PORT: u16 = 8185;
const NAMESPACE: &str = "test-ns";
const MATCH_PATH: &str = "/rpc/semantic_cache_match_v1";
const UPSERT_PATH: &str = "/rpc/semantic_cache_upsert_v1";
const EXACT_PATH: &str = "/rpc/semantic_cache_get_exact_v1";

struct TestSetup {
    api_url: String,
    mock_server: MockServer,
}

impl std::fmt::Debug for TestSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestSetup")
            .field("api_url", &self.api_url)
            .finish()
    }
}

static TEST_SETUP: OnceLock<TestSetup> = OnceLock::new();

async fn setup_test() -> anyhow::Result<&'static TestSetup> {
    if let Some(setup) = TEST_SETUP.get() {
        return Ok(setup);
    }

    let httpmock_config = HttpMockConfig::builder()
        .port(80)
        .version("latest")
        .hostname("backend")
        .build();

    let policy_config = PolicyConfig::builder()
        .name(POLICY_NAME)
        .configuration(json!({
            "namespace": NAMESPACE,
            "embedder": {
                "baseUrl": "http://backend:80/v1",
                "model": "text-embedding-3-small",
                "apiKey": "sk-test",
                "dimension": 3,
                "timeoutMs": 5000
            },
            "vectordb": {
                "baseUrl": "http://backend:80",
                "jwt": "test-jwt",
                "apiKey": "test-apikey",
                "timeoutMs": 5000
            },
            "similarityThreshold": 0.92,
            "ttlSeconds": 3600,
            "exactCaching": true,
            "bypassOnStream": true,
            "promptExtractor": "openai",
            "cacheResponseStatusCodes": [200],
            "failureMode": "fail_open"
        }))
        .build();

    let api_config = ApiConfig::builder()
        .name("llm-api")
        .port(API_PORT)
        .path("/")
        .upstream(&httpmock_config)
        .policies([policy_config])
        .build();

    let flex_config = FlexConfig::builder()
        .version("1.11.0")
        .hostname("local-flex")
        .with_api(api_config)
        .config_mounts([(POLICY_DIR, "policy"), (COMMON_CONFIG_DIR, "common")])
        .build();

    let composite = TestComposite::builder()
        .with_service(flex_config)
        .with_service(httpmock_config)
        .build()
        .await?;

    let flex: Flex = composite.service()?;
    let api_url = flex.external_url(API_PORT).unwrap();

    let backend: HttpMock = composite.service()?;
    let mock_server = MockServer::connect_async(backend.socket()).await;

    std::mem::forget(composite);

    let setup = TestSetup {
        api_url,
        mock_server,
    };
    TEST_SETUP
        .set(setup)
        .expect("TEST_SETUP should only be initialized once");

    Ok(TEST_SETUP.get().unwrap())
}

fn chat_request(model: &str, prompt: &str) -> String {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}]
    })
    .to_string()
}

fn embedding_response(vector: Vec<f64>) -> Value {
    json!({
        "object": "list",
        "model": "text-embedding-3-small",
        "data": [{"object": "embedding", "index": 0, "embedding": vector}],
        "usage": {"prompt_tokens": 4, "total_tokens": 4}
    })
}

/// A cached payload as the store returns it. `CachedPayload` serializes
/// `body: Vec<u8>` as a base64 string.
fn cached_payload(body: &str) -> Value {
    let body_b64 = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
    json!({
        "status": 200,
        "headers": [["content-type", "application/json"]],
        "body": body_b64,
        "usage_total_tokens": 42,
        "written_at": 1716300000_u64
    })
}

/// One row of a `semantic_cache_match_v1` result.
fn match_row(model: &str, score: f64, payload: Value) -> Value {
    json!({
        "namespace": NAMESPACE,
        "model": model,
        "prompt_sha": "abc123",
        "score": score,
        "payload": payload
    })
}

async fn mock_embedding(server: &MockServer, prompt: &str) {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/embeddings")
                .body_contains(prompt);
            then.status(200)
                .header("Content-Type", "application/json")
                .body(embedding_response(vec![0.1, 0.2, 0.3]).to_string());
        })
        .await;
}

/// `upsert` mock for one model. Returns the mock so tests can count hits.
async fn mock_upsert<'a>(server: &'a MockServer, model: &str, status: u16) -> Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path(UPSERT_PATH)
                .header("authorization", "Bearer test-jwt")
                .header("apikey", "test-apikey")
                .body_contains("\"p_ttl_seconds\":3600")
                .body_contains(format!("\"p_model\":\"{model}\""));
            then.status(status);
        })
        .await
}

/// The exact-cache RPC must never be called (the exact cache is the KV).
async fn mock_exact_never<'a>(server: &'a MockServer, model: &str) -> Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path(EXACT_PATH)
                .body_contains(format!("\"p_model\":\"{model}\""));
            then.status(200)
                .header("Content-Type", "application/json")
                .body("[]");
        })
        .await
}

/// `match` mock for one model. `status`/`body` is the canned answer.
async fn mock_match<'a>(
    server: &'a MockServer,
    model: &str,
    status: u16,
    body: String,
) -> Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path(MATCH_PATH)
                .body_contains(format!("\"p_model\":\"{model}\""));
            then.status(status)
                .header("Content-Type", "application/json")
                .body(body);
        })
        .await
}

async fn mock_upstream<'a>(server: &'a MockServer, prompt: &str, status: u16) -> Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/chat/completions")
                .body_contains(prompt);
            then.status(status)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "id": "chatcmpl-fresh",
                        "choices": [{"message": {"content": "fresh answer"}}],
                        "usage": {"total_tokens": 9}
                    })
                    .to_string(),
                );
        })
        .await
}

async fn post_chat(base_url: &str, model: &str, prompt: &str) -> anyhow::Result<reqwest::Response> {
    Ok(reqwest::Client::new()
        .post(format!("{base_url}/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(chat_request(model, prompt))
        .send()
        .await?)
}

fn x_cache(resp: &reqwest::Response) -> String {
    resp.headers()
        .get("X-Cache")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Poll until `mock` has at least `want` hits (the upsert is best-effort
/// from the response filter).
async fn eventually_hits(mock: &Mock<'_>, want: usize) -> usize {
    let mut hits = mock.hits_async().await;
    for _ in 0..40 {
        if hits >= want {
            return hits;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        hits = mock.hits_async().await;
    }
    hits
}

async fn miss_writes(
    setup: &TestSetup,
    model: &str,
    prompt: &str,
    upsert_status: u16,
) -> anyhow::Result<()> {
    mock_embedding(&setup.mock_server, prompt).await;
    let exact = mock_exact_never(&setup.mock_server, model).await;
    let matched = mock_match(&setup.mock_server, model, 200, "[]".into()).await;
    let upsert = mock_upsert(&setup.mock_server, model, upsert_status).await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 200).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    upstream.assert_async().await;
    matched.assert_hits_async(1).await;

    assert_eq!(
        eventually_hits(&upsert, 1).await,
        1,
        "expected one upsert RPC with bearer JWT, apikey, ttl and model"
    );
    exact.assert_hits_async(0).await;
    Ok(())
}

#[pdk_test]
async fn cache_miss_writes_via_upsert_rpc() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    miss_writes(
        setup,
        "model-miss-writes",
        "miss-writes-prompt-unique-token",
        204,
    )
    .await
}

#[pdk_test]
async fn cache_miss_writes_when_upsert_returns_200_empty_body() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    miss_writes(
        setup,
        "model-miss-writes-200",
        "miss-writes-200-prompt-unique-token",
        200,
    )
    .await
}

#[pdk_test]
async fn semantic_hit_above_threshold() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "semantic-hit-prompt-unique-token";
    let model = "model-semantic-hit";

    mock_embedding(&setup.mock_server, prompt).await;
    let cached = cached_payload(
        r#"{"id":"chatcmpl-cached","choices":[{"message":{"content":"Cached!"}}],"usage":{"total_tokens":7}}"#,
    );
    mock_match(
        &setup.mock_server,
        model,
        200,
        json!([match_row(model, 0.97, cached)]).to_string(),
    )
    .await;
    let upsert = mock_upsert(&setup.mock_server, model, 204).await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 500).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "hit-semantic");
    let body = resp.text().await?;
    assert!(
        body.contains("chatcmpl-cached"),
        "cached body expected: {body}"
    );
    upstream.assert_hits_async(0).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    upsert.assert_hits_async(0).await;
    Ok(())
}

#[pdk_test]
async fn cache_miss_below_threshold() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "below-threshold-prompt-unique";
    let model = "model-below-threshold";

    mock_embedding(&setup.mock_server, prompt).await;
    let cached =
        cached_payload(r#"{"id":"old-cached","choices":[{"message":{"content":"stale"}}]}"#);
    mock_match(
        &setup.mock_server,
        model,
        200,
        json!([match_row(model, 0.80, cached)]).to_string(),
    )
    .await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 200).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss", "score 0.80 < 0.92, expected miss");
    upstream.assert_async().await;
    Ok(())
}

#[pdk_test]
async fn rpc_403_falls_open_with_bypass_error() -> anyhow::Result<()> {
    // A permission failure on the store (wrong role / revoked grant) must not
    // take the LLM route down: the client still gets the upstream answer.
    let setup = setup_test().await?;
    let prompt = "rpc-403-prompt-unique-token";
    let model = "model-rpc-403";

    mock_embedding(&setup.mock_server, prompt).await;
    let matched = mock_match(
        &setup.mock_server,
        model,
        403,
        json!({"code": "42501", "message": "permission denied for function"}).to_string(),
    )
    .await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 200).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "bypass-error");
    let body = resp.text().await?;
    assert!(
        body.contains("fresh answer"),
        "upstream answer expected: {body}"
    );
    matched.assert_hits_async(1).await;
    upstream.assert_async().await;
    Ok(())
}

#[pdk_test]
async fn rpc_404_is_an_error_not_a_miss() -> anyhow::Result<()> {
    // PostgREST answers 404 for an unknown function (schema not installed or
    // not exposed). That is a misconfiguration, not an empty cache.
    let setup = setup_test().await?;
    let prompt = "rpc-404-prompt-unique-token";
    let model = "model-rpc-404";

    mock_embedding(&setup.mock_server, prompt).await;
    // Empty array body: only the 404 status can make this an error.
    let matched = mock_match(&setup.mock_server, model, 404, "[]".into()).await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 200).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        x_cache(&resp),
        "bypass-error",
        "a 404 from the store must not be reported as a plain miss"
    );
    matched.assert_hits_async(1).await;
    upstream.assert_async().await;
    Ok(())
}

#[pdk_test]
async fn non_array_match_body_falls_open() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "non-array-prompt-unique-token";
    let model = "model-non-array";

    mock_embedding(&setup.mock_server, prompt).await;
    let matched = mock_match(&setup.mock_server, model, 200, "{}".into()).await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 200).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "bypass-error");
    matched.assert_hits_async(1).await;
    upstream.assert_async().await;
    Ok(())
}

#[pdk_test]
async fn namespace_and_model_carried_in_match_body() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "ns-model-prompt-unique-token";
    let model = "model-ns-and-model";

    mock_embedding(&setup.mock_server, prompt).await;
    // Matches only when the body carries both the namespace and the model.
    let cached =
        cached_payload(r#"{"id":"chatcmpl-scoped","choices":[{"message":{"content":"scoped"}}]}"#);
    let scoped = setup
        .mock_server
        .mock_async(|when, then| {
            when.method("POST")
                .path(MATCH_PATH)
                .body_contains(format!("\"p_namespace\":\"{NAMESPACE}\""))
                .body_contains(format!("\"p_model\":\"{model}\""));
            then.status(200)
                .header("Content-Type", "application/json")
                .body(json!([match_row(model, 0.99, cached)]).to_string());
        })
        .await;
    let upstream = mock_upstream(&setup.mock_server, prompt, 500).await;

    let resp = post_chat(&setup.api_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "hit-semantic");
    scoped.assert_hits_async(1).await;
    upstream.assert_hits_async(0).await;
    Ok(())
}
