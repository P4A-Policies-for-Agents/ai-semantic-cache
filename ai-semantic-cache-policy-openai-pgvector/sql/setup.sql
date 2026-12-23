-- SPDX-License-Identifier: Apache-2.0
-- Copyright (c) 2026 Salesforce, Inc.
--
-- ai-semantic-cache-policy-openai-pgvector: database setup.
--
-- Do not run this file as is. Render it first, which replaces the three
-- install-time placeholders (table/function schema, pgvector schema, embedding
-- dimension):
--
--   sql/render.sh --schema public --ext-schema extensions --dimension 1536 > setup.rendered.sql
--
-- Requirements:
--   * pgvector 0.8.0 or later (HNSW iterative scan).
--   * Run the whole script as ONE role, which then owns the table and the
--     functions. If the table and the functions have different owners, the
--     SECURITY DEFINER functions fail: usually loudly, with "permission denied
--     for table semantic_cache_entries" (an ownership change moves the table
--     privileges to the new owner). If the function owner still holds table
--     privileges without owning the table, RLS (no policies) filters every row
--     instead and every call is a silent cache miss.
--   * The gateway role (semantic_cache_gateway) must exist before the last
--     section runs: create role semantic_cache_gateway nologin;
--
-- The script is idempotent: re-running it keeps existing rows. sql/teardown.sql
-- removes everything it creates.
--
-- Purge expired rows on a schedule (the policy never deletes them), as the
-- owner, for example with pg_cron:
--   delete from <schema>.semantic_cache_entries where expires_at <= now();
-- This matters for correctness, not only for space: the iterative HNSW scan in
-- match stops after hnsw.max_scan_tuples (default 20000) index tuples, so a
-- namespace with more than that many expired rows nearer to a query than its
-- live rows can still miss.

begin;

create extension if not exists vector with schema EXT_SCHEMA;

-- ---------------------------------------------------------------------------
-- Table
-- ---------------------------------------------------------------------------

create table if not exists SCHEMA.semantic_cache_entries (
  namespace   text        not null,
  model       text        not null,
  prompt_sha  text        not null,
  embedding   EXT_SCHEMA.vector(DIMENSION) not null,
  payload     jsonb       not null,
  written_at  timestamptz not null default now(),
  expires_at  timestamptz not null,
  primary key (namespace, model, prompt_sha)
);

alter table SCHEMA.semantic_cache_entries enable row level security;
-- No policies, and no grants: only the owner and the SECURITY DEFINER functions
-- (owned by the same role) reach the table. RLS is not FORCEd, so the owner
-- bypasses it.
revoke all on SCHEMA.semantic_cache_entries from public;
-- Supabase's default privileges grant ALL on new public tables to these roles;
-- RLS alone would leave TRUNCATE and the schema cache entry exposed. The roles
-- do not exist on plain Postgres, so each revoke is guarded.
do $$ declare r text; begin
  foreach r in array array['anon', 'authenticated', 'service_role'] loop
    if exists (select 1 from pg_roles where rolname = r) then
      execute format('revoke all on SCHEMA.semantic_cache_entries from %I', r);
    end if;
  end loop;
end $$;

create index if not exists semantic_cache_entries_embedding_hnsw
  on SCHEMA.semantic_cache_entries using hnsw (embedding EXT_SCHEMA.vector_cosine_ops);
create index if not exists semantic_cache_entries_expires_idx
  on SCHEMA.semantic_cache_entries (expires_at);

-- ---------------------------------------------------------------------------
-- Functions
--
-- All four are SECURITY DEFINER with a pinned search_path. The path is not ''
-- because the vector type and its operators must resolve; the table is still
-- schema-qualified everywhere and the operator is written
-- OPERATOR(<ext schema>.<=>), so the script works wherever pgvector lives.
-- ---------------------------------------------------------------------------

-- match: similarity search, excluding expired rows. score = 1 - cosine distance.
-- plpgsql so it can reject a NULL or wrong-sized embedding (argument typmods
-- are discarded, so an empty partition would otherwise return no rows and no
-- error; vector_dims(NULL) is NULL, so NULL needs its own check) and set
-- hnsw.iterative_scan, which keeps the HNSW scan going until p_k rows pass the
-- namespace/model/expiry filter. strict_order, not relaxed_order: relaxed_order
-- can return rows out of distance order (the planner trusts the index order,
-- so the ORDER BY does not re-sort), and with p_k = 1 the single row returned
-- might not be the nearest the scan found.
create or replace function SCHEMA.semantic_cache_match_v1(
  p_namespace text, p_model text, p_embedding EXT_SCHEMA.vector, p_k int
) returns table (namespace text, model text, prompt_sha text,
                 score double precision, payload jsonb)
language plpgsql stable security definer
set search_path = SCHEMA, EXT_SCHEMA
set hnsw.iterative_scan = strict_order as $$
begin
  if p_embedding is null then
    raise exception 'embedding is null' using errcode = '22000';
  end if;
  if EXT_SCHEMA.vector_dims(p_embedding) <> DIMENSION then
    raise exception 'embedding has % dimensions, table expects DIMENSION',
      EXT_SCHEMA.vector_dims(p_embedding) using errcode = '22000';
  end if;
  return query
    select e.namespace, e.model, e.prompt_sha,
           1 - (e.embedding OPERATOR(EXT_SCHEMA.<=>) p_embedding), e.payload
    from SCHEMA.semantic_cache_entries e
    where e.namespace = p_namespace
      and e.model = p_model
      and e.expires_at > now()
    order by e.embedding OPERATOR(EXT_SCHEMA.<=>) p_embedding
    limit p_k;
