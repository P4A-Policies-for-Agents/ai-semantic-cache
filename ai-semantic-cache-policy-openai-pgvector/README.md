# `ai-semantic-cache-policy-openai-pgvector`

pgvector variant of the AI Semantic Cache policy family. Caches LLM responses keyed by **semantic similarity of the prompt** at the gateway boundary, using:

- An **OpenAI-compatible embedder** (`POST <baseUrl>/embeddings`).
- **Postgres with pgvector >= 0.8.0**, reached through **PostgREST** (Supabase or self-hosted), as the semantic similarity store. The SQL setup installs four functions, `semantic_cache_match_v1`, `semantic_cache_upsert_v1`, `semantic_cache_get_exact_v1` and `semantic_cache_delete_v1`, with `POST <vectordb.baseUrl>/rpc/<function>`. At runtime the policy calls `match` and `upsert`; `get_exact` and `delete` implement the store interface and are not on the request path. It needs no direct database connection and no table privileges.
- **PDK shared KV** (`DataStorageBuilder.remote(...)`) for the byte-identical-prompt **exact-cache fast path**.

Operator runbook: [`docs/how_to.md`](./docs/how_to.md). Start there: the database must be set up, and a gateway JWT minted, before the policy works.

## Configuration reference

Required fields are marked **R**. Names are those in `definition/gcl.yaml`.

| Field | Type | Default | Notes |
|---|---|---|---|
| `namespace` **R** | string | none | Logical partition, stored with each row. |
| `embedder.baseUrl` **R** | string (url) | `https://api.openai.com/v1` | The policy appends `/embeddings`. |
| `embedder.model` **R** | string | `text-embedding-3-small` | |
| `embedder.apiKey` | string (secret) | none | Optional for unauthenticated self-hosted servers. |
| `embedder.authHeader` | string | `Authorization` | |
| `embedder.authScheme` | string | `Bearer` | |
| `embedder.dimension` **R** | integer | none | Must equal the `--dimension` the SQL was rendered with. |
| `embedder.timeoutMs` | integer | `5000` | |
| `vectordb.baseUrl` **R** | string (url) | none | PostgREST base URL. Must not end in `/rpc`, `/rpc/<function>` or `/semantic_cache_entries`. |
| `vectordb.schema` | string | `public` | Sent as `Accept-Profile` / `Content-Profile` when not `public`. |
| `vectordb.apiKey` | string (secret) | none | Sent as the `apikey` header. Optional (Supabase needs it). |
| `vectordb.jwt` **R** | string (secret) | none | `Authorization: Bearer <jwt>`; `role` claim must be `semantic_cache_gateway`. |
| `vectordb.timeoutMs` | integer | `5000` | Per PostgREST call. |
| `similarityThreshold` | number | `0.92` | Score is `1 - cosine distance`. `1.01` disables semantic hits. |
| `ttlSeconds` | integer | `3600` | Unlike the other variants, also enforced in SQL on the database clock (rows are never served past expiry). Expired rows still need purging. |
| `exactCaching` | boolean | `true` | |
| `bypassOnStream` | boolean | `true` | |
| `promptExtractor` | enum | `openai` | `openai`, `anthropic`, `cohere`, `mistral`, `bedrock`, `vertex`. |
| `cacheResponseStatusCodes` | array<int> | `[200]` | |
| `failureMode` | enum | `fail_open` | `fail_closed` returns 503 on a cache-infrastructure error. |
| `cacheGate` | object | omitted | Optional LLM-judged cache-write gate, same as the other variants. |

## Response headers

Same as the other variants: `X-Cache` (`miss`, `hit-exact`, `hit-semantic`, `bypass-stream`, `bypass-error`), `X-Cache-Score` on semantic hits, `X-Cache-Namespace`, `X-Cache-Key`. See the [Qdrant variant README](../ai-semantic-cache-policy-openai-qdrant/README.md#response-headers).

## Troubleshooting

See [`docs/how_to.md`](./docs/how_to.md#6-troubleshooting). Any non-2xx PostgREST response, including 404, is an error (`bypass-error` under `fail_open`), never a miss.

## Tests

| Command | Where | What |
|---|---|---|
| `make test-sql` | variant root | SQL contract tests for `sql/setup.sql` and `sql/teardown.sql` against a throwaway pgvector container. Needs `docker` and `psql`. Override the image with `PGVECTOR_IMAGE`. |
| `make test-ci` | `implementation/` | Builds the wasm, then runs the integration tests that use mock backends (`tests/pgvector_mock.rs`, `tests/cache_gate.rs`) and the unit tests. Needs Docker. Runs on Linux CI. |
| `make test` | `implementation/` | Same, but installs the policy with `anypoint-cli-v4`. |
| local tests (see below) | `implementation/` | `tests/pgvector_local.rs`: the policy against a real pgvector and a real PostgREST. |

The local tests are `#[ignore]`d, need Docker Desktop (the gateway container reaches the host-side PostgREST through `host.docker.internal`), and run with:

```sh
cd implementation
make test-ci   # builds the wasm and copies it into policies_config/ (the local tests load it from there)
export RUSTUP_TOOLCHAIN=1.97.0
export POLICY_REF_NAME=$(cargo anypoint get-policy-implementation-name)
cargo test --test pgvector_local -- --ignored --nocapture --test-threads=1
```

`RUSTUP_TOOLCHAIN=1.97.0` is needed for PDK 1.11. The tests start their own containers on fixed host ports `3000` (PostgREST) and `55432` (Postgres). **Port 3000 is also used by the playground's PostgREST**, so stop the playground before running them (and the reverse).

## Local trial

[`implementation/playground/README.md`](./implementation/playground/README.md) describes a Docker stack with the gateway, MockServer standing in for the embedder and the LLM, and a real pgvector Postgres plus PostgREST. Only the embedder and the LLM are mocked.

## Compatibility

| | |
|---|---|
| Min Flex Gateway version | `1.11.0` |
| pgvector | `>= 0.8.0` |
| Wasm target | `wasm32-wasip1` |
| Store API surface | PostgREST `POST /rpc/<function>` |

## License

Apache 2.0. See [`../LICENSE`](../LICENSE).
