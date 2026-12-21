# How to deploy `ai-semantic-cache-policy-openai-pinecone`

End-to-end operator runbook for the Pinecone variant of the AI Semantic Cache policy. Covers everything from provisioning the Pinecone index through observing cache hits.

## 1. Prerequisites

| Item | Required | Notes |
|---|---|---|
| **Pinecone serverless index** | yes | Create via Pinecone console or REST. Must be `metric: cosine` — the policy assumes cosine similarity. `dotproduct` and `euclidean` are incompatible with the default thresholds. |
| **Pinecone API key** | yes | Sent to Pinecone as the `Api-Key` header on every request. |
| **Per-index host URL** | yes | Returned by Pinecone when the index is created (e.g. `https://my-index-abc123.svc.aws-us-east-1.pinecone.io`). The policy uses this as `vectordb.indexHost`. |
| **OpenAI (or OpenAI-compatible) embeddings endpoint** | yes | The policy calls `POST /v1/embeddings`. Works with OpenAI, Azure OpenAI, vLLM, HF TEI, etc. |
| **Anypoint Exchange + API Manager** | yes | The policy publishes via `make publish` and is attached to an API instance in API Manager. |
| **`bash` + `curl`** | yes | For index creation. |
| **Docker Desktop** | optional | Only needed for the local playground (uses Pinecone Local emulator). |

## 2. One-time index setup (REQUIRED)

Pinecone auto-indexes vector metadata, so unlike Qdrant or Azure no separate "filter index" step is needed. You only need to create the index itself with the right dimension and metric.

```sh
export PINECONE_KEY="<your-pinecone-api-key>"

curl -sS -X POST https://api.pinecone.io/indexes \
  -H "Api-Key: $PINECONE_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "ai-semantic-cache",
    "dimension": 1536,
    "metric": "cosine",
    "spec": {"serverless": {"cloud": "aws", "region": "us-east-1"}}
  }' | jq .
```

Capture the returned `host` field — that is your `vectordb.indexHost`.

`dimension` MUST equal: (a) the embedder model output, (b) `embedder.dimension` in `api.yaml`. All three must agree. For the OpenAI `text-embedding-3-small` / `text-embedding-3-large` models, the policy sends a per-request `dimensions` field so you can target any value ≤ the model's native size (1536 for `-3-small`, 3072 for `-3-large`).

To delete and recreate (e.g. to change dimension):

```sh
curl -sS -X DELETE https://api.pinecone.io/indexes/ai-semantic-cache \
  -H "Api-Key: $PINECONE_KEY"
```

## 3. Publish the policy to Anypoint Exchange

```sh
cd policies/llm/ai-semantic-cache/ai-semantic-cache-policy-openai-pinecone/definition
make publish
cd ../implementation
make publish
```

`make publish` requires `anypoint-cli-v4` configured with credentials for the target Anypoint Platform org / business group.

## 4. Attach the policy in API Manager

In API Manager, attach `ai-semantic-cache-policy-openai-pinecone` to the API instance fronting your LLM provider. Minimum required configuration:

```yaml
namespace: "production"
embedder:
  baseUrl: "https://api.openai.com/v1"
  model: "text-embedding-3-small"
  apiKey: "<your-openai-api-key>"
  dimension: 1536              # MUST match step 2 dimension
vectordb:
  indexHost: "https://ai-semantic-cache-abc123.svc.aws-us-east-1.pinecone.io"
  apiKey: "<your-pinecone-api-key>"
similarityThreshold: 0.92
```

## 5. Verify with a smoke test

See [`../../docs/playground-smoke-tests.md`](../../docs/playground-smoke-tests.md) for the full curl-by-curl walkthrough (shared across all variants). Quick version:

```sh
export OPENAI_KEY="sk-proj-..."

curl -i https://<your-api-host>/v1/chat/completions \
  -H "Authorization: Bearer $OPENAI_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"gpt-4o-mini","messages":[{"role":"user","content":"What is the capital of France?"}]}'
```

Headers to inspect:
- `X-Cache: MISS` — first call, populates Pinecone + KV.
- `X-Cache: HIT-EXACT` — identical body, served from platform-KV.
- `X-Cache: HIT-SEMANTIC` + `X-Cache-Score: 0.…` — paraphrased prompt, cosine ≥ `similarityThreshold`.

## 6. Tune `similarityThreshold`

