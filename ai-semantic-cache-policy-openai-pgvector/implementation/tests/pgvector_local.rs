// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.
//
// Integration tests that run the pgvector variant against a real pgvector
// Postgres behind a real PostgREST. The embedder and the upstream stay on the
// httpmock backend; only the vector store is real. They cover what the mocks
// cannot: the SQL contract as the gateway role sees it, database-side expiry
// (spec section 8), and the failure paths a real database produces.
//
// **Prerequisite: Docker Desktop** (mac/Windows). The gateway reaches the
// host-side PostgREST through Docker Desktop's `host.docker.internal`. Plain
// Linux Docker would need `--add-host=host.docker.internal:host-gateway`,
// which `pdk-test` does not expose, so CI skips these tests.
//
// Run locally with
// `cargo test --test pgvector_local -- --ignored --nocapture --test-threads=1`.

mod common;

use common::pgvector_local as pg;
use common::*;
use httpmock::MockServer;
use pdk_test::services::flex::{ApiConfig, Flex, FlexConfig, PolicyConfig};
use pdk_test::services::httpmock::{HttpMock, HttpMockConfig};
use pdk_test::{pdk_test, TestComposite};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

struct Rig {
    api_url: String,
    mock_server: MockServer,
    // Held so the gateway and the mock stay up for the whole test.
    _composite: TestComposite,
}

/// Start the gateway with the policy pointed at the local PostgREST.
/// `port` and `hostname` are distinct per test so a slow teardown of one
/// composite cannot collide with the next.
async fn start_rig(
    port: u16,
    hostname: &str,
    jwt: &str,
    embedder_dimension: u32,
    ttl_seconds: u32,
) -> anyhow::Result<Rig> {
    let httpmock_config = HttpMockConfig::builder()
        .port(80)
        .version("latest")
        .hostname("backend")
        .build();

    let policy_config = PolicyConfig::builder()
        .name(POLICY_NAME)
        .configuration(json!({
            "namespace": "pgv-ns",
            "embedder": {
                "baseUrl": "http://backend:80/v1",
                "model": "text-embedding-3-small",
                "apiKey": "sk-test",
                "dimension": embedder_dimension,
                "timeoutMs": 5000
            },
            "vectordb": {
                "baseUrl": pg::BASE_URL_FOR_FLEX,
                "jwt": jwt,
                "timeoutMs": 5000
            },
            "similarityThreshold": 0.92,
            "ttlSeconds": ttl_seconds,
            "exactCaching": false,
            "bypassOnStream": true,
            "promptExtractor": "openai",
            "cacheResponseStatusCodes": [200],
            "failureMode": "fail_open"
        }))
        .build();

    let api_config = ApiConfig::builder()
        .name("llm-api")
        .port(port)
        .path("/")
        .upstream(&httpmock_config)
        .policies([policy_config])
        .build();

    let flex_config = FlexConfig::builder()
        .version("1.11.0")
        .hostname(hostname)
        .with_api(api_config)
        .config_mounts([(POLICY_DIR, "policy"), (COMMON_CONFIG_DIR, "common")])
        .build();

    let composite = TestComposite::builder()
        .with_service(flex_config)
        .with_service(httpmock_config)
        .build()
        .await?;

    let flex: Flex = composite.service()?;
    let api_url = flex.external_url(port).unwrap();
    let backend: HttpMock = composite.service()?;
    let mock_server = MockServer::connect_async(backend.socket()).await;

    Ok(Rig {
        api_url,
        mock_server,
        _composite: composite,
    })
}

/// Embedding mock keyed on a prompt substring.
async fn mock_embedding(server: &MockServer, prompt: &str, vector: Vec<f64>) {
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
                        "data": [{"object": "embedding", "index": 0, "embedding": vector}],
                        "usage": {"prompt_tokens": 1, "total_tokens": 1}
                    })
                    .to_string(),
                );
        })
        .await;
}

