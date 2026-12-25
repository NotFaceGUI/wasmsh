#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
source "$REPO_ROOT/tools/standalone/versions.env"

DEST_DIR="${1:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/wasmsh-tooling}"
BIN_DIR="$DEST_DIR/bin"

case "$(uname -s):$(uname -m)" in
  Linux:x86_64) ;;
  *)
    echo "standalone WASM tooling installer supports only Linux x86_64 runners" >&2
    exit 1
    ;;
esac

mkdir -p "$BIN_DIR"

install_tarball_binary() {
  local label="$1"
  local bin_name="$2"
  local expected_version="$3"
  local archive_url="$4"
  local expected_sha256="$5"
  local target_bin="$BIN_DIR/$bin_name"

  if [ -x "$target_bin" ]; then
    local existing_version
    existing_version="$("$target_bin" --version 2>/dev/null || true)"
    if [ "$existing_version" = "$expected_version" ]; then
      return 0
    fi
  fi

  local tmp_dir
  tmp_dir="$(mktemp -d)"
  local archive="$tmp_dir/${label}.tar.gz"
  local extract_dir="$tmp_dir/extract"
  mkdir -p "$extract_dir"

  if ! curl --fail --location --retry 3 --retry-delay 2 --silent --show-error \
    --output "$archive" "$archive_url"; then
    rm -rf "$tmp_dir"
    echo "failed to download $label from $archive_url" >&2
    return 1
  fi

  if ! printf '%s  %s\n' "$expected_sha256" "$archive" | sha256sum --check --status; then
    rm -rf "$tmp_dir"
    echo "SHA-256 verification failed for $label ($archive_url)" >&2
    return 1
  fi

  tar -xzf "$archive" -C "$extract_dir"
  local found
  found="$(find "$extract_dir" -type f -name "$bin_name" -print -quit)"
  if [ -z "$found" ]; then
    rm -rf "$tmp_dir"
    echo "could not locate $bin_name inside $label archive" >&2
    return 1
  fi

  install -m 0755 "$found" "$target_bin"
  rm -rf "$tmp_dir"
}

WASM_PACK_URL="https://github.com/wasm-bindgen/wasm-pack/releases/download/v${WASM_PACK_VERSION}/wasm-pack-v${WASM_PACK_VERSION}-x86_64-unknown-linux-musl.tar.gz"
WASM_BINDGEN_URL="https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${WASM_BINDGEN_CLI_VERSION}/wasm-bindgen-${WASM_BINDGEN_CLI_VERSION}-x86_64-unknown-linux-musl.tar.gz"

bash "$REPO_ROOT/tools/standalone/install-binaryen.sh" "$DEST_DIR" >/dev/null &
pid_binaryen=$!

install_tarball_binary \
  "wasm-pack" \
  "wasm-pack" \
  "wasm-pack $WASM_PACK_VERSION" \
  "$WASM_PACK_URL" \
  "$WASM_PACK_LINUX_X86_64_SHA256" &
pid_wasm_pack=$!

install_tarball_binary \
  "wasm-bindgen-cli" \
  "wasm-bindgen" \
  "wasm-bindgen $WASM_BINDGEN_CLI_VERSION" \
  "$WASM_BINDGEN_URL" \
  "$WASM_BINDGEN_CLI_LINUX_X86_64_SHA256" &
pid_wasm_bindgen=$!

status=0
wait "$pid_binaryen" || status=1
wait "$pid_wasm_pack" || status=1
wait "$pid_wasm_bindgen" || status=1
if [ "$status" -ne 0 ]; then
  exit "$status"
fi

wasm_opt_version="$("$BIN_DIR/wasm-opt" --version)"
case "$wasm_opt_version" in
  "wasm-opt version $BINARYEN_VERSION ("*) ;;
  *)
    echo "expected wasm-opt Binaryen $BINARYEN_VERSION, got: $wasm_opt_version" >&2
    exit 1
    ;;
esac

wasm_pack_version="$("$BIN_DIR/wasm-pack" --version)"
if [ "$wasm_pack_version" != "wasm-pack $WASM_PACK_VERSION" ]; then
  echo "expected wasm-pack $WASM_PACK_VERSION, got: $wasm_pack_version" >&2
  exit 1
fi

wasm_bindgen_version="$("$BIN_DIR/wasm-bindgen" --version)"
if [ "$wasm_bindgen_version" != "wasm-bindgen $WASM_BINDGEN_CLI_VERSION" ]; then
  echo "expected wasm-bindgen $WASM_BINDGEN_CLI_VERSION, got: $wasm_bindgen_version" >&2
  exit 1
fi

printf '%s\n' "$BIN_DIR"
