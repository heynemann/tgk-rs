.PHONY: build release install test lint fmt fmt-check deny check

build:
	cargo build

release:
	cargo build --release

install:
	cargo install --path . --locked

test:
	cargo test --locked

lint:
	cargo clippy --all-targets --locked -- -D warnings

fmt:
	cargo fmt

fmt-check:
	cargo fmt --check

deny:
	cargo deny --locked check

check: fmt-check lint test deny
