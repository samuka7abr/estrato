# Set MACHINE to override the detection: virtual machines give provisional numbers.
MACHINE ?= $(shell grep -qw hypervisor /proc/cpuinfo 2>/dev/null && echo cloud || echo local)
CONFIG ?= estrato.toml
RUN_DIR = bench/results/raw/$(MACHINE)/$(shell date -u +%Y%m%dT%H%M%SZ)-$(shell git rev-parse --short HEAD)

.PHONY: help
help: ## List the commands
	@grep -hE '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "%-10s %s\n", $$1, $$2}'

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
	python3 -m unittest discover -s scripts/tests

.PHONY: test-comparators
test-comparators: ## Test the Pebble server of the comparison (needs Go)
	cd bench/comparators/pebble && go vet ./... && go test ./...

.PHONY: crash
crash: build ## 500 cycles of kill -9, on the engine and on the server
	./target/release/crashtest --expect-compaction
	./target/release/crashtest --target server --expect-compaction

.PHONY: run
run: ## Run the server with CONFIG
	cargo run --release --locked -p estrato-server -- --config $(CONFIG)

.PHONY: bench
bench: build ## Compare with Redis, Kvrocks and Pebble, draw charts (QUICK=1: short run)
	./scripts/bench.py run --out $(RUN_DIR) --machine $(MACHINE) --config $(CONFIG)

.PHONY: charts
charts: ## Redraw summary and charts of a run (DIR=bench/results/raw/...)
	./scripts/bench.py report $(DIR)

# BASE is the server binary to compare against, built from the base commit, and
# BASE_CONFIG the estrato.toml of that commit.
BASE_CONFIG ?= estrato.toml
.PHONY: perf-gate
perf-gate: build ## Fail if CPU per operation grew more than 20% over BASE
	./scripts/bench.py gate --base $(BASE) --base-config $(BASE_CONFIG) \
		--head target/release/estrato-server
