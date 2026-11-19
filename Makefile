BIN    := berserker
ALIAS  := bsk
PREFIX ?= $(HOME)/.local
BRIDGE_DEST := $(PREFIX)/share/berserker/bridge

.PHONY: build release run test lint fmt fmt-check check install install-bridge clean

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

install-bridge:
	@command -v uv >/dev/null 2>&1 || { \
		echo "error: uv is required to install the Mythos bridge" >&2; \
		exit 1; \
	}
	install -d "$(BRIDGE_DEST)/src/berserker_bridge"
	install -m644 bridge/pyproject.toml bridge/uv.lock bridge/README.md "$(BRIDGE_DEST)/"
	install -m644 bridge/src/berserker_bridge/*.py "$(BRIDGE_DEST)/src/berserker_bridge/"
	uv sync --project "$(BRIDGE_DEST)" --frozen --no-dev

install: release install-bridge
	install -Dm755 target/release/$(BIN) "$(PREFIX)/bin/$(BIN)"
	ln -sf $(BIN) "$(PREFIX)/bin/$(ALIAS)"

clean:
	cargo clean
