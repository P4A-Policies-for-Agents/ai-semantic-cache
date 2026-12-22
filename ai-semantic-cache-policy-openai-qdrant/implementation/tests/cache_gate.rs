// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.
//
// Integration tests for the optional cache gate (LLM-judged cache-write
// gate). The judge is an httpmock endpoint at `backend:80/v1/decisions`.
// The vector store is a real Qdrant OSS container (Docker Desktop), as in
// `qdrant_local.rs`; the embedder and upstream are httpmock.
//
// Two APIs share one Flex + one httpmock backend; they differ only in
// `cacheGate.onGateError`:
//   - port 8387: `skip_write`
//   - port 8388: `write`
//
// All cases exercise the MISS path (empty Qdrant search), so they do not
// depend on the semantic-hit path. Every case uses a distinct model, and the
// upsert is observed by counting Qdrant points filtered on that model.
//
// What each case observes:
//   - vector-store upsert: Qdrant `points/count` filtered by model.
//   - exact-cache write: a second identical request. If the exact cache was
//     written it is served as `X-Cache: hit-exact`; if the write was gated
//     off it is another `X-Cache: miss`.
//
// The upsert is best-effort from the response filter, so "write happened"
// assertions poll; "write absent" assertions settle for a fixed interval
// first.

// The shared harness also carries helpers used only by `qdrant_local.rs`.
#[allow(dead_code)]
mod common;

use common::qdrant_local as qd;
use common::*;
use httpmock::{Mock, MockServer};
use pdk_test::services::flex::{ApiConfig, Flex, FlexConfig, PolicyConfig};
use pdk_test::services::httpmock::{HttpMock, HttpMockConfig};
use pdk_test::{pdk_test, TestComposite};
use serde_json::json;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const SKIP_PORT: u16 = 8387;
const WRITE_PORT: u16 = 8388;
const COLLECTION: &str = "ai-semantic-cache-gate-test";
const DIMENSION: u32 = 3;
/// Gate timeout configured on both APIs.
const GATE_TIMEOUT_MS: u64 = 1500;
/// Judge stall: comfortably longer than `GATE_TIMEOUT_MS`.
const STALL: Duration = Duration::from_millis(4000);
/// How long to wait before asserting that something did NOT happen.
const SETTLE: Duration = Duration::from_millis(2500);

struct TestSetup {
    // Held to keep the Qdrant container handle alive. The struct lives in a
    // process-wide static (`TEST_SETUP`) and is never dropped, so the
    // container is not reclaimed by this handle during the run.
    _qdrant: qd::QdrantLocal,
    skip_url: String,
    write_url: String,
    mock_server: MockServer,
}

impl std::fmt::Debug for TestSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestSetup")
            .field("skip_url", &self.skip_url)
            .field("write_url", &self.write_url)
            .finish()
    }
}

static TEST_SETUP: OnceLock<TestSetup> = OnceLock::new();

fn policy(namespace: &str, on_gate_error: &str) -> PolicyConfig {
    PolicyConfig::builder()
        .name(POLICY_NAME)
        .configuration(json!({
            "namespace": namespace,
            "embedder": {
                "baseUrl": "http://backend:80/v1",
                "model": "text-embedding-3-small",
                "apiKey": "sk-test",
                "dimension": DIMENSION,
                "timeoutMs": 5000
            },
            "vectordb": {
                "baseUrl": qd::BASE_URL_FOR_FLEX,
                "collection": COLLECTION,
                "timeoutMs": 5000
            },
            "similarityThreshold": 0.92,
            "ttlSeconds": 3600,
            "exactCaching": true,
            "bypassOnStream": true,
            "promptExtractor": "openai",
            "cacheResponseStatusCodes": [200],
            "failureMode": "fail_open",
            "cacheGate": {
                "baseUrl": "http://backend:80/v1",
                "apiKey": "gate-test-key",
                "model": "gpt-6-luna",
                "timeoutMs": GATE_TIMEOUT_MS,
                "maxResponseChars": 8000,
                "onGateError": on_gate_error,
                "questions": [
                    {"name": "time_sensitive", "instructions": "Is the response time sensitive?", "threshold": 0.5},
                    {"name": "contains_personal_data", "instructions": "Does it contain personal data?", "threshold": 0.5}
                ]
            }
        }))
        .build()
}

