#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Salesforce, Inc.
#
# Runs once inside the Postgres container (docker-entrypoint-initdb.d) the
# first time the data directory is created. It:
#   1. creates the policy role, PostgREST's no-grant anonymous role and the
#      authenticator login role PostgREST connects as;
#   2. installs pgvector;
#   3. renders and runs sql/setup.sql (public schema, dimension 3, to match
#      the mock embedder in config/mockserver/init.json).
#
# For a real embedder set DIMENSION to the embedder size (for example 1536) and
# keep embedder.dimension in the policy config equal to it.
#
# Local playground only: the authenticator password below is not a secret.

set -euo pipefail

DIMENSION="${DIMENSION:-3}"

psql -v ON_ERROR_STOP=1 -U postgres <<SQL
create role semantic_cache_gateway nologin;
create role pgrst_anon nologin;
create role authenticator login noinherit password 'authenticator-local-playground';
grant semantic_cache_gateway, pgrst_anon to authenticator;
create extension vector with schema public;
SQL

/sql/render.sh --schema public --ext-schema public --dimension "$DIMENSION" \
  | psql -v ON_ERROR_STOP=1 -U postgres
