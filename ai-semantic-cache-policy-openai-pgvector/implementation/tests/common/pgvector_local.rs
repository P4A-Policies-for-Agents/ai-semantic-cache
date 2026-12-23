// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 Salesforce, Inc.
//
// Harness for a real pgvector Postgres + PostgREST stack used by the
// `#[ignore]`d integration tests.
//
// `pdk-test` does not let third-party crates implement its `Config` trait, so
// both containers are started with `docker run`. From inside the pdk-test
// network the gateway reaches PostgREST through `host.docker.internal`, which
// Docker Desktop (mac/Windows) provides; plain Linux Docker would need
// `--add-host=host.docker.internal:host-gateway`, which `pdk-test` does not
// expose. These tests are therefore local-only, like the Qdrant ones.
//
// Roles: `semantic_cache_gateway` (the policy's role, granted by setup.sql),
// `pgrst_anon` (PostgREST's anonymous role, no grants at all) and
// `authenticator` (the login role PostgREST connects as; it may switch to
// either of the two).

use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::Write;
use std::process::{Command, Stdio};

const PG_IMAGE: &str = "pgvector/pgvector:0.8.1-pg17";
const REST_IMAGE: &str = "postgrest/postgrest:v12.2.12";
const PG_NAME: &str = "ai-semantic-cache-pgv-db";
const REST_NAME: &str = "ai-semantic-cache-pgv-rest";
const PG_HOST_PORT: u16 = 55432;
const REST_HOST_PORT: u16 = 3000;
const AUTH_PASSWORD: &str = "authenticator-local-test-only";
/// HS256 secret for the local PostgREST; at least 32 characters.
const JWT_SECRET: &str = "local-test-only-secret-0123456789abcdef";

/// The column dimension the schema is rendered with.
pub const DIMENSION: u32 = 3;

/// Reachable from inside the pdk-test docker network.
pub const BASE_URL_FOR_FLEX: &str = "http://host.docker.internal:3000";
/// Reachable from the host (cargo-test process).
pub const BASE_URL_FOR_HOST: &str = "http://localhost:3000";

pub struct PgvectorLocal;