async fn setup_test() -> anyhow::Result<&'static TestSetup> {
    if let Some(setup) = TEST_SETUP.get() {
        return Ok(setup);
    }

    let qdrant = qd::QdrantLocal::start()?;
    qd::wait_ready().await?;
    qd::create_collection(COLLECTION, DIMENSION).await?;

    let httpmock_config = HttpMockConfig::builder()
        .port(80)
        .version("latest")
        .hostname("backend")
        .build();

    let skip_api = ApiConfig::builder()
        .name("llm-api-skip")
        .port(SKIP_PORT)
        .path("/")
        .upstream(&httpmock_config)
        .policies([policy("gate-skip-ns", "skip_write")])
        .build();
    let write_api = ApiConfig::builder()
        .name("llm-api-write")
        .port(WRITE_PORT)
        .path("/")
        .upstream(&httpmock_config)
        .policies([policy("gate-write-ns", "write")])
        .build();

    let flex_config = FlexConfig::builder()
        .version("1.11.0")
        .hostname("local-flex")
        .with_api(skip_api)
        .with_api(write_api)
        .config_mounts([(POLICY_DIR, "policy"), (COMMON_CONFIG_DIR, "common")])
        .build();

    let composite = TestComposite::builder()
        .with_service(flex_config)
        .with_service(httpmock_config)
        .build()
        .await?;

    let flex: Flex = composite.service()?;
    let skip_url = flex.external_url(SKIP_PORT).unwrap();
    let write_url = flex.external_url(WRITE_PORT).unwrap();

    let backend: HttpMock = composite.service()?;
    let mock_server = MockServer::connect_async(backend.socket()).await;

    std::mem::forget(composite);

    let setup = TestSetup {
        _qdrant: qdrant,
        skip_url,
        write_url,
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

/// Mocks every dependency of the miss path except the judge. Returns the
/// upstream mock; the vector upsert is observed on Qdrant itself.
struct MissMocks<'a> {
    model: String,
    upstream: Mock<'a>,
}

/// Number of points in the test collection written for `model`.
async fn count_model_points(model: &str) -> anyhow::Result<usize> {
    let url = format!(
        "{}/collections/{COLLECTION}/points/count",
        qd::BASE_URL_FOR_HOST
    );
    let body = json!({
        "exact": true,
        "filter": {"must": [{"key": "model", "match": {"value": model}}]}
    });
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let v: serde_json::Value = resp.json().await?;
    let count = v["result"]["count"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("qdrant count response missing result.count: {v}"))?;
    Ok(count as usize)
}

async fn mock_miss_path<'a>(server: &'a MockServer, model: &str, prompt: &str) -> MissMocks<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/embeddings")
                .body_contains(prompt);
            then.status(200)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "object": "list",
                        "model": "text-embedding-3-small",
                        "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3]}],
                        "usage": {"prompt_tokens": 4, "total_tokens": 4}
                    })
                    .to_string(),
                );
        })
        .await;
    let upstream = server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/chat/completions")
                .body_contains(prompt);
            then.status(200)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "id": "chatcmpl-gate",
                        "choices": [{"message": {"content": "gate test answer"}}],
                        "usage": {"total_tokens": 9}
                    })
                    .to_string(),
                );
        })
        .await;
    MissMocks {
        model: model.to_string(),
        upstream,
    }
}

/// Judge answers: one probability per configured question.
fn judge_answers(time_sensitive: f64, personal_data: f64) -> String {
    json!({
        "answers": [
            {"type": "predicate", "name": "time_sensitive", "probability": time_sensitive},
            {"type": "predicate", "name": "contains_personal_data", "probability": personal_data}
        ]
    })
    .to_string()
}

async fn mock_judge<'a>(
    server: &'a MockServer,
    prompt: &str,
    status: u16,
    body: String,
    delay: Option<Duration>,
) -> Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/decisions")
                .header("authorization", "Bearer gate-test-key")
                .body_contains(prompt);
            let t = then
                .status(status)
                .header("Content-Type", "application/json")
                .body(body);
            if let Some(d) = delay {
                t.delay(d);
            }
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

/// Poll until Qdrant holds at least `want` points for `model` (best-effort
/// async upsert).
async fn eventually_points(model: &str, want: usize) -> anyhow::Result<usize> {
    let mut n = count_model_points(model).await?;
    for _ in 0..40 {
        if n >= want {
            return Ok(n);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        n = count_model_points(model).await?;
    }
    Ok(n)
}

/// Asserts that no write of either kind happened for a response that the
/// gate should have kept out of the cache: no vector upsert, and a second
/// identical request is another miss (the exact cache was not written).
async fn assert_no_writes(
    base_url: &str,
    model: &str,
    prompt: &str,
    m: &MissMocks<'_>,
) -> anyhow::Result<()> {
    tokio::time::sleep(SETTLE).await;
    assert_eq!(
        count_model_points(&m.model).await?,
        0,
        "no vector upsert expected"
    );

    let second = post_chat(base_url, model, prompt).await?;
    assert_eq!(second.status(), 200);
    assert_eq!(
        x_cache(&second),
        "miss",
        "exact cache must not have been written: second request must miss"
    );
    tokio::time::sleep(SETTLE).await;
    assert_eq!(
        count_model_points(&m.model).await?,
        0,
        "no vector upsert expected after the second request either"
    );
    Ok(())
}

/// Asserts that both writes happened: vector upsert observed, and a second
/// identical request is served from the exact cache.
async fn assert_both_writes(
    base_url: &str,
    model: &str,
    prompt: &str,
    m: &MissMocks<'_>,
) -> anyhow::Result<()> {
    let upserts = eventually_points(&m.model, 1).await?;
    assert_eq!(upserts, 1, "expected exactly one vector upsert");

    let second = post_chat(base_url, model, prompt).await?;
    assert_eq!(second.status(), 200);
    assert_eq!(
        x_cache(&second),
        "hit-exact",
        "exact cache must have been written: second request must hit-exact"
    );
    Ok(())
}

#[pdk_test]
async fn gate_veto_skips_upsert() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "gate-veto-prompt-unique-token";
    let model = "model-gate-veto";

    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    // time_sensitive = 0.9 >= threshold 0.5 -> veto.
    let judge = mock_judge(
        &setup.mock_server,
        prompt,
        200,
        judge_answers(0.9, 0.1),
        None,
    )
    .await;

    let resp = post_chat(&setup.skip_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;

    // Neither the vector upsert nor the exact-cache write may happen.
    assert_no_writes(&setup.skip_url, model, prompt, &m).await
}

#[pdk_test]
async fn gate_pass_writes() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "gate-allow-prompt-unique-token";
    let model = "model-gate-allow";

    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    // Every answer below its threshold -> cache.
    let judge = mock_judge(
        &setup.mock_server,
        prompt,
        200,
        judge_answers(0.1, 0.2),
        None,
    )
    .await;

    let resp = post_chat(&setup.skip_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;

    assert_both_writes(&setup.skip_url, model, prompt, &m).await
}

#[pdk_test]
async fn gate_error_skip_write() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "gate-503-skip-prompt-unique-token";
    let model = "model-gate-503-skip";

    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(&setup.mock_server, prompt, 503, "unavailable".into(), None).await;

    let resp = post_chat(&setup.skip_url, model, prompt).await?;
    // The client response is unaffected by the judge failure.
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;

    assert_no_writes(&setup.skip_url, model, prompt, &m).await
}

