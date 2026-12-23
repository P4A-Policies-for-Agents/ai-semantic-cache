#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Salesforce, Inc.
#
# SQL contract tests for sql/setup.sql and sql/teardown.sql.
#
# Starts a throwaway pgvector container on a random free host port, runs the
# rendered setup script in two topologies, and checks the contract the policy
# relies on. Each check prints `PASS <name> (topology=<t>)` or
# `FAIL <name> (topology=<t>)`. Exits 1 if any check fails.
#
#   topology=plain     pgvector in `public`, no Supabase roles
#   topology=supabase  pgvector in `extensions`, roles anon/authenticated/service_role
#                      with Supabase-style default privileges granted before setup
#
# Requires: docker, psql (any client >= 13).
# Override the image with PGVECTOR_IMAGE (must be pgvector >= 0.8.0).

set -uo pipefail

SQL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RENDER="$SQL_DIR/render.sh"
IMAGE="${PGVECTOR_IMAGE:-pgvector/pgvector:0.8.1-pg17}"
PW="contract_test_pw"
DIM=3
GW="semantic_cache_gateway"
OWNER="cache_owner"

TOPO=""
DB=""
SCH=""
EXT=""
CID=""
STATE=""

for tool in docker psql; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "contract.sh: '$tool' is required but not on PATH" >&2
    exit 2
  fi
done

