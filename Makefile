.DEFAULT_GOAL := help
CARGO ?= cargo
NODE  ?= node
RELAY_ARGS ?=


.PHONY: help build wasm web web-threads serve test-web test-threads bench test test-rust test-relay isa fetch-isa baremetal linux layer boot relay check fmt clean distclean

help: ## Show this help
	@awk 'BEGIN{FS=":.*## "} /^[a-zA-Z_-]+:.*## /{printf "  \033[1m%-12s\033[0m %s\n",$$1,$$2}' $(MAKEFILE_LIST)

build: ## Build all crates (native, debug)
	$(CARGO) build --workspace

wasm: ## Build the CPU core for wasm32 (release)
	$(CARGO) build -p subimago-core --target wasm32-unknown-unknown --release

test: test-rust test-relay test-web test-threads ## Everything: unit tests, relay e2e, plus official ISA and bare-metal tests when built

test-rust: ## Rust unit + integration tests
	$(CARGO) test --workspace

test-relay: ## Relay end-to-end tests (real relay binary, real sockets, JS client), and Linux networking when the guest is built
	$(CARGO) build -p subimago-relay
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	$(NODE) --test tests/relay-e2e.test.mjs
	$(NODE) --test tests/net.test.mjs

fetch-isa: ## Download RISC-V GCC (~430 MB) and build the official riscv-tests into image/cache/isa
	scripts/fetch-riscv-tests.sh

isa: ## Run the official riscv-tests (skips with a notice if fetch-isa hasn't been run)
	$(CARGO) test -p subimago-core --test riscv_tests -- --nocapture

BM_TC := image/cache/toolchain/xpack-riscv-none-elf-gcc-15.2.0-1/bin/riscv-none-elf-
BM_PROGS := hello timer plic_uart sbi bench smp

baremetal: ## Build the bare-metal machine tests (needs fetch-isa's toolchain); `make test-rust` then runs them
	@test -x $(BM_TC)gcc || { echo "toolchain missing: run 'make fetch-isa' first"; exit 1; }
	@mkdir -p image/cache/baremetal
	@for p in $(BM_PROGS); do \
	  $(BM_TC)gcc -march=rv64imac_zicsr -mabi=lp64 -mcmodel=medany -nostdlib -static -Itests/baremetal \
	    -T tests/baremetal/link.ld -o image/cache/baremetal/$$p.elf tests/baremetal/$$p.S && \
	  $(BM_TC)objcopy -O binary image/cache/baremetal/$$p.elf image/cache/baremetal/$$p.bin || exit 1; \
	done; echo "built: $(BM_PROGS)"

# wasm64 (memory64: guest RAM beyond 4 GiB) is a tier-3 Rust target: it needs the rust-src component
# (`rustup component add rust-src`) and builds the standard library from source.
WASM64 = RUSTC_BOOTSTRAP=1 $(CARGO) build -p subimago-web --target wasm64-unknown-unknown --release -Zbuild-std=std,panic_abort

web: ## Build the wasm modules for the web UI: web/subimago.wasm (32-bit memory) and, if the toolchain can, web/subimago64.wasm (64-bit) and web/subimago-mt.wasm (several harts at once)
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	cp target/wasm32-unknown-unknown/release/subimago_web.wasm web/subimago.wasm
	@$(WASM64) && cp target/wasm64-unknown-unknown/release/subimago_web.wasm web/subimago64.wasm || echo "note: skipped the wasm64 build (needs the rust-src component); the page will use the 32-bit module"
	@$(MAKE) web-threads && cp target/wasm-mt/wasm32-unknown-unknown/release/subimago_web.wasm web/subimago-mt.wasm || echo "note: skipped the threaded build (needs the rust-src component); several harts will take turns in the page"

# The module with harts on threads: shared memory and atomics, so it IMPORTS its memory (the
# ordinary modules import nothing). The page uses it for several harts; see docs/SMP.md.
THREADS_FLAGS = -C target-feature=+atomics,+bulk-memory,+mutable-globals -C link-arg=--shared-memory -C link-arg=--import-memory -C link-arg=--max-memory=4294967296 -C link-arg=--export=__wasm_init_tls -C link-arg=--export=__tls_size -C link-arg=--export=__tls_align -C link-arg=--export=__tls_base -C link-arg=--export=__stack_pointer

web-threads: ## Build target/wasm-mt/.../subimago_web.wasm, the wasm module for harts on Workers (needs rust-src)
	RUSTC_BOOTSTRAP=1 RUSTFLAGS="$(THREADS_FLAGS)" $(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release -Zbuild-std=std,panic_abort --target-dir target/wasm-mt

serve: ## The web UI at http://127.0.0.1:8000 with networking: build what is missing, then run the page and a relay
	scripts/serve.sh

test-web: ## JS wrapper, wasm ABI, JIT differential test (both wasm builds), layer explorer, store server; page test needs `npm i --no-save jsdom`, layered-root tests need `make layer`
	$(CARGO) build -p subimago-web --target wasm32-unknown-unknown --release
	$(NODE) --test tests/web-wasm.test.mjs tests/jit.test.mjs tests/layers.test.mjs tests/store-server.test.mjs tests/page.test.mjs
	@if $(WASM64); then WASM_TARGET=wasm64-unknown-unknown $(NODE) --test tests/web-wasm.test.mjs tests/jit.test.mjs; else echo "note: skipped the wasm64 tests (needs the rust-src component)"; fi

test-threads: ## Linux with a Worker per hart on the shared-memory wasm build (needs rust-src and `make linux`)
	@if $(MAKE) web-threads; then $(NODE) --test tests/threads-wasm.test.mjs; else echo "note: skipped the threaded wasm test (needs the rust-src component)"; fi

linux: ## Build a bootable guest into image/cache/linux: kernel + busybox initramfs (needs fetch-isa; ~150 MB download, ~10+ min)
	scripts/build-rootfs.sh
	scripts/build-linux.sh

layer: ## Package the guest userland as a content-addressed base layer + the 9p-root initramfs (needs `make linux`)
	scripts/build-layer.sh

image/cache/linux/%.digest: recipes/example_%.recipe
	$(CARGO) run --release -p subimago-cli -- build $< > $@.tmp && mv $@.tmp $@

bench: web image/cache/linux/python.digest image/cache/linux/node.digest ## Time guest workloads in the wasm build (BENCH_ARGS, see scripts/bench.mjs)
	$(NODE) scripts/bench.mjs $(BENCH_ARGS)

boot: ## Boot the guest in this terminal (Ctrl-A x quits); run `make linux` first
	@test -s image/cache/linux/Image -a -s image/cache/linux/initramfs.cpio.gz || { echo "no guest image yet: run 'make linux' first" >&2; exit 1; }
	$(CARGO) run --release -p subimago-cli -- run --kernel image/cache/linux/Image --initrd image/cache/linux/initramfs.cpio.gz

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
