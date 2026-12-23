// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.

//! ai-semantic-cache-policy-openai-pgvector: variant binary.
//!
//! All shared lifecycle plumbing (request/response filters, exact-cache
//! KV path, header injection, embedder) lives in
//! `ai_semantic_cache_core::driver`. This crate ships only:
//! - `PdkPgvectorStore`: PDK-flavored `VectorStore` impl that calls the
//!   `semantic_cache_*_v1` Postgres functions through PostgREST
//!   (`POST <base>/rpc/<function>`); request and response shaping lives in
//!   the pure `rpc` module.
//! - `#[entrypoint]` that wires the generated `Config` into `driver::run`.

mod generated;
mod rpc;

#[cfg(test)]
mod tests;

use crate::generated::config::{
    CacheGateConfig as GenGate, Config, EmbedderConfig as GenEmbedder, VectordbConfig as GenStore,
};
use ai_semantic_cache_core::{
    driver::{self, DriverConfig, GateSetup},
    embed::{Embedder, PdkOpenAICompatibleEmbedder},
    error::StoreError,
    gate::{self, GateConfig, GateQuestion, OnGateError},
    key::CacheKey,
    store::{CachedPayload, Match, VectorStore},
};
use anyhow::Result;
use async_trait::async_trait;
use pdk::data_storage::DataStorageBuilder;
use pdk::hl::*;
use pdk::policy_violation::PolicyViolations;
use std::rc::Rc;
use std::time::Duration;

const POLICY_NAME: &str = "ai-semantic-cache-policy-openai-pgvector";
const DEFAULT_SCHEMA: &str = "public";

#[entrypoint]
async fn configure(
    launcher: Launcher,
    Configuration(bytes): Configuration,
    policy_violations: PolicyViolations,
    store_builder: DataStorageBuilder,
) -> Result<()> {
    let cfg: Config = serde_json::from_slice(&bytes)?;
    driver::reject_service_path_with_suffix(
        "embedder.baseUrl",
        cfg.embedder.base_url.uri().path(),
        &["/embeddings", "/v1/embeddings"],
    )?;
    // The store appends `/rpc/<function>` itself, so a baseUrl that already
    // names the rpc root, a function, or the table would double a segment.
    let forbidden = forbidden_vectordb_suffixes();
    let forbidden: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    driver::reject_service_path_with_suffix(
        "vectordb.baseUrl",
        cfg.vectordb.base_url.uri().path(),
        &forbidden,
    )?;
    validate_schema(&cfg.vectordb)?;
    if let Some(g) = cfg.cache_gate.as_ref() {
        driver::reject_service_path_with_suffix(
            "cacheGate.baseUrl",
            g.base_url.uri().path(),
            &["/decisions"],
        )?;
    }
    let driver_cfg = build_driver_config(&cfg)?;
    let embedder_factory = build_embedder_factory(cfg.embedder.clone());
    let store_factory = build_store_factory(cfg.vectordb.clone());
    driver::run(
        launcher,
        driver_cfg,
        store_builder,
        policy_violations,
        embedder_factory,
        store_factory,
    )
    .await
}

/// Path suffixes that a `vectordb.baseUrl` must not end in.
fn forbidden_vectordb_suffixes() -> Vec<String> {
    let mut v = vec!["/rpc".to_string(), "/semantic_cache_entries".to_string()];
    for f in [
        rpc::FN_MATCH,
        rpc::FN_UPSERT,
        rpc::FN_GET_EXACT,
        rpc::FN_DELETE,
    ] {
        v.push(format!("/rpc/{f}"));
    }
    v
}

/// An explicit empty or whitespace-only `schema` is a configuration error
/// (unset means `public`).
fn validate_schema(store: &GenStore) -> Result<()> {
    if let Some(s) = store.schema.as_deref() {
        if s.trim().is_empty() {
            anyhow::bail!("vectordb.schema must not be empty");
        }
    }
    Ok(())
}

/// Map the optional `cacheGate` block to the core `GateSetup`, applying
/// defaults for unset fields and validating the question list. A
/// validation failure fails policy configuration.
fn build_gate_setup(g: &GenGate) -> Result<GateSetup> {
    let questions = match g.questions.as_ref() {
        Some(qs) => qs
            .iter()
            .map(|q| GateQuestion {
                name: q.name.clone(),
                instructions: q.instructions.clone(),
                threshold: q.threshold.unwrap_or(0.5) as f32,
            })
            .collect(),
        None => gate::default_questions(),
    };
    let on_gate_error = match g.on_gate_error.as_deref().unwrap_or("skip_write") {
        "skip_write" => OnGateError::SkipWrite,
        "write" => OnGateError::Write,
        other => anyhow::bail!("cacheGate.onGateError: unknown value '{other}'"),
    };
    let gate_cfg = GateConfig {
        base_url: g.base_url.uri().to_string(),
        api_key: g.api_key.clone(),
        model: g.model.clone().unwrap_or_else(|| "gpt-6-luna".to_string()),
        timeout_ms: g.timeout_ms.unwrap_or(3000).max(1) as u64,
        max_response_chars: g.max_response_chars.unwrap_or(8000).max(1) as usize,
        on_gate_error,
        questions,
    };
    gate::validate(&gate_cfg).map_err(|e| anyhow::anyhow!(e))?;
    Ok(GateSetup {
        service: g.base_url.clone(),
        cfg: gate_cfg,
    })
}

