ifdef ANYPOINT_ORG
ORG_ARG := --org-id $(ANYPOINT_ORG)
endif

TARGET                := wasm32-wasip1
TARGET_DIR            := ../../target/$(TARGET)/release
CARGO_ANYPOINT        := cargo-anypoint
CRATE_NAME             = $(shell cargo anypoint get-name)
DEFINITION_GAV         = $(shell cargo anypoint get-policy-definition-gav $(ORG_ARG))
POLICY_REF_NAME        = $(shell cargo anypoint get-policy-implementation-name)
DEFINITION_NAMESPACE  := default
MIN_FLEX_VERSION      := 1.11.0
DEFINITION_DIR        := ../definition
# build-policy resolves the policy definition from ~/.exchange. `build` stages the
# locally built definition under the workspace target/ and overrides HOME for that one call,
# so a fresh clone builds with no Anypoint login and nothing is written to the real home.
LOCAL_HOME            := $(CURDIR)/../../target/anypoint-home
DEFINITION_STAGE       = $(LOCAL_HOME)/.exchange/exchange_modules/$(subst :,/,$(DEFINITION_GAV))

.PHONY: setup
setup: ## Fetch dependencies
	@cargo fetch

.PHONY: config-gen
config-gen: ## Regenerate src/generated/config.rs from ../definition/gcl.yaml
	@cargo anypoint config-gen --manifest ../definition/gcl.yaml --output ./src/generated/config.rs $(ORG_ARG)

# Local equivalent of `pdk install-policy --path`: copies each asset's main file to
# <target>/<groupId>/<assetId>/<version>/ for the implementation and the staged definition.
# usage: $(call install_local,<target dir>)
define install_local
	@for d in $(TARGET_DIR)/$(CRATE_NAME)/implementation $(DEFINITION_STAGE); do \
		dest="$(1)/$$(jq -r '[.groupId,.assetId,.version]|join("/")' $$d/exchange.json)"; \
		mkdir -p "$$dest" && cp "$$d/$$(jq -r .main $$d/exchange.json)" "$$dest/"; \
	done
endef

.PHONY: stage-definition
stage-definition: ## Build the definition locally and stage it for build-policy (no login needed)
	@$(MAKE) -C $(DEFINITION_DIR) build
	@rm -rf $(DEFINITION_STAGE) && mkdir -p $(DEFINITION_STAGE)
	@cp $(DEFINITION_DIR)/target/definition/* $(DEFINITION_DIR)/target/asset/definition.zip $(DEFINITION_STAGE)/

.PHONY: build
build: stage-definition ## Build the policy implementation (wasm) against the locally built definition
	@$(MAKE) config-gen
	@cargo build --target $(TARGET) --release
	@HOME=$(LOCAL_HOME) cargo anypoint build-policy --target=$(TARGET_DIR) --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm $(ORG_ARG) --min-runtime-version=$(MIN_FLEX_VERSION)
	$(call install_local,$(TARGET_DIR))

# The P4A pipeline publishes the definition as a -dev asset, patches definition_asset_id in
# Cargo.toml, then runs `make publish`. That path builds against the definition fetched from
# Exchange by GAV, not the locally staged copy. fetch-asset-files and publish need a login.
.PHONY: fetch-asset-files
fetch-asset-files: ## Fetch the published definition from Exchange by GAV and regenerate config.rs
	@anypoint-cli-v4 pdk fetch-policy --gav=$(DEFINITION_GAV)
	@cargo anypoint config-gen --output ./src/generated/config.rs $(ORG_ARG)

.PHONY: build-published
build-published: fetch-asset-files ## Build the policy implementation against the definition fetched by GAV
	@cargo build --target $(TARGET) --release
	@cargo anypoint build-policy --target=$(TARGET_DIR) --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm $(ORG_ARG) --min-runtime-version=$(MIN_FLEX_VERSION)

.PHONY: run
run: build ## Run the policy in local Flex
	@anypoint-cli-v4 pdk install-policy --target ./playground/config/custom-policies --path $(TARGET_DIR)/${CRATE_NAME}/implementation/
	-docker compose -f ./playground/docker-compose.yaml down
	docker compose -f ./playground/docker-compose.yaml up

.PHONY: test
test: build ## Run integration tests
	@anypoint-cli-v4 pdk install-policy --target ./policies_config --path $(TARGET_DIR)/${CRATE_NAME}/implementation/
	@export POLICY_REF_NAME=$(POLICY_REF_NAME); cargo test -- --nocapture --test-threads=1

.PHONY: test-ci
test-ci: build ## Run integration tests for CI (no anypoint-cli-v4 dependency)
	@mkdir -p ./policies_config
	@cp -r $(TARGET_DIR)/${CRATE_NAME}/implementation/* ./policies_config/
	@export POLICY_REF_NAME=$(POLICY_REF_NAME); cargo test -- --nocapture --test-threads=1

.PHONY: publish
publish: build-published ## Publish a development version
	@anypoint-cli-v4 pdk policy-wasm publish --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --target=$(TARGET_DIR)/$(CRATE_NAME)/ --dev

.PHONY: publish-local
publish-local: build ## Publish to local fs
	@anypoint-cli-v4 pdk policy-wasm publish-local --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --target=$(TARGET_DIR)/$(CRATE_NAME)/ --dev

.PHONY: release
release: build-published ## Publish a release version
	@anypoint-cli-v4 pdk policy-wasm publish --wasm=$(TARGET_DIR)/$(CRATE_NAME).wasm --target=$(TARGET_DIR)/$(CRATE_NAME)/

.PHONY: clean
clean: ## Clean build artifacts
	@cargo clean