cleanup() {
  if [ -n "$CID" ]; then
    docker rm -f "$CID" >/dev/null 2>&1 || true
  fi
  if [ -n "$STATE" ]; then
    rm -rf "$STATE"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Checks are fed SQL through pipes, so they run in subshells; keep the failure
# count and the sub-check state in files rather than shell variables. Created
# after the trap so it never leaks.
STATE="$(mktemp -d "${TMPDIR:-/tmp}/pgvector-contract.XXXXXX")"
: >"$STATE/fails"

# ---------------------------------------------------------------------------
# Container
# ---------------------------------------------------------------------------

# Port 0 lets Docker pick a free host port; bind to loopback only.
CID="$(docker run -d --rm \
  -e POSTGRES_PASSWORD="$PW" \
  -p 127.0.0.1:0:5432 \
  "$IMAGE")" || { echo "contract.sh: failed to start $IMAGE" >&2; exit 2; }

PORT="$(docker port "$CID" 5432/tcp | head -n1 | sed 's/.*://')"
if [ -z "$PORT" ]; then
  echo "contract.sh: could not read the mapped port" >&2
  exit 2
fi

# psql as <user> against <db>; SQL on stdin. Quiet, unaligned, tuples only.
psql_as() {
  local user="$1" db="$2"
  PGPASSWORD="$PW" PGCONNECT_TIMEOUT=5 psql -X -q -t -A -v ON_ERROR_STOP=1 \
    -h 127.0.0.1 -p "$PORT" -U "$user" -d "$db"
}
su_sql() { psql_as postgres "${1:-$DB}"; }

# The image's init phase listens on the Unix socket only, so a TCP
# connection succeeds only once the final server is up.
ready=0
for _ in $(seq 1 60); do
  if echo 'select 1' | su_sql postgres >/dev/null 2>&1; then ready=1; break; fi
  sleep 1
done
if [ "$ready" -ne 1 ]; then
  echo "contract.sh: postgres did not become ready" >&2
  docker logs "$CID" 2>&1 | tail -n 20 >&2
  exit 2
fi
echo "postgres ready on 127.0.0.1:$PORT ($IMAGE)"

# ---------------------------------------------------------------------------
# Assertion helpers
# ---------------------------------------------------------------------------

pass() { echo "PASS $1 (topology=$TOPO)"; }
fail() {
  echo "FAIL $1 (topology=$TOPO)"
  [ -n "${2:-}" ] && printf '    %s\n' "$2" | head -n 8
  echo "$1 ($TOPO)" >>"$STATE/fails"
}

# expect_out <name> <expected> ; SQL on stdin, run as superuser (scripts use
# `set role` themselves where the check needs a specific role).
expect_out() {
  local name="$1" expected="$2" out
  out="$(su_sql 2>&1)"
  local rc=$?
  if [ "$rc" -eq 0 ] && [ "$out" = "$expected" ]; then
    pass "$name"
  else
    fail "$name" "expected [$expected], got rc=$rc [$out]"
  fi
}

# expect_err <name> <extended-regex> ; SQL on stdin must fail with matching stderr.
expect_err() {
  local name="$1" pattern="$2" out
  out="$(su_sql 2>&1)"
  local rc=$?
  if [ "$rc" -ne 0 ] && [[ "$out" =~ $pattern ]]; then
    pass "$name"
  else
    fail "$name" "expected error /$pattern/, got rc=$rc [$out]"
  fi
}

# Group sub-checks under one named assertion; it passes only if all do.
# Usage: sub_begin; sub_expect_* ...; sub_end <name>
sub_begin() { : >"$STATE/sub"; }
sub_bad() { echo "[$1]" >>"$STATE/sub"; }
sub_expect_err() { # <label> <regex> ; SQL on stdin
  local label="$1" pattern="$2" out
  out="$(su_sql 2>&1)"
  local rc=$?
  if ! { [ "$rc" -ne 0 ] && [[ "$out" =~ $pattern ]]; }; then
    sub_bad "$label: rc=$rc $out"
  fi
}
sub_expect_out() { # <label> <expected> ; SQL on stdin
  local label="$1" expected="$2" out
  out="$(su_sql 2>&1)"
  local rc=$?
  if ! { [ "$rc" -eq 0 ] && [ "$out" = "$expected" ]; }; then
    sub_bad "$label: expected $expected, got rc=$rc $out"
  fi
}
sub_end() { if [ ! -s "$STATE/sub" ]; then pass "$1"; else fail "$1" "$(cat "$STATE/sub")"; fi; }

vec() { printf "'%s'::%s.vector" "$1" "$EXT"; }

# Function calls are schema-qualified and cast to EXT.vector, as PostgREST does.
# The void-returning calls write their (empty) result to /dev/null so the
# expected output of a check holds only the rows it asserts on.
quiet() { printf '\\o /dev/null\n%s\n\\o\n' "$1"; }
f_upsert() { # ns model sha vec payload ttl
  quiet "$(printf "select %s.semantic_cache_upsert_v1('%s','%s','%s',%s,'%s'::jsonb,%s);" \
    "$SCH" "$1" "$2" "$3" "$(vec "$4")" "$5" "$6")"
}
f_match() { printf "%s.semantic_cache_match_v1('%s','%s',%s,%s)" "$SCH" "$1" "$2" "$(vec "$3")" "$4"; }
f_exact() { printf "%s.semantic_cache_get_exact_v1('%s','%s','%s')" "$SCH" "$1" "$2" "$3"; }
f_delete() { quiet "$(printf "select %s.semantic_cache_delete_v1('%s','%s','%s');" "$SCH" "$1" "$2" "$3")"; }
as_gw() { echo "set role $GW;"; }
TABLE() { printf '%s.semantic_cache_entries' "$SCH"; }

# ---------------------------------------------------------------------------
# Scenario setup
# ---------------------------------------------------------------------------

render() { # <file>
  "$RENDER" --schema "$SCH" --ext-schema "$EXT" --dimension "$DIM" --file "$1"
}

setup_scenario() {
  local topo="$1"
  TOPO="$topo"
  DB="cache_$topo"
  SCH="public"
  if [ "$topo" = "supabase" ]; then EXT="extensions"; else EXT="public"; fi

  # Cluster-wide roles. The owner is a plain role: a superuser bypasses RLS and
  # would hide the ownership failure mode.
  su_sql postgres >/dev/null <<SQL || return 1
do \$\$ begin
  if not exists (select 1 from pg_roles where rolname = '$OWNER') then
    create role $OWNER login password '$PW';
  end if;
  if not exists (select 1 from pg_roles where rolname = '$GW') then
    create role $GW nologin;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'other_role') then
    create role other_role nologin;
  end if;
end \$\$;
create database $DB owner $OWNER;
SQL

  if [ "$topo" = "supabase" ]; then
    su_sql postgres >/dev/null <<SQL || return 1
do \$\$ begin
  if not exists (select 1 from pg_roles where rolname = 'anon') then
    create role anon nologin;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'authenticated') then
    create role authenticated nologin;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'service_role') then
    create role service_role nologin bypassrls;
  end if;
end \$\$;
SQL
    # pgvector is not a trusted extension, so a superuser installs it (as the
    # Supabase dashboard does). setup.sql's `create extension if not exists`
    # is then a no-op for the owner.
    su_sql >/dev/null <<SQL || return 1
create schema extensions authorization $OWNER;
create extension vector with schema extensions;
grant usage on schema public, extensions to anon, authenticated, service_role;
-- other_role gets schema usage so functions_not_executable_by_other_roles
-- isolates EXECUTE, not schema access.
grant usage on schema extensions to other_role;
alter default privileges for role $OWNER in schema public
  grant all on tables to anon, authenticated, service_role;