Pinecone returns **raw cosine similarity** in `[0, 1]`. Default `0.92` is a good starting point.

Workflow:
1. Send your real-traffic paraphrase patterns (or a synthetic eval set).
2. Read `X-Cache-Score` on hits.
3. Lower the threshold to capture more paraphrases; raise it to reduce false positives.

Set `similarityThreshold: 1.01` to **disable** semantic hits entirely (exact-cache only).

## 7. Inspect Pinecone state

```sh
HOST="https://ai-semantic-cache-abc123.svc.aws-us-east-1.pinecone.io"

# Index stats
curl -sS -X POST "$HOST/describe_index_stats" \
  -H "Api-Key: $PINECONE_KEY" -H 'Content-Type: application/json' -d '{}'

# Run a query directly
curl -sS -X POST "$HOST/query" \
  -H "Api-Key: $PINECONE_KEY" -H 'Content-Type: application/json' \
  -d '{
    "vector": [/* 1536 floats */],
    "topK": 3,
    "includeMetadata": true,
    "filter": {"namespace": {"$eq": "production"}, "model": {"$eq": "gpt-4o-mini"}}
  }'

# Delete by metadata filter (e.g. flush a namespace)
curl -sS -X POST "$HOST/vectors/delete" \
  -H "Api-Key: $PINECONE_KEY" -H 'Content-Type: application/json' \
  -d '{"filter": {"namespace": {"$eq": "production"}}}'
```

## 8. Troubleshooting

