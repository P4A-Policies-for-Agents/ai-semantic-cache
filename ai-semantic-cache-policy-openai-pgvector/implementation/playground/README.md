# Playground: `ai-semantic-cache-policy-openai-pgvector`

Local Docker stack to exercise the pgvector variant end to end:

- **local-flex**: Omni Replica (`mulesoft/flex-gateway:1.11.0`) on `:8185`
- **mock-service**: MockServer standing in for an OpenAI-compatible
  embeddings endpoint and an upstream LLM, on `:8080`
- **postgres**: Postgres with pgvector, schema installed from `../../sql/setup.sql`
  by `init-pgvector.sh` (dimension 3 by default)
- **postgrest**: PostgREST on `:3000`, anonymous role `pgrst_anon` with no grants

The vector store is real; only the embedder and the LLM are mocked.

## Run

```sh
cp config/api.example.yaml config/api.yaml   # then edit the placeholders
make run
```

The JWT for `vectordb.jwt` is HS256 with the claim `role=semantic_cache_gateway`,
signed with the compose file's `PGRST_JWT_SECRET`:

```sh
b64() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
h=$(printf '{"alg":"HS256","typ":"JWT"}' | b64)
c=$(printf '{"role":"semantic_cache_gateway"}' | b64)
s=$(printf '%s' "$h.$c" | openssl dgst -sha256 -hmac 'local-playground-secret-0123456789abcdef' -binary | b64)
echo "$h.$c.$s"
```

## Tests against this stack

`tests/pgvector_local.rs` starts its own containers (fixed names, host ports
`3000` and `55432`) and does not use this compose file. Stop this stack first if
it is running, because both bind port 3000.
