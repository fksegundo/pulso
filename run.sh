#!/bin/bash
# Pulso — local development launcher
set -e
cd "$(dirname "$0")"

export RUST_LOG="${RUST_LOG:-info}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/rustzap"
mkdir -p "$DATA_DIR"
DB="${1:-$DATA_DIR/rustzap.db}"

exec ./target/debug/rz-app "$DB" "${@:2}"
