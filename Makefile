BIN    := berserker
ALIAS  := bsk
AUTH_HELPER := bsk-mythos-auth
PREFIX ?= $(HOME)/.local
BRIDGE_DEST := $(PREFIX)/share/berserker/bridge

.PHONY: build release run test test-auth-helper test-bridge lint fmt fmt-check check install install-bridge install-auth-helper clean

build:
	cargo build

release:
	cargo build --release

# Pass a prompt through: `make run ARGS='chat "hello"'`
run:
	cargo run -- $(ARGS)

test:
	cargo test

test-auth-helper:
	bash -n scripts/bsk-mythos-auth scripts/test-bsk-mythos-auth.sh
	bash scripts/test-bsk-mythos-auth.sh

test-bridge:
	cd bridge && uv run --frozen pytest -q

lint:
	cargo clippy --all-targets --all-features -- -D warnings

fmt:
	cargo fmt

fmt-check:
	cargo fmt --check

# Everything CI should enforce.
check: fmt-check lint test test-auth-helper test-bridge

install-bridge:
	@command -v uv >/dev/null 2>&1 || { \
		echo "error: uv is required to install the Mythos bridge" >&2; \
		exit 1; \
	}
	install -d "$(BRIDGE_DEST)/src/berserker_bridge"
	install -m644 bridge/pyproject.toml bridge/uv.lock bridge/README.md "$(BRIDGE_DEST)/"
	install -m644 bridge/src/berserker_bridge/*.py "$(BRIDGE_DEST)/src/berserker_bridge/"
	uv sync --project "$(BRIDGE_DEST)" --frozen --no-dev

install-auth-helper:
	install -d "$(PREFIX)/bin"
	install -m755 scripts/$(AUTH_HELPER) "$(PREFIX)/bin/$(AUTH_HELPER)"

install: release install-bridge install-auth-helper
	install -d "$(PREFIX)/bin"
	@target_dir="$$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"; \
	if [ -z "$${target_dir}" ] || [ ! -f "$${target_dir}/release/$(BIN)" ]; then \
		echo "error: release binary not found under $${target_dir:-<unknown>}/release/$(BIN)" >&2; \
		exit 1; \
	fi; \
	install -m755 "$${target_dir}/release/$(BIN)" "$(PREFIX)/bin/$(BIN)"
	ln -sf $(BIN) "$(PREFIX)/bin/$(ALIAS)"

clean:
	cargo clean
