# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 Salesforce, Inc.
#
# Variant-root targets for ai-semantic-cache-policy-openai-pgvector.
# Build and integration-test targets live in implementation/Makefile.

# pgvector >= 0.8.0 is required (HNSW iterative scan).
PGVECTOR_IMAGE ?= pgvector/pgvector:0.8.1-pg17

.PHONY: help
help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  %-12s %s\n", $$1, $$2}'

.PHONY: test-sql
test-sql: ## Run the SQL contract tests against a throwaway pgvector container (needs docker, psql)
	@PGVECTOR_IMAGE="$(PGVECTOR_IMAGE)" bash sql/test/contract.sh
