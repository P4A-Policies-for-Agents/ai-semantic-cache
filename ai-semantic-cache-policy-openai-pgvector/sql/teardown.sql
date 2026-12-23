-- SPDX-License-Identifier: Apache-2.0
-- Copyright (c) 2026 Salesforce, Inc.
--
-- ai-semantic-cache-policy-openai-pgvector: remove the cache objects.
--
-- Render it the same way as setup.sql (sql/render.sh --file teardown.sql ...)
-- and run it as the owner. Drops the four functions and the table, with all
-- cached rows. Leaves the pgvector extension and the gateway role in place.
-- Safe to run more than once.

begin;

drop function if exists SCHEMA.semantic_cache_match_v1(text, text, EXT_SCHEMA.vector, int);
drop function if exists SCHEMA.semantic_cache_upsert_v1(text, text, text, EXT_SCHEMA.vector, jsonb, int);
drop function if exists SCHEMA.semantic_cache_get_exact_v1(text, text, text);
drop function if exists SCHEMA.semantic_cache_delete_v1(text, text, text);
drop table if exists SCHEMA.semantic_cache_entries;

commit;