#[pdk_test]
async fn gate_error_write() -> anyhow::Result<()> {
    let setup = setup_test().await?;
    let prompt = "gate-503-write-prompt-unique-token";
    let model = "model-gate-503-write";

    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(&setup.mock_server, prompt, 503, "unavailable".into(), None).await;

    let resp = post_chat(&setup.write_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;

    assert_both_writes(&setup.write_url, model, prompt, &m).await
}

#[pdk_test]
async fn gate_refusal_applies_on_error() -> anyhow::Result<()> {
    // A judge `refusal` answer is an error verdict: onGateError decides,
    // never a cache write by default. skip_write -> nothing written;
    // write -> written.
    let setup = setup_test().await?;
    let refusal = json!({
        "answers": [
            {"type": "refusal", "name": "time_sensitive", "probability": 0.0},
            {"type": "predicate", "name": "contains_personal_data", "probability": 0.0}
        ]
    })
    .to_string();

    // skip_write API.
    let prompt = "gate-refusal-skip-prompt-unique-token";
    let model = "model-gate-refusal-skip";
    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(&setup.mock_server, prompt, 200, refusal.clone(), None).await;
    let resp = post_chat(&setup.skip_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;
    assert_no_writes(&setup.skip_url, model, prompt, &m).await?;

    // write API.
    let prompt = "gate-refusal-write-prompt-unique-token";
    let model = "model-gate-refusal-write";
    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(&setup.mock_server, prompt, 200, refusal, None).await;
    let resp = post_chat(&setup.write_url, model, prompt).await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    judge.assert_hits_async(1).await;
    assert_both_writes(&setup.write_url, model, prompt, &m).await
}

#[pdk_test]
async fn gate_stall_applies_on_error() -> anyhow::Result<()> {
    // The judge stalls past `timeoutMs`: the client response still returns
    // and the onGateError branch applies (skip_write -> no writes; write ->
    // writes).
    let setup = setup_test().await?;
    assert!(STALL > Duration::from_millis(GATE_TIMEOUT_MS));

    // skip_write API.
    let prompt = "gate-stall-skip-prompt-unique-token";
    let model = "model-gate-stall-skip";
    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(
        &setup.mock_server,
        prompt,
        200,
        judge_answers(0.0, 0.0),
        Some(STALL),
    )
    .await;
    let t = Instant::now();
    let resp = post_chat(&setup.skip_url, model, prompt).await?;
    assert!(
        t.elapsed() < STALL,
        "response must not wait for the stalled judge"
    );
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    assert!(judge.hits_async().await >= 1, "judge must have been called");
    // Wait out the stalled judge reply too, so a late (ignored) answer
    // cannot be mistaken for a write.
    tokio::time::sleep(STALL).await;
    assert_no_writes(&setup.skip_url, model, prompt, &m).await?;

    // write API.
    let prompt = "gate-stall-write-prompt-unique-token";
    let model = "model-gate-stall-write";
    let m = mock_miss_path(&setup.mock_server, model, prompt).await;
    let judge = mock_judge(
        &setup.mock_server,
        prompt,
        200,
        judge_answers(0.0, 0.0),
        Some(STALL),
    )
    .await;
    let t = Instant::now();
    let resp = post_chat(&setup.write_url, model, prompt).await?;
    assert!(
        t.elapsed() < STALL,
        "response must not wait for the stalled judge"
    );
    assert_eq!(resp.status(), 200);
    assert_eq!(x_cache(&resp), "miss");
    m.upstream.assert_async().await;
    assert!(judge.hits_async().await >= 1, "judge must have been called");
    assert_both_writes(&setup.write_url, model, prompt, &m).await
}
