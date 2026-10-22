BIN    := berserker
ALIAS  := bsk
PREFIX ?= $(HOME)/.local

.PHONY: build release run test lint fmt fmt-check check install clean

build:
	cargo build

release:
	cargo build --release

# Pass a prompt through: `make run ARGS='chat "hello"'`
run:
	cargo run -- $(ARGS)

test:
	cargo test

lint:
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt

fmt-check:
	cargo fmt --check

# Everything CI should enforce.
check: fmt-check lint test

install: release
	install -Dm755 target/release/$(BIN) $(PREFIX)/bin/$(BIN)
	ln -sf $(BIN) $(PREFIX)/bin/$(ALIAS)

clean:
	cargo clean
