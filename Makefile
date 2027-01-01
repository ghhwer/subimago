.DEFAULT_GOAL := help
CARGO ?= cargo
NODE  ?= node


.PHONY: help alias build wasm web web-threads serve test-web test-threads test-install bench test test-rust test-relay baremetal programs linux layer boot check fmt clean distclean FORCE

help: ## Show this help
	@awk 'BEGIN{FS=":.*## "} /^[a-zA-Z_-]+:.*## /{printf "  \033[1m%-12s\033[0m %s\n",$$1,$$2}' $(MAKEFILE_LIST)

build: ## Build all crates (native, debug)
	$(CARGO) build --workspace

wasm: ## Build the CPU core for wasm32 (release)
	$(CARGO) build -p subimago-core --target wasm32-unknown-unknown --release

test: test-rust test-relay test-web test-threads test-install ## Everything: unit tests, relay e2e, installing, plus the bare-metal and instruction-set programs when built

test-rust: ## Rust unit + integration tests
	$(CARGO) test --workspace

test-relay: ## The server's network, end to end (real server binary, real sockets, JS client), and Linux networking when the guest is built
	$(CARGO) build -p subimago-server
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	$(NODE) --test tests/relay-e2e.test.mjs
	$(NODE) --test tests/net.test.mjs

baremetal: ## Build the small bare-metal test programs (interrupts, timer, atomics); the first run downloads a compiler (Debian/Ubuntu)
	scripts/build-programs.sh baremetal

programs: ## Build those and about 5400 instruction-set test programs from GCC's test suite (~90 MB download)
	scripts/build-programs.sh

# wasm64 (memory64: guest RAM beyond 4 GiB) is a tier-3 Rust target: it needs the rust-src component
# (`rustup component add rust-src`) and builds the standard library from source.
WASM64 = RUSTC_BOOTSTRAP=1 $(CARGO) build -p subimago-web --target wasm64-unknown-unknown --release -Zbuild-std=std,panic_abort

web: ## Build the wasm modules for the web UI: sdk/subimago.wasm (32-bit memory) and, if the toolchain can, sdk/subimago64.wasm (64-bit), and sdk/subimago-mt.wasm and subimago-mt64.wasm (several cores at once)
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	cp target/wasm32-unknown-unknown/release/subimago_web.wasm sdk/subimago.wasm
	@$(WASM64) && cp target/wasm64-unknown-unknown/release/subimago_web.wasm sdk/subimago64.wasm || echo "note: skipped the wasm64 build (needs the rust-src component); the page will use the 32-bit module"
	@$(MAKE) web-threads && cp target/wasm-mt/wasm32-unknown-unknown/release/subimago_web.wasm sdk/subimago-mt.wasm && cp target/wasm-mt/wasm64-unknown-unknown/release/subimago_web.wasm sdk/subimago-mt64.wasm || echo "note: skipped the threaded builds (needs the rust-src component); the page will refuse several cores"

# The module with cores on threads: shared memory and atomics, so it IMPORTS its memory (the
# ordinary modules import only a clock). Several cores need it; see docs/SMP.md.
THREADS_FLAGS = -C target-feature=+atomics,+bulk-memory,+mutable-globals -C link-arg=--shared-memory -C link-arg=--import-memory -C link-arg=--export=__wasm_init_tls -C link-arg=--export=__tls_size -C link-arg=--export=__tls_align -C link-arg=--export=__tls_base -C link-arg=--export=__stack_pointer