end $$;

-- upsert: insert or overwrite one entry; expiry is set on the database clock.
-- p_ttl_seconds is an int (the policy clamps to 2147483647); make_interval
-- takes it as double precision seconds, so the full int range fits without
-- overflow (about 68 years). plpgsql so a NULL embedding raises 22000, the
-- same error class as match, rather than a not-null violation. A wrong-sized
-- embedding raises through the column's typmod.
create or replace function SCHEMA.semantic_cache_upsert_v1(
  p_namespace text, p_model text, p_prompt_sha text,
  p_embedding EXT_SCHEMA.vector, p_payload jsonb, p_ttl_seconds int
) returns void
language plpgsql security definer set search_path = SCHEMA, EXT_SCHEMA as $$
begin
  if p_embedding is null then
    raise exception 'embedding is null' using errcode = '22000';
  end if;
  insert into SCHEMA.semantic_cache_entries
    (namespace, model, prompt_sha, embedding, payload, written_at, expires_at)
  values
    (p_namespace, p_model, p_prompt_sha, p_embedding, p_payload,
     now(), now() + make_interval(secs => p_ttl_seconds))
  on conflict (namespace, model, prompt_sha) do update set
    embedding  = excluded.embedding,
    payload    = excluded.payload,
    written_at = excluded.written_at,
    expires_at = excluded.expires_at;
end $$;

-- get_exact: the stored payload for one key, if present and not expired.
create or replace function SCHEMA.semantic_cache_get_exact_v1(
  p_namespace text, p_model text, p_prompt_sha text
) returns setof jsonb
language sql stable security definer set search_path = SCHEMA, EXT_SCHEMA as $$
  select e.payload
  from SCHEMA.semantic_cache_entries e
  where e.namespace = p_namespace
    and e.model = p_model
    and e.prompt_sha = p_prompt_sha
    and e.expires_at > now();
$$;

-- delete: remove one key. Idempotent.
create or replace function SCHEMA.semantic_cache_delete_v1(
  p_namespace text, p_model text, p_prompt_sha text
) returns void
language sql security definer set search_path = SCHEMA, EXT_SCHEMA as $$
  delete from SCHEMA.semantic_cache_entries e
  where e.namespace = p_namespace
    and e.model = p_model
    and e.prompt_sha = p_prompt_sha;
$$;

-- ---------------------------------------------------------------------------
-- Function privileges: nobody but the owner by default.
--
-- Functions are executable by PUBLIC on creation, and Supabase exposes
-- functions in its API schemas over /rpc to anon and authenticated. These
-- revokes are required, not optional. The anon/authenticated revokes are
-- skipped on plain Postgres, where those roles do not exist.
-- ---------------------------------------------------------------------------

revoke all on function SCHEMA.semantic_cache_match_v1(text, text, EXT_SCHEMA.vector, int) from public;
revoke all on function SCHEMA.semantic_cache_upsert_v1(text, text, text, EXT_SCHEMA.vector, jsonb, int) from public;
revoke all on function SCHEMA.semantic_cache_get_exact_v1(text, text, text) from public;
revoke all on function SCHEMA.semantic_cache_delete_v1(text, text, text) from public;

do $$ declare r text; begin
  foreach r in array array['anon', 'authenticated'] loop
    if exists (select 1 from pg_roles where rolname = r) then
      execute format('revoke all on function SCHEMA.semantic_cache_match_v1(text, text, EXT_SCHEMA.vector, int) from %I', r);
      execute format('revoke all on function SCHEMA.semantic_cache_upsert_v1(text, text, text, EXT_SCHEMA.vector, jsonb, int) from %I', r);
      execute format('revoke all on function SCHEMA.semantic_cache_get_exact_v1(text, text, text) from %I', r);
      execute format('revoke all on function SCHEMA.semantic_cache_delete_v1(text, text, text) from %I', r);
    end if;
  end loop;
end $$;

-- ===========================================================================
-- Gateway role grants
--
-- The policy's database role gets exactly this and nothing else: no table
-- privileges. If you use a different role name, replace every
-- semantic_cache_gateway below (and create that role first).
--
--   * USAGE on the table/function schema: needed to resolve the function names.
--   * USAGE on the pgvector schema: PostgREST decodes the JSON body into typed
--     arguments (vector) as this role, not as the function owner. Without it
--     every call fails with "permission denied for schema <ext schema>".
--   * EXECUTE on the four functions.
-- ===========================================================================

grant usage on schema SCHEMA to semantic_cache_gateway;
grant usage on schema EXT_SCHEMA to semantic_cache_gateway;
grant execute on function SCHEMA.semantic_cache_match_v1(text, text, EXT_SCHEMA.vector, int) to semantic_cache_gateway;
grant execute on function SCHEMA.semantic_cache_upsert_v1(text, text, text, EXT_SCHEMA.vector, jsonb, int) to semantic_cache_gateway;
grant execute on function SCHEMA.semantic_cache_get_exact_v1(text, text, text) to semantic_cache_gateway;
grant execute on function SCHEMA.semantic_cache_delete_v1(text, text, text) to semantic_cache_gateway;

commit;
