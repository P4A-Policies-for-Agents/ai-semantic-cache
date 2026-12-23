# AI Semantic Cache Policy Family

Cache LLM responses keyed by **semantic similarity of the prompt** rather than exact-string match, at the gateway boundary.

See [docs/architecture.md](./docs/architecture.md) for design and [docs/competitive_analysis.md](./docs/competitive_analysis.md) for positioning.

## Variants

| Variant | Embedder | Vector store | Exact-cache | Local dev | Status |
|---|---|---|---|---|---|
| [`ai-semantic-cache-policy-openai-pinecone`](./ai-semantic-cache-policy-openai-pinecone/) | OpenAI-compatible (`/v1/embeddings`) | Pinecone (serverless REST) | PDK shared KV (`DataStorageBuilder.remote`) | Pinecone Local emulator | MVP |
| [`ai-semantic-cache-policy-openai-qdrant`](./ai-semantic-cache-policy-openai-qdrant/) | OpenAI-compatible | Qdrant (OSS or Cloud) | PDK shared KV | Qdrant OSS in Docker | shipped |
| [`ai-semantic-cache-policy-openai-azure-ai-search`](./ai-semantic-cache-policy-openai-azure-ai-search/) | OpenAI-compatible | Azure AI Search | PDK shared KV | MockServer (no local emulator from Azure) | shipped |
| [`ai-semantic-cache-policy-openai-pgvector`](./ai-semantic-cache-policy-openai-pgvector/) | OpenAI-compatible | Postgres + pgvector (>= 0.8.0) via PostgREST (Supabase or self-hosted) | PDK shared KV | Postgres + PostgREST in Docker | new |

All four variants are at version **1.1.0** and include the optional **cache gate** (`cacheGate`): an LLM judge that decides whether a response may be written to the cache. It is off unless `cacheGate` is configured. See [docs/architecture.md](./docs/architecture.md) section 4.1 and each variant's `docs/how_to.md`.

## Prerequisites

- **Docker** for the integration tests. The default test run (`make test` /
  `make test-ci`) uses a mock backend only, so it works on Docker Desktop and
  on plain Linux Docker (CI).
- **Docker Desktop** (mac/Windows), only for the real-database tests of the
  Pinecone and Qdrant variants (`pinecone_local.rs`, `qdrant_local.rs`). They
  run a host-side vector-DB container (`pinecone-local` / `qdrant`) and rely
  on Docker Desktop's auto-resolved `host.docker.internal` for the gateway
  container to reach it. Plain Linux Docker is **not supported** for these
  because `pdk-test` does not expose a way to add
  `--add-host=host.docker.internal:host-gateway` to the gateway container.
  They are `#[ignore]`d, so they do not run by default. Run them locally with
  `cargo test --test pinecone_local -- --ignored --nocapture --test-threads=1`
  (or `--test qdrant_local`), with `POLICY_REF_NAME` set as the Makefile does.
- **Docker Desktop**, for the pgvector variant's real-database test.
  `tests/pgvector_local.rs` runs the policy against a real pgvector Postgres
  behind a real PostgREST and has the same Docker Desktop limitation (and the
  same `#[ignore]`) as the tests above. Run it from
  `ai-semantic-cache-policy-openai-pgvector/implementation` with
  `RUSTUP_TOOLCHAIN=1.97.0` and `POLICY_REF_NAME` exported; the exact commands
  are in the variant README's Tests section. **`psql`** is needed only for
  `make test-sql` (the SQL contract tests, run in the variant directory), not
  for `pgvector_local`.
- `cargo-anypoint` 1.8.0 (installed via `make setup`).
- `anypoint-cli-v4` for `make test` (installs the wasm into
  `policies_config/` so the gateway can load it).

## Build

Always go through `make` — the Makefile fans out to each `definition/` and `implementation/` sub-Makefile, the standard layout for split-model PDK policies.

```sh
cd policies/llm/ai-semantic-cache
make setup                  # one-time: install cargo-anypoint
make build                  # build all definitions + implementations (wasm)
make test                   # core unit tests + implementation integration tests
make implementations-build  # only the wasm artifacts
make definitions-build      # only the policy definitions
make help                   # list all targets
```