async fn mock_upstream<'a>(server: &'a MockServer, prompt: &str) -> httpmock::Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method("POST")
                .path("/v1/chat/completions")
                .body_contains(prompt);
            then.status(200)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "id": "chatcmpl-real-pgv",
                        "choices": [{"message": {"content": "fresh"}}],
                        "usage": {"total_tokens": 9}
                    })
                    .to_string(),
                );
        })
        .await
}

/// POST a chat request; returns the `X-Cache` header and the body.
async fn chat(api_url: &str, prompt: &str) -> anyhow::Result<(String, String)> {
    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/chat/completions"))
        .header("Content-Type", "application/json")
        .body(
            json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "user", "content": prompt}]
            })
            .to_string(),
        )
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    let x_cache = resp
        .headers()
        .get("X-Cache")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    Ok((x_cache, resp.text().await?))
}

/// The upsert runs from the response filter and is best-effort, so poll the
/// table until it has `want` rows.
async fn wait_for_rows(db: &pg::PgvectorLocal, want: usize) -> anyhow::Result<usize> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut count = db.row_count()?;
    while count < want && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        count = db.row_count()?;
    }
    Ok(count)
}

#[pdk_test]
#[ignore = "needs a real pgvector + PostgREST (Docker Desktop only); run locally with `-- --ignored`"]
async fn miss_then_semantic_hit() -> anyhow::Result<()> {
    let db = pg::PgvectorLocal::start().await?;
    let rig = start_rig(8391, "local-flex-pgv-hit", &db.jwt(), 3, 3600).await?;

    // Two different prompts that embed to the same vector.
    let (first, second) = ("pgv-hit-first-prompt", "pgv-hit-second-prompt");
    mock_embedding(&rig.mock_server, first, vec![0.1, 0.2, 0.3]).await;
    mock_embedding(&rig.mock_server, second, vec![0.1, 0.2, 0.3]).await;
    let upstream_first = mock_upstream(&rig.mock_server, first).await;
    let upstream_second = mock_upstream(&rig.mock_server, second).await;

    let (x_cache, _) = chat(&rig.api_url, first).await?;
    assert_eq!(x_cache, "miss");
    upstream_first.assert_hits_async(1).await;
    assert_eq!(
        wait_for_rows(&db, 1).await?,
        1,
        "the miss must write one row through PostgREST"
    );

    let (x_cache, body) = chat(&rig.api_url, second).await?;
    assert_eq!(x_cache, "hit-semantic");
    assert!(body.contains("chatcmpl-real-pgv"), "cached body: {body}");
    upstream_second.assert_hits_async(0).await;
    Ok(())
}

#[pdk_test]
#[ignore = "needs a real pgvector + PostgREST (Docker Desktop only); run locally with `-- --ignored`"]
async fn expired_entry_is_a_miss() -> anyhow::Result<()> {
    let db = pg::PgvectorLocal::start().await?;
    // ttlSeconds 1: the row's expires_at is one second after the write.
    let rig = start_rig(8392, "local-flex-pgv-ttl", &db.jwt(), 3, 1).await?;

    let (first, third) = ("pgv-ttl-first", "pgv-ttl-third");
    for prompt in [first, third] {
        mock_embedding(&rig.mock_server, prompt, vec![0.1, 0.2, 0.3]).await;
        mock_upstream(&rig.mock_server, prompt).await;
    }

    let (x_cache, _) = chat(&rig.api_url, first).await?;
    assert_eq!(x_cache, "miss");
    assert_eq!(wait_for_rows(&db, 1).await?, 1);

    // Well past expiry. The row is still in the table (nothing purges it),
    // yet the database must not return it.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (x_cache, _) = chat(&rig.api_url, third).await?;
    assert_eq!(x_cache, "miss", "an expired row must not be returned");
    assert_eq!(
        db.expired_row_count()?,
        1,
        "the first row is still stored and past expires_at; only the query excludes it"
    );
    Ok(())
}

