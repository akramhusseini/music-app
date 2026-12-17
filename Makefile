SHELL := /bin/bash
ROOT := $(CURDIR)
PYTHON ?= python3
PLAYWRIGHT_PYTHON ?= $(HOME)/.local/share/pipx/venvs/playwright/bin/python
CARGO_TEST_FLAGS ?= -j 4

.PHONY: build build-gateway build-web runtime test test-rust test-integration test-browser test-passkey install-local clean

build: build-gateway build-web

runtime:
	./scripts/fetch-deno.sh
	./scripts/fetch-wasm-bindgen.sh

build-gateway:
	cd gateway && cargo build --release

build-web: tools/wasm-bindgen
	cd web && cargo build --target wasm32-unknown-unknown --release
	cd web && ../tools/wasm-bindgen --target web --out-dir dist --out-name music_web \
		target/wasm32-unknown-unknown/release/music_web.wasm
	cp web/static/index.html web/static/styles.css web/static/main.js web/dist/

tools/wasm-bindgen:
	./scripts/fetch-wasm-bindgen.sh

test: test-rust test-integration test-browser test-passkey

test-rust:
	cd gateway && cargo test $(CARGO_TEST_FLAGS)

test-integration: build-gateway build-web
	$(PYTHON) tests/integration.py

test-browser: build-gateway build-web
	$(PLAYWRIGHT_PYTHON) tests/browser_smoke.py

test-passkey: build-gateway build-web
	$(PLAYWRIGHT_PYTHON) tests/browser_passkey.py

# Installed copy used by the systemd unit, so rebuilds never swap the live binary.
install-local: build
	install -d -m 0755 $(HOME)/.local/lib/music-app/dist
	install -m 0755 gateway/target/release/music-app $(HOME)/.local/lib/music-app/music-app
	install -m 0644 web/dist/index.html web/dist/styles.css web/dist/main.js \
		web/dist/music_web.js web/dist/music_web_bg.wasm $(HOME)/.local/lib/music-app/dist/

clean:
	cd gateway && cargo clean
	cd web && cargo clean
	rm -f web/dist/music_web.js web/dist/music_web_bg.wasm
