.DEFAULT_GOAL := help
CARGO ?= cargo
NODE  ?= node
RELAY_ARGS ?=

.PHONY: help build wasm test test-rust test-relay isa fetch-isa relay check fmt clean distclean

help: ## Show this help
	@awk 'BEGIN{FS=":.*## "} /^[a-zA-Z_-]+:.*## /{printf "  \033[1m%-12s\033[0m %s\n",$$1,$$2}' $(MAKEFILE_LIST)

build: ## Build all crates (native, debug)
	$(CARGO) build --workspace

wasm: ## Build the CPU core for wasm32 (release)
	$(CARGO) build -p subimago-core --target wasm32-unknown-unknown --release

test: test-rust test-relay isa ## Everything: unit tests, relay end-to-end, official ISA tests (if fetched)

test-rust: ## Rust unit + integration tests
	$(CARGO) test --workspace

test-relay: ## Relay end-to-end tests (real relay binary, real sockets, JS client)
	$(CARGO) build -p subimago-relay
	$(NODE) --test tests/relay-e2e.test.mjs

fetch-isa: ## Download RISC-V GCC (~430 MB) and build the official riscv-tests into image/cache/isa
	scripts/fetch-riscv-tests.sh

isa: ## Run the official riscv-tests (skips with a notice if fetch-isa hasn't been run)
	$(CARGO) test -p subimago-core --test riscv_tests -- --nocapture

relay: ## Run the dev relay on 127.0.0.1:8787 (RELAY_ARGS="--allow-private" for local targets)
	$(CARGO) run -p subimago-relay -- $(RELAY_ARGS)

check: ## Fast type-check of everything, including wasm32 for the core
	$(CARGO) check --workspace --all-targets
	$(CARGO) check -p subimago-core --target wasm32-unknown-unknown

fmt: ## Format Rust sources
	$(CARGO) fmt --all

clean: ## Remove cargo build output
	$(CARGO) clean

distclean: clean ## Also remove downloaded toolchain and built test binaries (image/cache)
	rm -rf image/cache
