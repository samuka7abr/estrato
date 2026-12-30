# Set MACHINE to override the detection: virtual machines give provisional numbers.
MACHINE ?= $(shell grep -qw hypervisor /proc/cpuinfo 2>/dev/null && echo cloud || echo local)
CONFIG ?= estrato.toml
RUN_DIR = bench/results/raw/$(MACHINE)/$(shell date -u +%Y%m%dT%H%M%SZ)-$(shell git rev-parse --short HEAD)

.PHONY: help
help: ## List the commands
	@grep -hE '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "%-8s %s\n", $$1, $$2}'

.PHONY: build
build: ## Build the release binaries
	cargo build --release --locked

.PHONY: lint
lint: ## Check format and run clippy
	cargo fmt --all --check
	cargo clippy --all-targets --locked -- -D warnings

.PHONY: test
test: ## Run all tests
	cargo test --locked

.PHONY: run
run: ## Run the server with CONFIG
	cargo run --release --locked -p estrato-server -- --config $(CONFIG)

.PHONY: bench
bench: build ## Run the benchmarks and draw the charts (QUICK=1 for a short run)
	./scripts/bench.py run --out $(RUN_DIR) --machine $(MACHINE) --config $(CONFIG)

# BASE is the server binary to compare against, built from the base commit.
.PHONY: perf-gate
perf-gate: build ## Fail if CPU per operation grew more than 20% over BASE
	./scripts/bench.py gate --base $(BASE) --head target/release/estrato-server
