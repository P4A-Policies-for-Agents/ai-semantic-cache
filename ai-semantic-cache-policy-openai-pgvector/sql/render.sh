#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Salesforce, Inc.
#
# Render setup.sql or teardown.sql with the install-time placeholders replaced,
# writing the result to stdout.
#
#   render.sh --schema <id> --ext-schema <id> --dimension <n> [--file setup.sql|teardown.sql]
#
#   --schema      schema for the table and functions (e.g. public)
#   --ext-schema  schema where pgvector is installed (extensions on Supabase, usually public)
#   --dimension   embedding size; must equal embedder.dimension in the policy config
#   --file        setup.sql (default) or teardown.sql
#
# Identifiers must match ^[a-z_][a-z0-9_]*$ and the dimension must be a positive
# integer; anything else exits 2. Portable to macOS and Linux (uses perl, not
# GNU sed).

set -euo pipefail

# usage [exit-code]: print the synopsis; to stdout for --help (exit 0), to
# stderr for a usage error (exit 2).
usage() {
  local code="${1:-2}"
  if [ "$code" -eq 0 ]; then
    sed -n '8,13p' "$0" | sed 's/^# \{0,1\}//'
  else
    sed -n '8,13p' "$0" | sed 's/^# \{0,1\}//' >&2
  fi
  exit "$code"
}

die() { echo "render.sh: $*" >&2; exit 2; }

SQL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
schema=""
ext_schema=""
dimension=""
file="setup.sql"

while [ $# -gt 0 ]; do
  case "$1" in
    --schema)     [ $# -ge 2 ] || usage; schema="$2"; shift 2 ;;
    --ext-schema) [ $# -ge 2 ] || usage; ext_schema="$2"; shift 2 ;;
    --dimension)  [ $# -ge 2 ] || usage; dimension="$2"; shift 2 ;;
    --file)       [ $# -ge 2 ] || usage; file="$2"; shift 2 ;;
    -h|--help)    usage 0 ;;
    *)            die "unknown argument: $1" ;;
  esac
done

ident_re='^[a-z_][a-z0-9_]*$'
[ -n "$schema" ]     || die "--schema is required"
[ -n "$ext_schema" ] || die "--ext-schema is required"
[ -n "$dimension" ]  || die "--dimension is required"
[[ "$schema" =~ $ident_re ]]     || die "invalid --schema '$schema' (must match $ident_re)"
[[ "$ext_schema" =~ $ident_re ]] || die "invalid --ext-schema '$ext_schema' (must match $ident_re)"
[[ "$dimension" =~ ^[1-9][0-9]{0,5}$ ]] || die "invalid --dimension '$dimension' (must be a positive integer)"

case "$file" in
  setup.sql|teardown.sql) ;;
  *) die "invalid --file '$file' (must be setup.sql or teardown.sql)" ;;
esac
src="$SQL_DIR/$file"
[ -f "$src" ] || die "missing $src"

# EXT_SCHEMA must be replaced before SCHEMA: SCHEMA is a suffix of EXT_SCHEMA.
# Values are validated above, so they cannot contain a placeholder or a regex
# metacharacter, and are passed through the environment, not the program text.
R_SCHEMA="$schema" R_EXT_SCHEMA="$ext_schema" R_DIMENSION="$dimension" \
  perl -pe '
    s/\bEXT_SCHEMA\b/$ENV{R_EXT_SCHEMA}/g;
    s/\bSCHEMA\b/$ENV{R_SCHEMA}/g;
    s/\bDIMENSION\b/$ENV{R_DIMENSION}/g;
  ' "$src"
