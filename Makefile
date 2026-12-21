# Mark — local QA & development helpers.
#
# Quick start:
#   make qa         # clippy + test + fmt-check (the local pre-PR gate)
#   make release    # build optimized binaries (target/release/mark & mark-mcp)
#   make run        # start the app at http://127.0.0.1:8765
#
# Run `make` (or `make help`) to list every target.

CARGO  ?= cargo
PYTHON ?= python3

# Optional feature overrides (semantic ONNX is enabled by default).
CARGO_FLAGS ?=

# Knobs for the docker/run targets (override on the command line, e.g.
# `make run PORT=9000`).
IMAGE ?= mark:dev
PORT  ?= 8765

.DEFAULT_GOAL := help


.PHONY: build
build: ## Build debug binaries (target/debug/mark & mark-mcp)
	$(CARGO) build $(CARGO_FLAGS)

.PHONY: release
release: ## Build optimized release binaries (target/release/mark & mark-mcp)
	$(CARGO) build --release $(CARGO_FLAGS)

.PHONY: install
install: ## Install `mark` and `mark-mcp` into ~/.cargo/bin
	$(CARGO) install --path . --locked $(CARGO_FLAGS)

.PHONY: clippy
clippy: ## Lint Rust code with Clippy (-D warnings)
	$(CARGO) clippy --all-targets $(CARGO_FLAGS) -- -D warnings

.PHONY: fmt
fmt: ## Format Rust code with rustfmt
	$(CARGO) fmt

.PHONY: fmt-check
fmt-check: ## Check Rust formatting without modifying files
	$(CARGO) fmt --check

.PHONY: test
test: ## Run all Rust unit & integration tests
	$(CARGO) test $(CARGO_FLAGS)

.PHONY: pricing-check
pricing-check: ## Validate model_pricing.json schema and freshness
	$(PYTHON) scripts/update_model_pricing.py --check

.PHONY: qa
qa: clippy test fmt-check ## Full local QA gate: clippy + test + fmt-check

.PHONY: ci
ci: qa docker-smoke ## Everything CI runs, including the container smoke test


.PHONY: run
run: release ## Build and run the HTTP server locally (default port 8765)
	MARK_PORT=$(PORT) ./target/release/mark

.PHONY: mcp
mcp: release ## Build and run the MCP stdio server
	./target/release/mark-mcp

.PHONY: mcp-smoke
mcp-smoke: release ## MCP stdio smoke test against target/release/mark-mcp
	$(PYTHON) scripts/mcp_smoke.py --bin ./target/release/mark-mcp


.PHONY: docker-build
docker-build: ## Build the container image (default tag mark:dev)
	docker build -t $(IMAGE) .

.PHONY: docker-smoke
docker-smoke: docker-build ## Build, run, and probe /api/status, then clean up
	@docker rm -f mark-smoke >/dev/null 2>&1 || true
	docker run -d --name mark-smoke -p $(PORT):8765 $(IMAGE)
	@ok=0; for _ in $$(seq 1 30); do \
	  if curl -fsS http://127.0.0.1:$(PORT)/api/status >/dev/null 2>&1; then ok=1; break; fi; \
	  sleep 2; \
	done; \
	docker logs mark-smoke || true; \
	docker rm -f mark-smoke >/dev/null 2>&1 || true; \
	if [ "$$ok" -ne 1 ]; then echo "::: smoke test FAILED"; exit 1; fi; \
	echo "::: smoke test OK"

.PHONY: compose-up
compose-up: ## Start the full stack via docker compose (build + detach)
	docker compose up --build -d

.PHONY: compose-down
compose-down: ## Stop the docker compose stack
	docker compose down


.PHONY: clean
clean: ## Remove build artifacts
	$(CARGO) clean

.PHONY: help
help: ## Show this help
	@awk 'BEGIN {FS = ":.*## "; printf "Mark — make targets:\n\n"} \
	  /^[a-zA-Z0-9_.-]+:.*## / {printf "  \033[36m%-14s\033[0m %s\n", $$1, $$2}' \
	  $(MAKEFILE_LIST)