fn build_driver_config(cfg: &Config) -> Result<DriverConfig> {
    let gate = cfg.cache_gate.as_ref().map(build_gate_setup).transpose()?;
    Ok(DriverConfig {
        policy_name: POLICY_NAME,
        namespace: cfg.namespace.clone(),
        similarity_threshold: cfg.similarity_threshold.unwrap_or(0.92) as f32,
        ttl_seconds: cfg.ttl_seconds.unwrap_or(3600) as u64,
        exact_caching: cfg.exact_caching.unwrap_or(true),
        bypass_on_stream: cfg.bypass_on_stream.unwrap_or(true),
        prompt_extractor: cfg
            .prompt_extractor
            .clone()
            .unwrap_or_else(|| "openai".to_string()),
        cache_response_status_codes: cfg
            .cache_response_status_codes
            .clone()
            .unwrap_or_else(|| vec![200])
            .into_iter()
            .map(|c| c as u16)
            .collect(),
        failure_mode: cfg
            .failure_mode
            .clone()
            .unwrap_or_else(|| "fail_open".to_string()),
        gate,
    })
}

fn build_embedder_factory(emb: GenEmbedder) -> driver::EmbedderFactory {
    Rc::new(move |http: Rc<HttpClient>| -> Rc<dyn Embedder> {
        Rc::new(PdkOpenAICompatibleEmbedder::new(
            emb.base_url.clone(),
            emb.model.clone(),
            emb.api_key.clone(),
            emb.auth_header
                .clone()
                .unwrap_or_else(|| "Authorization".into()),
            emb.auth_scheme.clone().unwrap_or_else(|| "Bearer".into()),
            emb.dimension as usize,
            emb.timeout_ms.unwrap_or(5000) as u64,
            http,
        ))
    })
}

fn build_store_factory(store_cfg: GenStore) -> driver::StoreFactory {
    Rc::new(move |http: Rc<HttpClient>| -> Rc<dyn VectorStore> {
        Rc::new(PdkPgvectorStore::new(store_cfg.clone(), http))
    })
}

// =====================================================================
// PDK-flavored pgvector store (PostgREST RPC)
// =====================================================================
//
// Every operation is `POST <base>/rpc/<function>` with a JSON body; see
// `rpc` for the request and response shapes.

struct PdkPgvectorStore {
    cfg: GenStore,
    http: Rc<HttpClient>,
}

impl PdkPgvectorStore {
    fn new(cfg: GenStore, http: Rc<HttpClient>) -> Self {
        Self { cfg, http }
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.cfg.timeout_ms.unwrap_or(5000).max(1) as u64)
    }

    /// An empty or whitespace-only apiKey is treated as unset so no empty
    /// `apikey` header is sent.
    fn api_key(&self) -> Option<&str> {
        self.cfg
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
    }

    /// POST `body` to the named function and return `(status, body bytes)`.
    /// A transport failure maps to `StoreError::Upstream { status: 0, .. }`.
    async fn call(&self, function: &str, body: serde_json::Value) -> Result<Vec<u8>, StoreError> {
        let path = rpc::rpc_path(self.cfg.base_url.uri().path(), function);
        let schema = self.cfg.schema.as_deref().unwrap_or(DEFAULT_SCHEMA);
        let owned = rpc::headers(self.api_key(), &self.cfg.jwt, schema);
        let headers: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let body_string = body.to_string();
        let resp = self
            .http
            .request(&self.cfg.base_url)
            .path(&path)
            .headers(headers)
            .body(body_string.as_bytes())
            .timeout(self.timeout())
            .post()
            .await
            .map_err(|e| StoreError::Upstream {
                status: 0,
                body: format!("{e:?}"),
            })?;
        rpc::check_status(resp.status_code() as u16, resp.body())?;
        Ok(resp.body().to_vec())
    }
}

#[async_trait(?Send)]
impl VectorStore for PdkPgvectorStore {
    async fn upsert(
        &self,
        key: &CacheKey,
        vector: &[f32],
        payload: &CachedPayload,
        ttl: Duration,
    ) -> Result<(), StoreError> {
        let body = rpc::upsert_body(key, vector, payload, ttl)?;
        self.call(rpc::FN_UPSERT, body).await?;
        Ok(())
    }

    async fn query_topk(
        &self,
        namespace: &str,
        model: &str,
        vector: &[f32],
        k: usize,
    ) -> Result<Vec<Match>, StoreError> {
        let body = rpc::match_body(namespace, model, vector, k);
        let bytes = self.call(rpc::FN_MATCH, body).await?;
        rpc::parse_match_rows(&bytes)
    }

    async fn get_exact(&self, key: &CacheKey) -> Result<Option<CachedPayload>, StoreError> {
        let bytes = self.call(rpc::FN_GET_EXACT, rpc::key_body(key)).await?;
        rpc::parse_exact_rows(&bytes)
    }

    async fn delete(&self, key: &CacheKey) -> Result<(), StoreError> {
        self.call(rpc::FN_DELETE, rpc::key_body(key)).await?;
        Ok(())
    }
}