web-threads: ## Build target/wasm-mt/.../subimago_web.wasm, the wasm modules for cores on Workers, 32- and 64-bit (needs rust-src)
	RUSTC_BOOTSTRAP=1 RUSTFLAGS="$(RUSTFLAGS) $(THREADS_FLAGS) -C link-arg=--max-memory=4294967296" $(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release -Zbuild-std=std,panic_abort --target-dir target/wasm-mt
	RUSTC_BOOTSTRAP=1 RUSTFLAGS="$(RUSTFLAGS) $(THREADS_FLAGS) -C link-arg=--max-memory=17179869184" $(CARGO) build -p subimago-web --target wasm64-unknown-unknown --release -Zbuild-std=std,panic_abort --target-dir target/wasm-mt

alias: ## Build the command line and print an alias for it. For this shell only: eval "$(make alias)"
	@$(CARGO) build --release -p subimago-cli >&2
	@echo "alias subimago='$(CURDIR)/target/release/subimago'"

serve: ## The demo app at http://127.0.0.1:8000, with a subimago-server for its release and network: builds what is missing first (PORT, SERVER_PORT, SERVER_ARGS)
	examples/demo/start.sh

test-web: ## JS wrapper, wasm ABI, JIT differential test (both wasm builds), SDK, subimago-server and pushing to it; the demo's test needs `npm i --no-save jsdom fake-indexeddb`, layered-root tests need `make layer`
	$(CARGO) build -p subimago-server -p subimago-cli
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	$(NODE) --test tests/web-wasm.test.mjs tests/programs.test.mjs tests/jit.test.mjs tests/guest.test.mjs tests/sdk.test.mjs tests/layers.test.mjs tests/server.test.mjs tests/push.test.mjs tests/page.test.mjs
	@if $(WASM64); then WASM_TARGET=wasm64-unknown-unknown $(NODE) --test tests/web-wasm.test.mjs tests/jit.test.mjs tests/guest.test.mjs; else echo "note: skipped the wasm64 tests (needs the rust-src component)"; fi

test-threads: ## Linux with a Worker per core on the shared-memory wasm build (needs rust-src and `make linux`)
	@if $(MAKE) web-threads; then $(NODE) --test tests/threads-wasm.test.mjs && WASM_TARGET=wasm64-unknown-unknown $(NODE) --test tests/threads-wasm.test.mjs; else echo "note: skipped the threaded wasm test (needs the rust-src component)"; fi

test-install: ## Pack the programs for this machine and the SDK, install them in a temporary home, use them there and uninstall them (needs `make linux layer`, rust-src, and on Linux the musl Rust target)
	@if [ -f image/cache/linux/store/names/alpine.digest ]; then scripts/build-downloads.py test && tests/downloads.sh; else echo "note: skipped installing (needs \`make linux layer\`)"; fi

linux: ## Build a bootable guest into image/cache/linux: kernel + busybox initramfs (~200 MB download, ~10+ min)
	kernel-and-bases/alpine/rootfs.sh
	kernel-and-bases/kernel/build.sh

layer: ## Make the bases, alpine and hello, and the initramfs with the agent that goes with the kernel (needs `make linux` and the aarch64-unknown-linux-musl Rust target)
	kernel-and-bases/kernel/initramfs.sh
	kernel-and-bases/alpine/build.sh
	kernel-and-bases/hello/build.sh

# Deleting a layer from the store leaves its .digest behind, which would pass for built: build it again then.
layer-gone = $(shell d=$$(cat $(1)) && [ -f image/cache/linux/store/$$d ] || echo yes)
$(foreach f,$(wildcard image/cache/linux/store/names/python.digest image/cache/linux/store/names/node.digest),$(if $(call layer-gone,$(f)),$(eval $(f): FORCE)))
FORCE:

image/cache/linux/store/names/%.digest: recipes/example_%.recipe
	@mkdir -p $(@D)
	$(CARGO) run --release -p subimago-cli -- build $< --state image/cache/linux > $@.tmp && mv $@.tmp $@

bench: web image/cache/linux/store/names/python.digest image/cache/linux/store/names/node.digest ## Time guest workloads in the wasm build (BENCH_ARGS, see scripts/bench.mjs)
	$(NODE) scripts/bench.mjs $(BENCH_ARGS)

boot: ## Boot the guest in this terminal (Ctrl-A x quits); run `make linux` first
	@test -s image/cache/linux/Image -a -s image/cache/linux/initramfs.cpio.gz || { echo "no kernel yet: run 'make linux' first" >&2; exit 1; }
	$(CARGO) run --release -p subimago-cli -- run --kernel image/cache/linux/Image --initrd image/cache/linux/initramfs.cpio.gz

check: ## Fast type-check of everything, including wasm32 for the core
	$(CARGO) check --workspace --all-targets
	$(CARGO) check -p subimago-core --target wasm32-unknown-unknown

fmt: ## Format Rust sources
	$(CARGO) fmt --all

clean: ## Remove cargo build output
	$(CARGO) clean

distclean: clean ## Also remove downloaded toolchain and built test binaries (image/cache)
	rm -rf image/cache