impl PgvectorLocal {
    /// Start Postgres + pgvector, install the schema, then start PostgREST.
    /// The containers are removed on drop.
    pub async fn start() -> anyhow::Result<Self> {
        remove_containers();
        // From here on `Drop` cleans up, including after a failed start.
        let this = Self;

        run_docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            PG_NAME,
            "-e",
            "POSTGRES_PASSWORD=postgres",
            "-p",
            &format!("{PG_HOST_PORT}:5432"),
            PG_IMAGE,
        ])?;
        wait_postgres().await?;

        psql(&format!(
            "create role semantic_cache_gateway nologin;
             create role pgrst_anon nologin;
             create role authenticator login noinherit password '{AUTH_PASSWORD}';
             grant semantic_cache_gateway, pgrst_anon to authenticator;
             create extension vector with schema public;"
        ))?;
        psql(&render_setup_sql()?)?;

        run_docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            REST_NAME,
            "-p",
            &format!("{REST_HOST_PORT}:3000"),
            "-e",
            &format!(
                "PGRST_DB_URI=postgres://authenticator:{AUTH_PASSWORD}@host.docker.internal:{PG_HOST_PORT}/postgres"
            ),
            "-e",
            "PGRST_DB_SCHEMAS=public",
            "-e",
            "PGRST_DB_ANON_ROLE=pgrst_anon",
            "-e",
            &format!("PGRST_JWT_SECRET={JWT_SECRET}"),
            REST_IMAGE,
        ])?;
        wait_postgrest(&this.jwt()).await?;
        Ok(this)
    }

    /// A JWT PostgREST accepts, switching to `semantic_cache_gateway`.
    pub fn jwt(&self) -> String {
        self.jwt_for_role("semantic_cache_gateway")
    }

    /// An HS256 JWT signed with the local secret, claiming `role`.
    pub fn jwt_for_role(&self, role: &str) -> String {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = b64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let claims = b64.encode(format!(r#"{{"role":"{role}"}}"#));
        let signing_input = format!("{header}.{claims}");
        let mut mac = Hmac::<Sha256>::new_from_slice(JWT_SECRET.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(signing_input.as_bytes());
        let sig = b64.encode(mac.finalize().into_bytes());
        format!("{signing_input}.{sig}")
    }

    /// Number of rows in the cache table, read as the database owner.
    pub fn row_count(&self) -> anyhow::Result<usize> {
        let out = Command::new("docker")
            .args([
                "exec",
                PG_NAME,
                "psql",
                "-U",
                "postgres",
                "-tA",
                "-c",
                "select count(*) from public.semantic_cache_entries",
            ])
            .output()?;
        if !out.status.success() {
            anyhow::bail!("row_count: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse()?)
    }

    /// Rows whose `expires_at` is already in the past.
    pub fn expired_row_count(&self) -> anyhow::Result<usize> {
        let out = Command::new("docker")
            .args([
                "exec",
                PG_NAME,
                "psql",
                "-U",
                "postgres",
                "-tA",
                "-c",
                "select count(*) from public.semantic_cache_entries where expires_at <= now()",
            ])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "expired_row_count: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse()?)
    }

    /// Call `semantic_cache_match_v1` from the host with `token`; returns the
    /// HTTP status and body.
    pub async fn match_rpc(&self, token: &str, embedding: &str) -> anyhow::Result<(u16, String)> {
        let resp = reqwest::Client::new()
            .post(format!("{BASE_URL_FOR_HOST}/rpc/semantic_cache_match_v1"))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "p_namespace": "probe", "p_model": "probe",
                "p_embedding": embedding, "p_k": 1
            }))
            .send()
            .await?;
        Ok((resp.status().as_u16(), resp.text().await?))
    }
}

/// Reclaim both containers when the fixture goes out of scope, including on
/// panic.
impl Drop for PgvectorLocal {
    fn drop(&mut self) {
        remove_containers();
    }
}

/// Remove only the two containers this harness names.
fn remove_containers() {
    for name in [REST_NAME, PG_NAME] {
        let _ = Command::new("docker").args(["rm", "-f", name]).output();
    }
}

fn run_docker(args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("docker").args(args).output()?;
    if !out.status.success() {
        anyhow::bail!(
            "docker {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// `sql/render.sh` output for the test schema (`public`, dimension 3).
fn render_setup_sql() -> anyhow::Result<String> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../sql/render.sh");
    let out = Command::new("bash")
        .args([
            script,
            "--schema",
            "public",
            "--ext-schema",
            "public",
            "--dimension",
            &DIMENSION.to_string(),
        ])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("render.sh failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// Run a SQL script as the `postgres` superuser, stopping at the first error.
fn psql(sql: &str) -> anyhow::Result<()> {
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            PG_NAME,
            "psql",
            "-U",
            "postgres",
            "-v",
            "ON_ERROR_STOP=1",
            "-q",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(sql.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        anyhow::bail!("psql failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

/// The image's init phase listens on the Unix socket only, so poll over TCP.
async fn wait_postgres() -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        let ready = Command::new("docker")
            .args([
                "exec",
                PG_NAME,
                "psql",
                "-U",
                "postgres",
                "-h",
                "127.0.0.1",
                "-tA",
                "-c",
                "select 1",
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ready {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("Postgres not ready after 60s")
}

/// Block until PostgREST has loaded its schema cache and serves the match
/// function to the gateway role (a 503 means it is up but not ready). Waiting
/// for a real 200 keeps the failure-path tests honest: a `bypass-error` must
/// come from the condition under test, not from a half-started PostgREST.
async fn wait_postgrest(token: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let url = format!("{BASE_URL_FOR_HOST}/rpc/semantic_cache_match_v1");
    let body = serde_json::json!({
        "p_namespace": "ready", "p_model": "ready",
        "p_embedding": "[0.1,0.2,0.3]", "p_k": 1
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if let Ok(r) = client
            .post(&url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
        {
            if r.status().is_success() {
                return Ok(());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    anyhow::bail!("PostgREST at {BASE_URL_FOR_HOST} not ready after 30s")
}