#[pdk_test]
#[ignore = "needs a real pgvector + PostgREST (Docker Desktop only); run locally with `-- --ignored`"]
async fn dimension_mismatch_falls_open() -> anyhow::Result<()> {
    let db = pg::PgvectorLocal::start().await?;
    // The embedder (and its configured dimension) says 4; the column is 3.
    // The policy's own dimension check passes, so the error comes from the
    // database via PostgREST.
    let rig = start_rig(8393, "local-flex-pgv-dim", &db.jwt(), 4, 3600).await?;

    let prompt = "pgv-dim-prompt";
    mock_embedding(&rig.mock_server, prompt, vec![0.1, 0.2, 0.3, 0.4]).await;
    let upstream = mock_upstream(&rig.mock_server, prompt).await;

    let (x_cache, body) = chat(&rig.api_url, prompt).await?;
    assert_eq!(x_cache, "bypass-error");
    assert!(
        body.contains("chatcmpl-real-pgv"),
        "falls open to upstream: {body}"
    );
    upstream.assert_hits_async(1).await;
    assert_eq!(db.row_count()?, 0, "nothing may be written on a mismatch");

    // Prove the cause: the database guard rejects the 4-wide vector.
    let (status, probe) = db.match_rpc(&db.jwt(), "[0.1,0.2,0.3,0.4]").await?;
    assert_eq!(status, 400, "body: {probe}");
    assert!(probe.contains("22000"), "expected SQLSTATE 22000: {probe}");
    Ok(())
}

#[pdk_test]
#[ignore = "needs a real pgvector + PostgREST (Docker Desktop only); run locally with `-- --ignored`"]
async fn wrong_role_jwt_falls_open() -> anyhow::Result<()> {
    let db = pg::PgvectorLocal::start().await?;
    // `authenticator` may switch to this role, but it has no grants on the
    // cache functions, so PostgREST answers 401/403.
    let rig = start_rig(
        8394,
        "local-flex-pgv-role",
        &db.jwt_for_role("pgrst_anon"),
        3,
        3600,
    )
    .await?;

    let prompt = "pgv-role-prompt";
    mock_embedding(&rig.mock_server, prompt, vec![0.1, 0.2, 0.3]).await;
    let upstream = mock_upstream(&rig.mock_server, prompt).await;

    let (x_cache, _) = chat(&rig.api_url, prompt).await?;
    assert_eq!(x_cache, "bypass-error");
    upstream.assert_hits_async(1).await;
    assert_eq!(db.row_count()?, 0);

    // Prove the cause: this token's role cannot call the function.
    let (status, probe) = db
        .match_rpc(&db.jwt_for_role("pgrst_anon"), "[0.1,0.2,0.3]")
        .await?;
    assert!(
        status == 401 || status == 403,
        "status {status}, body: {probe}"
    );
    Ok(())
}

/// Sanity check on the harness itself: the gateway-role JWT can call the
/// match function and the anonymous role cannot.
#[pdk_test]
#[ignore = "needs a real pgvector + PostgREST (Docker Desktop only); run locally with `-- --ignored`"]
async fn harness_roles_behave() -> anyhow::Result<()> {
    let db = pg::PgvectorLocal::start().await?;
    let call = |token: String| async move {
        reqwest::Client::new()
            .post(format!(
                "{}/rpc/semantic_cache_match_v1",
                pg::BASE_URL_FOR_HOST
            ))
            .bearer_auth(token)
            .json(&json!({
                "p_namespace": "n", "p_model": "m",
                "p_embedding": "[0.1,0.2,0.3]", "p_k": 1
            }))
            .send()
            .await
    };
    let ok = call(db.jwt()).await?;
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.json::<Value>().await?, json!([]));
    let denied = call(db.jwt_for_role("pgrst_anon")).await?;
    assert!(denied.status() == 401 || denied.status() == 403);
    Ok(())
}