See the [variant README troubleshooting table](../README.md#troubleshooting) for the canonical list. The most common Pinecone-specific failures:

- `embedder: dimension mismatch: expected N, got M` — the OpenAI model returned a vector of native size M, but `embedder.dimension` is N. Either change `dimension` to M, or rely on per-request truncation by setting `model: text-embedding-3-small`/`-large` (the policy sends `dimensions: N` so OpenAI truncates).
- `store: upstream 401/403` — wrong/rotated `vectordb.apiKey`.
- `store: upstream 404` — `vectordb.indexHost` doesn't exist or doesn't match the live index. Re-create the index and update the host.
- `store: upstream 400 Vector dimension X does not match dimension Y` — the embedder is returning size X but the index was created at Y. Recreate the index at the right dimension.

## 9. Cache invalidation

The policy does not provide a built-in cache-clear API; operators have three options:

1. **Wait for `ttlSeconds`** — only the platform-KV exact-cache layer auto-expires. Pinecone vectors persist until deleted.
2. **Filter delete** — `POST /vectors/delete` with a metadata filter (see step 7).
3. **Drop the index** — `DELETE /indexes/<name>` then recreate. Also bounce the platform-KV namespace by changing `namespace` in `api.yaml` (the new value gets a fresh KV partition).

After upgrading the policy WASM across the body-base64 boundary, you must flush — pre-upgrade entries are unreadable and will surface as `bypass-error`.

## 10. Optional cache gate (LLM-judged cache writes)

By default every eligible upstream response is written to the cache. The optional `cacheGate` block adds an LLM judge that decides whether a response is safe to cache. Omit `cacheGate` entirely to keep the default behavior (writes unconditional, no extra call).

### 10.1 What the gate does

- The gate runs only in the response path, only when the request was a cache miss that would be forwarded upstream and the upstream status is in `cacheResponseStatusCodes`. It never runs on `hit-exact`, `hit-semantic`, `bypass-*`, or `skip-*` requests, and it adds no response header.
- It sends the extracted prompt and the upstream response to an OpenAI Decisions-style endpoint (`POST <baseUrl>/decisions`, `Authorization: Bearer <apiKey>` when `apiKey` is set) together with your questions, and gets back one probability per question.
- A single verdict gates BOTH writes (the platform-KV exact write and the vector-store write). A vetoed response is returned to the client unchanged and is simply not cached.
- A skipped write logs one `gate-skip` line (see the architecture doc, section 10.2). The line carries the question name and probability, or a fixed `judge-error` reason, and never the prompt, the response, or the API key.

> **Latency trade-off.** The judge is awaited before the cache writes, inside the response path. A cache-miss response therefore waits for the judge, up to `timeoutMs` (default 3000 ms) when the judge is slow or unreachable. Cache hits are unaffected. Lower `timeoutMs` if miss latency matters more than gate coverage.

> **Data sent to the judge.** The extracted prompt is sent in full (it is not truncated or capped). The upstream response is truncated to its first `maxResponseChars` characters (default 8000) before it is sent, never splitting a character. Do not enable the gate if sending prompts to the judge endpoint is not acceptable for your data.

### 10.2 Polarity rule

Every question is phrased as a risk. **Yes means do NOT cache.** A question vetoes the write when the judge's probability for it is greater than or equal to that question's `threshold` (inclusive; default 0.5). If any question vetoes, the response is not cached. If none does, it is cached.

> **Warning: do not invert a question.** A question such as "Is the answer deterministic?" has the wrong polarity. A deterministic answer would answer yes and would then be refused caching, which is the opposite of what you want. Write "Is the answer non-deterministic?" instead.

### 10.3 Default questions

When `questions` is omitted, these four are used, each with `threshold: 0.5`:

| Name | Instruction text |
|---|---|
| `time_sensitive` | Is the response time-sensitive, such that it may be stale or wrong if reused later (for example current events, prices, weather, dates, or live status)? |
| `contains_personal_data` | Does the prompt or the response contain personal data about a specific individual (for example names with contact details, account numbers, health or financial details)? |
| `is_refusal_or_error` | Is the response a refusal, an apology for being unable to help, or an error message rather than a real answer to the prompt? |
| `non_deterministic_or_creative` | Is the response non-deterministic or creative output (for example a story, a poem, brainstormed ideas, or a random choice) that a different reply would equally satisfy? |

If you set `questions`, it replaces the defaults entirely (it does not extend them). An empty list, a duplicate or empty `name`, a `threshold` outside [0, 1], or more than 400 questions fails policy configuration.

### 10.4 Configuration

| Field | Type | Default | Notes |
|---|---|---|---|
| `cacheGate.baseUrl` | string (service URL) | `https://api.openai.com/v1` | Required when `cacheGate` is present. `/decisions` is appended to its path, so the path must not itself end in `/decisions`; configuration is rejected if it does. |
| `cacheGate.apiKey` | string (sensitive) | none | Sent as a Bearer token. Optional. |
| `cacheGate.model` | string | `gpt-6-luna` | Judge model. |
| `cacheGate.timeoutMs` | integer | `3000` | Judge call timeout. Bounds the added miss-path latency. |
| `cacheGate.maxResponseChars` | integer (min 1) | `8000` | Upstream response is truncated to this many characters before it is sent. The prompt is not truncated. |
| `cacheGate.onGateError` | `skip_write` \| `write` | `skip_write` | What to do when the judge fails (see below). |
| `cacheGate.questions` | list | the four defaults | Each item: `name` (required), `instructions` (required), `threshold` (0 to 1, default 0.5). |

`onGateError` applies when the judge call times out, fails, returns a non-2xx status or invalid JSON, refuses to answer, omits an answer for one of your questions, returns a missing or non-numeric probability, or when the prompt cannot be extracted. `skip_write` (default) does not cache the response and logs `gate-skip`; `write` caches it anyway, with no gate-skip log.

### 10.5 Worked example: a custom question

Add a question that keeps responses mentioning your internal ticket IDs out of the cache, alongside the time-sensitivity default:

```yaml
cacheGate:
  baseUrl: "https://api.openai.com/v1"
  apiKey: "<your-judge-api-key>"
  timeoutMs: 2000
  onGateError: skip_write
  questions:
    - name: time_sensitive
      instructions: "Is the response time-sensitive, such that it may be stale or wrong if reused later (for example current events, prices, weather, dates, or live status)?"
      threshold: 0.5
    - name: mentions_internal_ticket
      instructions: "Does the prompt or the response mention an internal support ticket identifier such as TICKET-1234?"
      threshold: 0.3
```

Both questions are risks (yes = do not cache). `mentions_internal_ticket` uses a lower threshold of 0.3, so it vetoes more readily than the 0.5 default. Because `questions` replaces the defaults, list any default you still want.

## 11. Related docs

- Variant configuration reference: [`../README.md`](../README.md)
- Smoke tests / playground curl recipes (shared): [`../../docs/playground-smoke-tests.md`](../../docs/playground-smoke-tests.md)
- Family architecture: [`../../docs/architecture.md`](../../docs/architecture.md)
- Competitive positioning: [`../../docs/competitive_analysis.md`](../../docs/competitive_analysis.md)
- Local playground stack: [`../implementation/playground/README.md`](../implementation/playground/README.md)
