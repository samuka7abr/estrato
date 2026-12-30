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
bench: build ## Run the benchmarks (for now, only records the machine)
	@dir=$(RUN_DIR) && mkdir -p $$dir && ./scripts/bench-env.sh . > $$dir/env.json && \
		echo "Machine recorded in $$dir/env.json. The scenarios arrive in stage 2."
