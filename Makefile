.PHONY: init dev dev-legacy build run

# Native and legacy QA runs get independent trees under target/darkroom-dev.
# An explicit CATALOG opts into an ordinary library, with its normal migration and file writes.
ifeq ($(strip $(CATALOG)),)
CATALOG_ARGS = --dev-workspace "$(CURDIR)"
else
CATALOG_ARGS = --catalog "$(CATALOG)"
endif

# Install deps: libheif (HEIF decode, macOS/Linux), npm packages, pinned Rust toolchain + crates.
# macOS: stage dylibs into src-tauri/frameworks (tauri-build validates them at compile time).
init:
	@if [ "$$(uname)" = "Darwin" ]; then \
		command -v brew >/dev/null || { echo "Homebrew required"; exit 1; }; \
		brew list libheif >/dev/null 2>&1 || brew install libheif; \
	elif command -v apt-get >/dev/null; then \
		sudo apt-get install -y libheif-dev libde265-dev; \
	fi
	@command -v rustup >/dev/null || { echo "rustup required: https://rustup.rs"; exit 1; }
	rustup show active-toolchain || rustup toolchain install
	npm install
	cargo fetch --locked
	bash scripts/macos-bundle-dylibs.sh stage

# Dev: native Rust UI app (apps/darkroom, egui/wgpu), debug build, with catalog.
dev:
	cargo run -p darkroom-native -- $(CATALOG_ARGS)

# Debug Tauri with a distinct bundle identifier and a preflighted QA data directory.
dev-legacy:
	DARKROOM_QA_WORKSPACE="$(CURDIR)" npm run tauri dev -- --config '{"identifier":"com.andrejvysny.darkroom.qa"}'

# Release binary -> target/release/darkroom-native
build:
	cargo build --release -p darkroom-native

# Run the binary produced by `make build`, with catalog.
run:
	./target/release/darkroom-native $(CATALOG_ARGS)
