# How to deploy `ai-semantic-cache-policy-openai-pgvector`

End-to-end operator runbook for the pgvector variant of the AI Semantic Cache policy. The vector store is a Postgres table with the [pgvector](https://github.com/pgvector/pgvector) extension. The policy never connects to Postgres directly: it calls four SQL functions over HTTP through [PostgREST](https://postgrest.org) (`POST <vectordb.baseUrl>/rpc/<function>`). That works with a Supabase project or a self-hosted Postgres plus PostgREST.

## 1. Prerequisites

| Item | Required | Notes |
|---|---|---|
| **Postgres with pgvector >= 0.8.0** | yes | 0.8.0 added HNSW iterative scans, which the match function relies on. The playground and the SQL tests use `pgvector/pgvector:0.8.1-pg17`. |
| **PostgREST** | yes | Supabase includes it (base URL `https://<project>.supabase.co/rest/v1`). Self-hosted: run PostgREST in front of the database. |
| **A database role to run the setup script** | yes | One role that will own the table and the functions (see the single-owner rule below). |
| **OpenAI (or OpenAI-compatible) embeddings endpoint** | yes | The policy calls `POST <embedder.baseUrl>/embeddings`. |
| **Anypoint Exchange + API Manager** | yes | The policy is attached to an API instance in API Manager. |
| **`bash`, `perl`, `psql`** | yes | `sql/render.sh` needs bash and perl; you apply the rendered SQL with `psql` or, on Supabase, the SQL editor (not verified here). |
| **Docker Desktop** | optional | Only for the local playground and the local tests. |

## 2. One-time database setup (REQUIRED)

All SQL lives in `sql/` of the variant. `sql/setup.sql` is a template with three placeholders (`SCHEMA`, `EXT_SCHEMA`, `DIMENSION`) and must not be run as is. Render it first with `sql/render.sh`.

### 2.1 Create the gateway role

```sql
create role semantic_cache_gateway nologin;
```

This must exist before the setup script runs (its last section grants to it). If you use a different role name, replace every `semantic_cache_gateway` in the rendered SQL, and use the same name in the JWT `role` claim (section 3).

PostgREST connects as an authenticator role and switches to the role named in the JWT. That authenticator role must be allowed to switch to the gateway role:

```sql
grant semantic_cache_gateway to authenticator;   -- use your PostgREST authenticator role name
```

The local playground does exactly this in `implementation/playground/init-pgvector.sh`. For Supabase, confirm the authenticator role name for your project; this step is not covered by the Supabase documentation pages checked for this guide (see section 3.4).

### 2.2 Render and apply the script

`render.sh` options: `--schema` (schema for the table and functions), `--ext-schema` (schema where pgvector is installed), `--dimension` (embedding size), and optional `--file setup.sql|teardown.sql`. Identifiers must match `^[a-z_][a-z0-9_]*$`; the dimension must be a positive integer.

```sh
# Supabase: pgvector lives in the `extensions` schema
sql/render.sh --schema public --ext-schema extensions --dimension 1536 > setup.rendered.sql

# Self-hosted Postgres: pgvector in `public`
sql/render.sh --schema public --ext-schema public --dimension 1536 > setup.rendered.sql
```

Apply `setup.rendered.sql` as ONE role, with `psql -v ON_ERROR_STOP=1 -f setup.rendered.sql` or in the Supabase SQL editor (not verified here). The script runs in a single transaction, creates the vector extension if missing (`create extension if not exists vector with schema <ext-schema>`), and is idempotent: re-running it keeps existing rows. `sql/teardown.sql` (rendered the same way with `--file teardown.sql`) removes what setup creates.

`--dimension` must equal `embedder.dimension` in the policy config (section 4). The table column is `vector(<dimension>)`.

### 2.3 The single-owner rule

Run the whole script as one role. That role then owns the table and the four `SECURITY DEFINER` functions. If the table and the functions end up with different owners, calls fail, usually loudly with `permission denied for table semantic_cache_entries`. If the function owner holds table privileges without owning the table, row level security (which has no policies) filters every row instead, and every call becomes a silent cache miss. Do not re-assign ownership of only some of the objects.

### 2.4 What the script creates, and the grants

- Table `<schema>.semantic_cache_entries` with primary key `(namespace, model, prompt_sha)`, row level security enabled and no policies, and no grants to anyone. The script revokes all table privileges from `public`, and from the Supabase roles `anon`, `authenticated` and `service_role` when they exist.
- An HNSW index (`vector_cosine_ops`) on `embedding` and a btree index on `expires_at`.
- Four functions: `semantic_cache_match_v1`, `semantic_cache_upsert_v1`, `semantic_cache_get_exact_v1`, `semantic_cache_delete_v1`. All are `SECURITY DEFINER` with a pinned `search_path`. Execute is revoked from `public` (and from `anon` / `authenticated` when present).
- Grants to `semantic_cache_gateway`, and nothing else: `USAGE` on `<schema>`, `USAGE` on `<ext-schema>`, and `EXECUTE` on the four functions. The gateway role has no table privileges. `USAGE` on the pgvector schema is required because PostgREST decodes the JSON body into `vector` arguments as the calling role; without it every call fails with `permission denied for schema <ext schema>`.

### 2.5 Expose the schema in PostgREST

PostgREST only serves the `/rpc/<function>` endpoints of schemas it is configured to expose.

- **Self-hosted:** the schema must be listed in `db-schemas` (environment variable `PGRST_DB_SCHEMAS`; the playground sets it to `public`). Reload the PostgREST schema cache after running the script.
- **Supabase:** the schema must be among the project's exposed API schemas (Data API settings in the dashboard). Whether `public` is exposed by default depends on the project; check it. The exact dashboard path was not re-verified for this guide.
- **Schema other than `public`:** set `vectordb.schema` in the policy. The policy then sends the `Accept-Profile` and `Content-Profile` headers with that schema name (it sends neither when the schema is `public`).

Check from any shell, with a gateway-role JWT (section 3):

```sh
curl -sS -X POST "$POSTGREST_URL/rpc/semantic_cache_get_exact_v1" \
  -H "Authorization: Bearer $JWT" -H "apikey: $API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"p_namespace":"x","p_model":"x","p_prompt_sha":"x"}'
# expect: 200 and []
```

Omit `apikey` for a self-hosted PostgREST without a gateway key; add `Accept-Profile: <schema>` and `Content-Profile: <schema>` for a non-`public` schema.

### 2.6 Purge expired rows (REQUIRED on a schedule)

The policy never deletes expired rows; the match and exact-lookup functions only ignore them. Purge as the owner role:

```sql
delete from public.semantic_cache_entries where expires_at <= now();
```

Example with `pg_cron` (pg_cron behaviour, not re-verified here: the job runs as the role that schedules it, so schedule it as the owner):

```sql
select cron.schedule(
  'semantic-cache-purge',
  '*/15 * * * *',
  $$delete from public.semantic_cache_entries where expires_at <= now()$$
);
```

Use your schema name in place of `public`. On Supabase, `pg_cron` is an extension you enable for the project; not re-verified for this guide.

This matters for correctness, not only disk space. The match function uses an iterative HNSW scan that stops after `hnsw.max_scan_tuples` index tuples (pgvector default 20,000 per its README). If a namespace holds more than that many expired rows that are closer to a query than its live rows, the scan can stop before it reaches a live row and the lookup misses. Purging keeps expired rows out of the way. If you cannot purge often, you can raise `hnsw.max_scan_tuples`, at the cost of slower worst-case lookups; the setup script does not set it.

### 2.7 HNSW index and `ef_search`

- The index is created with pgvector defaults. The match function sets `hnsw.iterative_scan = strict_order` for its own transaction, so results stay in distance order and the scan continues until `p_k` rows pass the namespace, model and expiry filter.
- `hnsw.ef_search` is not set by the script, so the pgvector default applies (`hnsw.ef_search` is 40 by default per the [pgvector README](https://github.com/pgvector/pgvector#readme), fetched 2026-12-23). Because the scan is iterative, a low value does not cause misses from filtering alone, but a larger value can improve recall of the nearest row on big tables at some latency cost. If you want to change it, set it on the function (for example `alter function <schema>.semantic_cache_match_v1(text, text, <ext-schema>.vector, int) set hnsw.ef_search = 100;`). This tuning is optional and was not benchmarked here.
- **Dimension limit:** a pgvector HNSW index on the `vector` type supports at most 2000 dimensions ("`vector` - up to 2,000 dimensions" in the [pgvector README](https://github.com/pgvector/pgvector#readme), fetched 2026-12-23). A dimension above 2000 (for example the native 3072 of `text-embedding-3-large`) makes the index creation, and so the setup script, fail. Use a model or a truncated size of 2000 or less (OpenAI's `text-embedding-3-*` models accept a `dimensions` parameter, which the policy sends from `embedder.dimension`).
- **Partial-index tip (optional, untested here):** if the table is very large and almost all traffic uses one namespace, a partial HNSW index (`... where namespace = '<value>'`) can be smaller and faster in pgvector. The match function takes the namespace as a function parameter, and a plpgsql plan may not use a partial index whose predicate is a literal; check with `EXPLAIN` before relying on it. The expiry condition cannot be part of the predicate (`now()` is not immutable).

## 3. The gateway JWT

The policy sends `Authorization: Bearer <vectordb.jwt>` on every call. `vectordb.jwt` is required, so the policy never runs as the PostgREST anonymous role. The token's `role` claim must be `semantic_cache_gateway` (or your role name). The token is a static config value: the policy does not mint or refresh tokens.

The facts in this section come from the Supabase documentation pages listed in section 3.4, fetched on 2026-12-23. Anything marked "not stated" or "not verified" is not covered by those pages.

### 3.1 Self-hosted PostgREST

Sign an HS256 token with the `role` claim using PostgREST's `jwt-secret` (`PGRST_JWT_SECRET`, at least 32 characters). The playground README (`implementation/playground/README.md`) has a copy-paste `openssl` recipe. Add an `exp` claim for a bounded lifetime, or omit it for a token that does not expire (PostgREST/JWT behaviour, not re-verified here: tokens without `exp` are accepted). A token that never expires is a long-lived credential: keep the secret and the token in a secret store, and rotate by changing the secret.

### 3.2 Supabase

What the Supabase docs state:

- The JWT `role` claim is the Postgres role used when applying row level security.
- A token minted outside Supabase Auth is sent in the `Authorization: Bearer` header. It does not replace the separate `apikey` header, which still needs a publishable or secret key (or a legacy key). That is why the policy has both `vectordb.jwt` and `vectordb.apiKey`; set both on Supabase.
- **Projects still on the legacy JWT secret:** the legacy secret can be extracted, so you can sign your own HS256 token with it. The docs label the legacy secret "No longer recommended" and "available for backward compatibility", and say it also signs the `anon` and `service_role` keys and all user tokens; so a leak of it would be serious (our inference from that statement). Prefer the asymmetric path below.
- **Projects on Supabase-held asymmetric signing keys:** the docs state that extracting the private key from Supabase is not possible, so a token for a custom role cannot be signed with a Supabase-generated key. To mint your own tokens you must import your own signing key (for example one generated with `supabase gen signing-key --algorithm ES256`), add it as a standby key, then use "Rotate key" to activate it.

  > **Warning: activating an imported key affects all of the project's Auth.** Per the docs, rotation makes the imported key the one Supabase Auth uses to sign new JWTs ("Rotating the keys immediately causes the Auth server to issue new JWT access tokens for signed in users signed with the new key"). Old tokens stay valid until their key is revoked and no users are signed out. The docs do not state this per session, so the exact scope is our reading of the rotation statements. In practice you, not Supabase, then hold the private key for the project's Auth signing, so protect it accordingly. Revoke a previously used key only after all regularly valid JWTs it signed have expired, as the docs say. The docs describe key revocation as taking effect instantly for Supabase products, but that does not make revoking a key a safe routine step here: it distrusts every token that key signed, including users' sessions.

   The minted JWT's `kid` header must match the key id used at import, and the payload needs `role` and `exp` (`sub` optional). The docs mention a `supabase gen bearer-jwt` CLI command for generating such tokens; check its options for setting a custom `role` before relying on it (not verified here).
- `exp`: the docs say "`exp` must be set to a timestamp in the future (seconds since 1970) when this token expires" and "Prefer shorter-lived tokens." This policy holds a static token, so a long lifetime is a deliberate trade-off against that advice: a short-lived token expires and, under `fail_open`, silently turns the cache off (see the warning in 3.3). If you accept a long lifetime, keep it as short as your rotation process allows, record the expiry date in your rotation calendar, and alert on `bypass-error`.

**Custom role:** the signing-keys page says "`role` must be set to an existing Postgres role in your database, such as `anon`, `authenticated`, or `service_role`", so a custom role you created (`semantic_cache_gateway`) is consistent with the docs. Not verified for this guide: that a project accepts it end to end, and what grant the authenticator role needs for that. Test with the curl check in section 2.5 before submitting the policy.

**Self-hosted alternative:** if a Supabase project cannot give you a long-lived custom-role token under your key policy, run Postgres plus PostgREST yourself (section 3.1), where the secret and the token are fully under your control.

### 3.3 Rotating the token, and expiry

1. Mint the new token (same role claim).
2. Update `vectordb.jwt` in the policy configuration in API Manager and wait for it to apply.
3. Only then revoke trust in the old token.

On Supabase the docs say revocation works on signing keys, not on individual tokens: "Any JWT signed by your old key will continue to be usable until your old signing key is manually revoked", and revoking a key revokes trust in every token it signed. So revoking one token on its own would require that token to be the only one signed by its own imported key (our inference from the docs, not a documented procedure; see the key-import warning in 3.2, which applies to every imported key). Do not treat revocation as an instant or risk-free step. The docs' rule is to revoke a previously used key once all regularly valid JWTs it signed have expired. Key state changes are throttled to roughly once every 5 minutes. Separately, the JWKS endpoint is cached for 10 minutes by the Supabase edge, and the docs say this cache is cleared every 20 minutes, so allow at least that long before relying on a key change. Self-hosted with a shared secret: rotating the secret invalidates every token signed with the old one at once, so update the policy configuration first.

> **Warning: a short `exp` silently turns the cache off.** When the token expires, PostgREST rejects every call (an auth error, typically HTTP 401). With `failureMode: fail_open` (the default), the policy treats this as a cache-infrastructure error: each request is forwarded upstream with `X-Cache: bypass-error` and nothing is cached. Clients see no failure. Alert on a sustained rate of `bypass-error`, and set the token expiry well after your next planned rotation. With `fail_closed`, every request returns 503 instead.

### 3.4 Sources and limits of this section

Fetched 2026-12-23:

- https://supabase.com/docs/guides/auth/jwts (role claim, `exp`, external tokens, JWKS caching and the 20 minute guidance)
- https://supabase.com/docs/guides/auth/signing-keys (key import, `kid`, `role` and `exp` in minted JWTs, revocation, legacy secret)
- https://supabase.com/docs/guides/api/securing-your-api (checked for exposed schemas and custom roles; it says little about either)

The Supabase docs were summarized through a fetch tool, not read verbatim end to end. Re-check them before relying on a detail that matters for your security posture.

## 4. Attach the policy in API Manager

Minimum configuration:

```yaml
namespace: "production"
embedder:
  baseUrl: "https://api.openai.com/v1"
  model: "text-embedding-3-small"
  apiKey: "<your-openai-api-key>"
  dimension: 1536               # MUST equal --dimension in section 2.2
vectordb:
  baseUrl: "https://<project>.supabase.co/rest/v1"   # or http://postgrest:3000
  schema: "public"              # the --schema from section 2.2
  apiKey: "<supabase-project-api-key>"               # Supabase only; omit for self-hosted without a gateway key
  jwt: "<gateway-jwt>"          # REQUIRED; role claim = semantic_cache_gateway
similarityThreshold: 0.92
```

`vectordb.baseUrl` must not end in `/rpc`, `/rpc/<function>` or `/semantic_cache_entries`; the policy rejects such a configuration at startup (the policy appends `/rpc/<function>` itself).

### 4.1 Configuration reference

| Field | Type | Default | Notes |
|---|---|---|---|
| `namespace` **R** | string | none | Logical partition; stored with each row. Different namespaces never share entries. |
| `embedder.baseUrl` **R** | string (url) | `https://api.openai.com/v1` | The policy appends `/embeddings`; the path must not already end in `/embeddings`. |
| `embedder.model` **R** | string | `text-embedding-3-small` | |
| `embedder.apiKey` | string (secret) | none | Optional. |
| `embedder.authHeader` | string | `Authorization` | |
| `embedder.authScheme` | string | `Bearer` | |
| `embedder.dimension` **R** | integer (min 1) | none | Must equal the `--dimension` the SQL was rendered with. |
| `embedder.timeoutMs` | integer | `5000` | |
| `vectordb.baseUrl` **R** | string (url) | none | PostgREST base URL. |
| `vectordb.schema` | string | `public` | Sent as `Accept-Profile` / `Content-Profile` when not `public`. An empty value is rejected. |
| `vectordb.apiKey` | string (secret) | none | Sent as the `apikey` header. Needed by Supabase; an empty value is treated as unset. |
| `vectordb.jwt` **R** | string (secret) | none | Sent as `Authorization: Bearer <jwt>`; `role` claim must be the gateway role. |
| `vectordb.timeoutMs` | integer (min 1) | `5000` | Applied to each PostgREST call. |
| `similarityThreshold` | number (0 to 1.5) | `0.92` | The score is `1 - cosine distance`. `1.01` disables semantic hits (exact-cache only). |
| `ttlSeconds` | integer (min 1) | `3600` | See the TTL note below. |
| `exactCaching` | boolean | `true` | Exact-match fast path: the shared platform KV is checked first, before any embedding call. The policy never calls `semantic_cache_get_exact_v1` at runtime, so an exact hit costs no database call. |
| `bypassOnStream` | boolean | `true` | |
| `promptExtractor` | enum | `openai` | `openai`, `anthropic`, `cohere`, `mistral`, `bedrock`, `vertex`. |
| `cacheResponseStatusCodes` | array of integer | `[200]` | |
| `failureMode` | enum | `fail_open` | `fail_open` or `fail_closed`. |
| `cacheGate` | object | omitted | Optional LLM-judged write gate; same fields and behavior as in the other variants (see the Qdrant variant's how-to, section 10). |

**R** = required (`namespace`, `embedder`, `vectordb`; inside them `embedder.baseUrl`, `embedder.model`, `embedder.dimension`, `vectordb.baseUrl`, `vectordb.jwt`).

**TTL differs from the other variants.** In the Pinecone, Qdrant and Azure AI Search variants `ttlSeconds` expires only the shared-KV exact-cache entries, and vector-store entries live until deleted. In this variant the database also enforces it: each row gets `expires_at = now() + ttlSeconds` using the **database clock**, and the match and exact-lookup functions never return a row past `expires_at`. The database clock governs expiry, so keep it correct. Expired rows are still not deleted until you purge them (section 2.6). Re-writing a prompt overwrites its row and resets its expiry.

## 5. Verify with a smoke test

See [`../../docs/playground-smoke-tests.md`](../../docs/playground-smoke-tests.md) for the full curl-by-curl walkthrough shared across variants. Look at the response headers: `X-Cache: miss` on the first call, `hit-exact` on an identical repeat, `hit-semantic` with `X-Cache-Score` on a close paraphrase. `bypass-error` means the cache infrastructure failed; check the table below.

To inspect the table as the owner:

```sql
select namespace, model, prompt_sha, written_at, expires_at from public.semantic_cache_entries order by written_at desc limit 20;
```

## 6. Troubleshooting

With `failureMode: fail_open` every failure below shows up as `X-Cache: bypass-error` and the request still succeeds upstream. Any non-2xx response from PostgREST, including 404, is an error, never a miss. The policy does not retry.

| Symptom | Likely cause | Fix |
|---|---|---|
| `store: upstream 404` on every call | The schema is not exposed in PostgREST, the function does not exist in that schema, or `vectordb.schema` does not match where the script was run. | Expose the schema (2.5), reload the PostgREST schema cache, check that the four `semantic_cache_*_v1` functions exist, check `vectordb.schema`. |
| `store: upstream 401` | JWT expired, signed with the wrong key or secret, or malformed. | Mint a new token and update `vectordb.jwt` (3.3). |
| `store: upstream 403`, or `permission denied for schema extensions` (or your ext schema) | The role lacks a grant, or the JWT `role` is not the gateway role. | Re-run the script as the owner; confirm `USAGE` on both schemas and `EXECUTE` on the functions; confirm the `role` claim and that the authenticator role may switch to it (2.1). |
| `permission denied for table semantic_cache_entries` | Table and functions have different owners. | Single-owner rule (2.3); re-create the objects as one role. |
| `store: upstream 400` with SQLSTATE `22000` (`embedding has N dimensions, table expects M` or `embedding is null`) | `embedder.dimension` and the rendered `--dimension` disagree, or the embedder returned a different size. | Make them equal. If the column size is wrong, run `teardown.sql` and re-render, or alter the column; existing rows are lost. |
| Constant `bypass-error`, no rows ever written | Any of the above on the write path, or a connection problem (`vectordb.baseUrl` unreachable, `timeoutMs` too low). | Run the curl check in 2.5; read the gateway log line for the exact upstream status and body. |
| Always `miss`, never a semantic hit, no errors | Threshold too high, `exactCaching` and unique prompts, or every row filtered (single-owner problem silently filters all rows). | Lower `similarityThreshold` to about 0.85 to debug; check that rows exist and `expires_at` is in the future; check table ownership. |
| Misses on a busy namespace even though a close entry exists | More than `hnsw.max_scan_tuples` expired rows ahead of the live ones. | Purge (2.6). |
| Setup script fails creating the HNSW index | `--dimension` above 2000. | Use 2000 or less (2.7). |
| Setup fails with `type "vector" does not exist` | `--ext-schema` does not match where pgvector is installed. | Supabase: `extensions` per the repo's setup notes (not re-verified against Supabase docs); self-hosted usually `public`. |
| `503` to the client | `failureMode: fail_closed` and the database or embedder failed. | Fix the cause or switch to `fail_open`. |

## 7. Cache invalidation

The policy has no clear-cache API. Options:

1. **Wait for `ttlSeconds`.** Both the exact-cache entries and the database rows stop being served at expiry; purge removes the rows.
2. **Delete rows** as the owner: `delete from public.semantic_cache_entries where namespace = 'production';`
3. **Change `namespace`** in the policy config, which gives a fresh partition in both layers.

## 8. Related docs

- Variant README and test commands: [`../README.md`](../README.md)
- Smoke tests (shared): [`../../docs/playground-smoke-tests.md`](../../docs/playground-smoke-tests.md)
- Family architecture: [`../../docs/architecture.md`](../../docs/architecture.md)
- Local playground stack: [`../implementation/playground/README.md`](../implementation/playground/README.md)