alter default privileges for role $OWNER in schema public
  grant all on functions to anon, authenticated, service_role;
SQL
  else
    echo "create extension vector with schema public;" | su_sql >/dev/null || return 1
  fi

  local rendered
  rendered="$(render setup.sql)" || return 1
  printf '%s\n' "$rendered" | psql_as "$OWNER" "$DB" >/dev/null || return 1
}

# ---------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------

run_checks() {
  local T; T="$(TABLE)"

  # 1. upsert_then_match
  { as_gw
    f_upsert t1 m a '[1,0,0]' '{"k":"a"}' 3600
    f_upsert t1 m b '[0,1,0]' '{"k":"b"}' 3600
    echo "select string_agg(prompt_sha || '=' || round(score::numeric, 4) || '/' || (payload->>'k'), ',' order by n)
          from $(f_match t1 m '[1,0,0]' 2) with ordinality as r(namespace, model, prompt_sha, score, payload, n);"
    echo "select (score > 0.999 and score <= 1.0) from $(f_match t1 m '[1,0,0]' 1);"
  } | expect_out upsert_then_match "a=1.0000/a,b=0.0000/b
t"

  # 1b. namespace and model are filters
  { as_gw
    echo "select (select count(*) from $(f_match t1 other '[1,0,0]' 5)) || ',' ||
                 (select count(*) from $(f_match t1_other m '[1,0,0]' 5));"
  } | expect_out match_filters_namespace_and_model "0,0"

  # 2. match_excludes_expired
  { as_gw
    f_upsert t2 m a '[1,0,0]' '{"k":"a"}' 1
    quiet "select pg_sleep(2);"
    echo "select (select count(*) from $(f_match t2 m '[1,0,0]' 5)) || ',' ||
                 (select count(*) from $(f_exact t2 m a));"
    echo "reset role;"
    echo "select count(*) from $T where namespace = 't2';"
  } | expect_out match_excludes_expired "0,0
1"

  # 3. get_exact_hit_and_miss
  { as_gw
    f_upsert t3 m a '[1,0,0]' '{"k":"a"}' 3600
    echo "select (select p->>'k' from $(f_exact t3 m a) p) || ',' ||
                 (select count(*) from $(f_exact t3 m zzz));"
  } | expect_out get_exact_hit_and_miss "a,0"

  # 4. upsert_overwrites
  { as_gw
    f_upsert t4 m a '[1,0,0]' '{"v":1}' 60
    echo "reset role;"
    echo "select expires_at as e1 from $T where namespace = 't4' \\gset"
    as_gw
    f_upsert t4 m a '[0,1,0]' '{"v":2}' 3600
    echo "reset role;"
    echo "select payload->>'v', expires_at > :'e1'::timestamptz, embedding::text, count(*) over ()
          from $T where namespace = 't4';"
  } | expect_out upsert_overwrites "2|t|[0,1,0]|1"

  # 4b. the largest TTL the policy sends (i32::MAX seconds) does not overflow
  { as_gw
    f_upsert t4b m a '[1,0,0]' '{"v":1}' 2147483647
    echo "reset role;"
    echo "select expires_at > now() + interval '60 years' from $T where namespace = 't4b';"
  } | expect_out upsert_max_ttl_no_overflow "t"

  # 5. delete_idempotent
  { as_gw
    f_upsert t5 m a '[1,0,0]' '{"k":"a"}' 3600
    f_delete t5 m a
    f_delete t5 m a
    f_delete t5 m never_existed
    echo "reset role;"
    echo "select count(*) from $T where namespace = 't5';"
  } | expect_out delete_idempotent "0"

  # 6. dimension mismatch
  { as_gw; f_upsert t6 m a '[1,0]' '{"k":"a"}' 3600; } \
    | expect_err dimension_mismatch_raises_upsert "expected 3 dimensions, not 2"

  { as_gw
    f_upsert t6 m a '[1,0,0]' '{"k":"a"}' 3600
    echo "select * from $(f_match t6 m '[1,0]' 1);"
  } | expect_err dimension_mismatch_raises_match "embedding has 2 dimensions, table expects 3"

  { as_gw; echo "select * from $(f_match t6_empty_partition m '[1,0]' 1);"; } \
    | expect_err dimension_mismatch_raises_match_empty_partition "embedding has 2 dimensions, table expects 3"

  # 6b. a NULL embedding raises 22000 in both functions (vector_dims(NULL) is
  # NULL, so without its own guard match would return rows with a NULL score).
  sub_begin
  { as_gw
    echo "select $SCH.semantic_cache_upsert_v1('t6n','m','a',null::$EXT.vector,'{}'::jsonb,60);"
  } | sub_expect_err upsert "embedding is null"
  { as_gw
    f_upsert t6n m a '[1,0,0]' '{"k":"a"}' 3600
    echo "select * from $SCH.semantic_cache_match_v1('t6n','m',null::$EXT.vector,5);"
  } | sub_expect_err match "embedding is null"
  { as_gw
    echo "\\set VERBOSITY verbose"
    echo "select * from $SCH.semantic_cache_match_v1('t6n','m',null::$EXT.vector,5);"
  } | sub_expect_err sqlstate "ERROR:  22000"
  sub_end null_embedding_raises

  # 7. role_cannot_touch_table_directly
  sub_begin
  { as_gw; echo "select * from $T;"; } | sub_expect_err select "permission denied for table semantic_cache_entries"
  { as_gw; echo "insert into $T values ('x','m','s',$(vec '[1,0,0]'),'{}',now(),now());"; } \
    | sub_expect_err insert "permission denied for table semantic_cache_entries"
  { as_gw; echo "update $T set payload = '{}';"; } \
    | sub_expect_err update "permission denied for table semantic_cache_entries"
  { as_gw; echo "delete from $T;"; } | sub_expect_err delete "permission denied for table semantic_cache_entries"
  { as_gw; echo "truncate $T;"; } | sub_expect_err truncate "permission denied for table semantic_cache_entries"
  sub_end role_cannot_touch_table_directly

  # 9 (all topologies). PUBLIC has no EXECUTE: an unrelated role cannot call.
  sub_begin
  { echo "set role other_role;"; echo "select $(f_exact t1 m a);"; } \
    | sub_expect_err get_exact "permission denied for function semantic_cache_get_exact_v1"
  { echo "set role other_role;"; echo "select * from $(f_match t1 m '[1,0,0]' 1);"; } \
    | sub_expect_err match "permission denied for function semantic_cache_match_v1"
  { echo "set role other_role;"; f_upsert t1 m z '[1,0,0]' '{}' 60; } \
    | sub_expect_err upsert "permission denied for function semantic_cache_upsert_v1"
  { echo "set role other_role;"; f_delete t1 m a; } \
    | sub_expect_err delete "permission denied for function semantic_cache_delete_v1"
  sub_end functions_not_executable_by_other_roles

  if [ "$TOPO" = "supabase" ]; then
    # Sanity: the Supabase-style default privileges really were in effect, so
    # the revokes below are what removes them.
    { echo "set role $OWNER;"
      echo "create table public.default_acl_probe (x int);"
      echo "select has_table_privilege('anon', 'public.default_acl_probe', 'truncate');"
      echo "drop table public.default_acl_probe;"
    } | expect_out supabase_default_privileges_active "t"

    # 8. anon_authenticated_service_role_have_no_table_access
    sub_begin
    for r in anon authenticated service_role; do
      { echo "set role $r;"; echo "select * from $T;"; } \
        | sub_expect_err "$r select" "permission denied for table semantic_cache_entries"
      { echo "set role $r;"; echo "truncate $T;"; } \
        | sub_expect_err "$r truncate" "permission denied for table semantic_cache_entries"
    done
    sub_end anon_authenticated_service_role_have_no_table_access

    # 9. functions_not_executable_by_public_roles
    sub_begin
    for r in anon authenticated; do
      { echo "set role $r;"; echo "select $(f_exact t1 m a);"; } \
        | sub_expect_err "$r get_exact" "permission denied for function semantic_cache_get_exact_v1"
      { echo "set role $r;"; echo "select * from $(f_match t1 m '[1,0,0]' 1);"; } \
        | sub_expect_err "$r match" "permission denied for function semantic_cache_match_v1"
      { echo "set role $r;"; f_upsert t1 m z '[1,0,0]' '{}' 60; } \
        | sub_expect_err "$r upsert" "permission denied for function semantic_cache_upsert_v1"
      { echo "set role $r;"; f_delete t1 m a; } \
        | sub_expect_err "$r delete" "permission denied for function semantic_cache_delete_v1"
    done
    sub_end functions_not_executable_by_public_roles

    # 10. missing_ext_schema_usage_fails
    sub_begin
    echo "revoke usage on schema extensions from $GW;" | sub_expect_out revoke ""
    { as_gw; echo "select * from $(f_match t1 m '[1,0,0]' 1);"; } \
      | sub_expect_err call "permission denied for schema extensions"
    echo "grant usage on schema extensions to $GW;" | sub_expect_out regrant ""
    { as_gw; echo "select count(*) from $(f_match t1 m '[1,0,0]' 1);"; } | sub_expect_out restored "1"
    sub_end missing_ext_schema_usage_fails
  fi

  # 11. owner_mismatch_is_silent_miss
  # The functions stay owned by the owner; the table moves to another role.
  # A plain reown usually fails loudly ("permission denied for table"), because
  # the ownership change moves the table privileges to the new owner. The silent
  # miss needs the old owner to keep table privileges (as on Supabase, where
  # `postgres` holds grants on objects another role owns): then RLS with no
  # policies, not a privilege error, filters every row. That is the case here.
  sub_begin
  { as_gw; f_upsert t11 m a '[1,0,0]' '{"k":"a"}' 3600; } | sub_expect_out seed ""
  { echo "do \$\$ begin
            if not exists (select 1 from pg_roles where rolname = 'other_owner') then
              create role other_owner nologin;
            end if;
          end \$\$;"
    echo "alter table $T owner to other_owner;"
    echo "grant all on table $T to $OWNER;"
  } | sub_expect_out reown ""
  { as_gw
    echo "select (select count(*) from $(f_match t11 m '[1,0,0]' 5)) || ',' ||
                 (select count(*) from $(f_exact t11 m a));"
    echo "reset role;"
    echo "select count(*) from $T where namespace = 't11';"
  } | sub_expect_out silent_miss "0,0
1"
  echo "alter table $T owner to $OWNER;" | sub_expect_out restore ""
  { as_gw; echo "select count(*) from $(f_match t11 m '[1,0,0]' 5);"; } | sub_expect_out restored "1"
  sub_end owner_mismatch_is_silent_miss

  # 12. hnsw_iterative_scan
  # 200 expired rows sit closer to the query than the one live row. With the
  # HNSW path forced (otherwise the planner picks the expiry index plus a sort
  # on a table this small), a plain HNSW scan (ef_search 40) only sees expired
  # rows; the function's iterative scan keeps going until the live row passes
  # the filter.
  sub_begin
  { echo "insert into $T (namespace, model, prompt_sha, embedding, payload, written_at, expires_at)
          select 't12', 'm', 'expired_' || i,
                 ('[1,' || (i * 0.0001) || ',0]')::$EXT.vector, '{}'::jsonb,
                 now() - interval '2 hours', now() - interval '1 hour'
          from generate_series(1, 200) i;"
    echo "analyze $T;"
  } | sub_expect_out seed_expired ""
  # The live vector is unique in the table and near the expired cluster (but
  # farther from the query than all of it). An exact duplicate of another row,
  # or a far outlier, can end up poorly linked in the HNSW graph, which made
  # this check flaky with [0,1,0] (already stored by earlier checks).
  { as_gw
    f_upsert t12 m live '[1,0.5,0]' '{"k":"live"}' 3600
    f_upsert t12 m live2 '[1,0.8,0]' '{"k":"live2"}' 3600
    f_upsert t12 m live3 '[1,1.2,0]' '{"k":"live3"}' 3600
  } | sub_expect_out seed_live ""
  FORCE_HNSW="set enable_seqscan = off; set enable_sort = off; set enable_bitmapscan = off;"
  CONTROL_Q="select prompt_sha from $T e
            where e.namespace = 't12' and e.model = 'm' and e.expires_at > now()
            order by e.embedding OPERATOR($EXT.<=>) $(vec '[1,0,0]') limit 1"
  plan="$(printf '%s\nexplain (costs off) %s;\n' "$FORCE_HNSW" "$CONTROL_Q" | su_sql 2>&1)"
  case "$plan" in
    *"Index Scan using semantic_cache_entries_embedding_hnsw"*) ;;
    *) sub_bad "forced plan does not use the HNSW index: $plan" ;;
  esac
  # Control: without iterative scan the same filtered index scan finds nothing,
  # so this check would catch the setting going missing.
  { echo "$FORCE_HNSW set hnsw.iterative_scan = off;"
    echo "select count(*) from ($CONTROL_Q) s;"
  } | sub_expect_out control_without_iterative_scan "0"
  { echo "$FORCE_HNSW"
    as_gw
    echo "select prompt_sha from $(f_match t12 m '[1,0,0]' 1);"
  } | sub_expect_out match_finds_nearest_live_row "live"
  # The three live rows are well separated, so the scan finds all of them and
  # strict_order returns them nearest first.
  { echo "$FORCE_HNSW"
    as_gw
    echo "select string_agg(prompt_sha, ',' order by n)
          from $(f_match t12 m '[1,0,0]' 3) with ordinality as r(namespace, model, prompt_sha, score, payload, n);"
  } | sub_expect_out match_returns_live_rows_nearest_first "live,live2,live3"
  sub_end hnsw_iterative_scan

  # 12b. match_results_strictly_ordered
  # relaxed_order can return rows out of distance order; strict_order must not.
  # 3000 seeded random rows (about 10% live) and 100 fixed queries, HNSW forced
  # and ef_search lowered so each query spans several iterative-scan batches,
  # which is where relaxed_order inverts. The data is fixed by setseed but the
  # HNSW graph is not (pgvector draws levels from its own PRNG). With the default
  # index build (m = 16) inversions under relaxed_order are rare, so the data
  # check is a best-effort regression guard; any inversion under strict_order is
  # a bug. The deterministic guard is the proconfig assertion. (HNSW stays
  # approximate in both modes: the first row is the nearest the scan found,
  # which is why the exact nearest-row assertion above uses well-separated rows.)
  sub_begin
  echo "select array_to_string(proconfig, ';') from pg_proc
        where oid = '$SCH.semantic_cache_match_v1(text, text, $EXT.vector, int)'::regprocedure;" \
    | sub_expect_out proconfig_strict_order "search_path=$SCH, $EXT;hnsw.iterative_scan=strict_order"
  { quiet "select setseed(0.42);"
    echo "insert into $T (namespace, model, prompt_sha, embedding, payload, written_at, expires_at)
          select 't13', 'm', 'r' || i,
                 ('[' || (random() - 0.5) || ',' || (random() - 0.5) || ',' || (random() - 0.5) || ']')::$EXT.vector,
                 '{}'::jsonb, now(),
                 case when random() < 0.1 then now() + interval '1 hour' else now() - interval '1 hour' end
          from generate_series(1, 3000) i;"
    echo "analyze $T;"
  } | sub_expect_out seed ""
  { echo "$FORCE_HNSW set hnsw.ef_search = 10;"
    as_gw
    echo "select count(distinct j) filter (where score > prev + 1e-12) || ',' || count(*) from (
            select q.j, r.score, lag(r.score) over (partition by q.j order by r.n) as prev
            from generate_series(1, 100) as q(j)
            cross join lateral $SCH.semantic_cache_match_v1('t13', 'm',
                ('[' || cos(q.j) || ',' || sin(q.j * 1.7) || ',' || cos(q.j * 2.3) || ']')::$EXT.vector, 10)
              with ordinality as r(namespace, model, prompt_sha, score, payload, n)
          ) z;"
  } | sub_expect_out no_inversions_in_1000_rows "0,1000"
  sub_end match_results_strictly_ordered

  # setup.sql is re-runnable (create or replace / if not exists) and keeps data.
  sub_begin
  render setup.sql | psql_as "$OWNER" "$DB" >/dev/null 2>&1 \
    || sub_bad "second setup run errored"
  echo "select count(*) > 0 from $T;" | sub_expect_out data_kept "t"
  sub_end setup_is_rerunnable

  # teardown.sql removes the four functions and the table, and is re-runnable.
  sub_begin
  local i
  for i in 1 2; do
    render teardown.sql | psql_as "$OWNER" "$DB" >/dev/null 2>&1 \
      || sub_bad "teardown run $i errored"
  done
  echo "select (select count(*) from pg_proc where proname like 'semantic\\_cache\\_%\\_v1') || ',' ||
               (to_regclass('$T') is null);" | sub_expect_out gone "0,true"
  sub_end teardown_removes_objects
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

# plain first: the Supabase roles are cluster-wide and must not exist yet.
for topo in plain supabase; do
  echo "== topology=$topo"
  if setup_scenario "$topo"; then
    pass setup
  else
    fail setup "setup failed; checks below run against a partial schema"
  fi
  run_checks
done

echo
FAILS="$(wc -l <"$STATE/fails" | tr -d ' ')"
if [ "$FAILS" -eq 0 ]; then
  echo "contract: all checks passed"
  exit 0
fi
echo "contract: $FAILS check(s) failed"
exit 1
