# bof3-studio front door: cargo wrapped in the verbs every bof3 project shares. Needs GNU make and cargo.
# Cargo writes to target/; set CARGO_TARGET_DIR to move it.

SHELL := bash
.SHELLFLAGS := -eu -o pipefail -c
.DELETE_ON_ERROR:
.DEFAULT_GOAL := help

ifeq ($(origin RUSTFLAGS),undefined)
UNAME_S := $(shell uname -s 2>/dev/null || echo unknown)
ifeq ($(UNAME_S),Linux)
FAST_LD_ARG := $(shell \
	for ld in wild mold lld; do \
		if printf 'int main(void){return 0;}\n' | $${CC:-cc} -x c - -fuse-ld=$$ld -o /dev/null 2>/dev/null; then \
			printf -- '-C link-arg=-fuse-ld=%s' "$$ld"; break; \
		elif [ "$$ld" = wild ] && printf 'int main(void){return 0;}\n' | $${CC:-cc} -x c - --ld-path=wild -o /dev/null 2>/dev/null; then \
			printf -- '-C link-arg=--ld-path=wild'; break; \
		fi; \
	done)
ifneq ($(FAST_LD_ARG),)
ifeq (,$(filter build build-% release,$(MAKECMDGOALS)))
export RUSTFLAGS := $(FAST_LD_ARG) -C split-debuginfo=unpacked
else
export RUSTFLAGS := $(FAST_LD_ARG)
endif
endif
endif
endif
SCCACHE := $(shell command -v sccache 2>/dev/null || true)
ifneq ($(SCCACHE),)
export RUSTC_WRAPPER ?= $(SCCACHE)
endif
JOBS ?= $(BOF3_MAX_JOBS)
ifneq ($(JOBS),)
export CARGO_BUILD_JOBS ?= $(JOBS)
endif
NEXTEST := $(shell command -v cargo-nextest 2>/dev/null || true)
TEST_RUN := $(if $(NEXTEST),cargo nextest run,cargo test)
BLAZE := $(shell command -v blaze 2>/dev/null || true)

.PHONY: help setup doctor dev build test format format-check lint check-fast check check-retail clean distclean need-cargo need-deny

help: ## List the targets (default).
	@echo "bof3-studio: the BOF3 Studio editor (cargo)"
	@awk -F':.*## ' '/^[a-z-]+:.*## /{printf "  %-14s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@echo "Variables: CHECK=1 (format: verify only), CARGO_TARGET_DIR=<dir> (cargo output), BOF3_DISC_DIR and BOF3_DISC_IMAGE (check-retail)."

need-cargo:
	@command -v cargo >/dev/null 2>&1 || { echo "make: cargo is missing. Install Rust: https://rustup.rs/" >&2; exit 1; }
need-deny: need-cargo
	@command -v cargo-deny >/dev/null 2>&1 || { echo "make: cargo-deny is missing. Run: make setup" >&2; exit 1; }

setup: need-cargo ## Fetch the locked dependencies and install cargo-deny when missing.
	cargo fetch --locked
	@command -v cargo-deny >/dev/null 2>&1 || cargo install cargo-deny --locked

doctor: ## List the host tools the targets need and which are missing.
	@m=0; for t in cargo rustfmt cargo-clippy cargo-deny python3; do \
	  if command -v $$t >/dev/null 2>&1; then printf '  ok       %s\n' $$t; else printf '  MISSING  %s\n' $$t; m=1; fi; done; \
	  [ $$m = 0 ] || { echo "make: install the missing tools (cargo-deny: make setup)" >&2; exit 1; }

dev: need-cargo ## Fast workspace check (blaze check if available, else cargo check).
	$(if $(BLAZE),blaze check,cargo check --workspace --locked --all-targets)

build: need-cargo ## Build the release workspace.
	cargo build --release --workspace --locked

test: need-cargo ## Run the workspace tests; retail tests skip without the disc.
	$(TEST_RUN) --workspace --locked

format: need-cargo ## Format with cargo fmt; CHECK=1 only verifies.
	cargo fmt --all $(if $(filter 1,$(CHECK)),--check)

format-check: ## Check formatting with cargo fmt without writing files.
	$(MAKE) format CHECK=1

lint: need-deny ## Run clippy with warnings denied, cargo deny and the repository checks.
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo deny --locked check
	python3 tools/check-layers.py

check-fast: ## Fast gate: format check, workspace check, and layer check.
	$(MAKE) format CHECK=1
	$(MAKE) dev
	python3 tools/check-layers.py

check: ## The full gate: format check, lint and test.
	$(MAKE) format CHECK=1
	$(MAKE) lint
	$(MAKE) test

# The retail tests skip when their input is unset; here a skip is a failure.
check-retail: need-cargo ## Run the tests with the retail disc required (BOF3_DISC_DIR, BOF3_DISC_IMAGE).
	@test -n "$$BOF3_DISC_DIR" -a -n "$$BOF3_DISC_IMAGE" || { echo "make: set BOF3_DISC_DIR (extracted disc) and BOF3_DISC_IMAGE (cue sheet)" >&2; exit 1; }
	BOF3_REQUIRE_RETAIL=1 $(TEST_RUN) --workspace --locked

clean: ## Remove the release build.
	cargo clean --release

distclean: clean ## Also remove every cargo build output.
	cargo clean
