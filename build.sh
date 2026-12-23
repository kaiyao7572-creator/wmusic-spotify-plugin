#!/usr/bin/env bash
# Build the Spotify import plugin and package it as dist/spotify-import.wmplug.
# Only writes inside this project: it does not touch any wmusic data directory.
set -euo pipefail

cd "$(dirname "$0")"

export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
# The Homebrew rustup default may be overridden by another directory's
# rust-toolchain.toml; pin the stable host toolchain (it has wasm32).
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable-aarch64-apple-darwin}"

# Panic messages carry source paths: keep this computer's user name out of a
# public file.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=~"

cargo build --release --target wasm32-unknown-unknown

rm -rf dist
mkdir -p dist/stage
cp target/wasm32-unknown-unknown/release/spotify_import.wasm dist/stage/plugin.wasm
cp plugin.json LICENSE README.md dist/stage/
(
  cd dist/stage
  zip -X -q ../spotify-import.wmplug plugin.json plugin.wasm LICENSE README.md
)

python3 tools/check_package.py dist/spotify-import.wmplug
ls -l dist/spotify-import.wmplug
