# Studio checks use the same Cargo formatting, lint, dependency and test gates as Tools.
.PHONY: build format lint test check check-retail

build:
	cargo build --release --workspace --locked

format:
	cargo fmt --all --check

lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo deny --locked check
	python3 tools/check-layers.py

test:
	cargo test --workspace --locked

check: format lint test

check-retail:
	@test -n "$$BOF3_DISC_DIR" -a -n "$$BOF3_DISC_IMAGE" || { echo "Set BOF3_DISC_DIR and BOF3_DISC_IMAGE before running the retail gate." >&2; exit 1; }
	BOF3_REQUIRE_RETAIL=1 cargo test --workspace --locked
