#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="${1:-$REPO_ROOT/dist/standalone-pkg}"
WASM_PACK_BIN="${WASM_PACK_BIN:-wasm-pack}"
WASM_BINDGEN_BIN="${WASM_BINDGEN_BIN:-wasm-bindgen}"
WASM_OPT_BIN="${WASM_OPT_BIN:-wasm-opt}"
source "$REPO_ROOT/tools/standalone/versions.env"

case "$OUT_DIR" in
  /*) ;;
  *) OUT_DIR="$REPO_ROOT/$OUT_DIR" ;;
esac
CRATE_DIR="$REPO_ROOT/crates/wasmsh-browser"

if ! command -v "$WASM_PACK_BIN" >/dev/null 2>&1; then
  echo "wasm-pack is required; install the pinned version from tools/standalone/versions.env" >&2
  exit 1
fi
if ! command -v "$WASM_BINDGEN_BIN" >/dev/null 2>&1; then
  echo "wasm-bindgen is required; install the pinned CLI version from tools/standalone/versions.env" >&2
  exit 1
fi
if ! command -v "$WASM_OPT_BIN" >/dev/null 2>&1; then
  echo "wasm-opt is required; run tools/standalone/install-binaryen.sh first" >&2
  exit 1
fi

wasm_pack_version="$($WASM_PACK_BIN --version)"
case "$wasm_pack_version" in
  "wasm-pack $WASM_PACK_VERSION") ;;
  *)
    echo "expected wasm-pack $WASM_PACK_VERSION, got: $wasm_pack_version" >&2
    exit 1
    ;;
esac

wasm_bindgen_version="$($WASM_BINDGEN_BIN --version)"
case "$wasm_bindgen_version" in
  "wasm-bindgen $WASM_BINDGEN_CLI_VERSION") ;;
  *)
    echo "expected wasm-bindgen $WASM_BINDGEN_CLI_VERSION, got: $wasm_bindgen_version" >&2
    exit 1
    ;;
esac

wasm_opt_version="$($WASM_OPT_BIN --version)"
case "$wasm_opt_version" in
  "wasm-opt version $BINARYEN_VERSION ("*) ;;
  *)
    echo "expected wasm-opt Binaryen $BINARYEN_VERSION, got: $wasm_opt_version" >&2
    exit 1
    ;;
esac

mkdir -p "$OUT_DIR"

native_path() {
  local p="${1%$'\r'}"
  [ -n "$p" ] || return 0
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$p" | tr -d '\r'
  else
    printf '%s' "$p"
  fi
}

# Strip local host absolute paths (home, repo, rustup/sysroot, cargo registry)
# from panic/location metadata embedded in the release WASM binary while
# preserving any caller-supplied RUSTFLAGS (e.g. "-D warnings" in CI).
rustflags=()
if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  while IFS= read -r -d $'\x1f' flag; do
    rustflags+=("$flag")
  done < <(printf '%s\x1f' "$CARGO_ENCODED_RUSTFLAGS")
elif [ -n "${RUSTFLAGS:-}" ]; then
  set -f
  # shellcheck disable=SC2206
  rustflags=( $RUSTFLAGS )
  set +f
fi

remap_seen=()
add_remap() {
  local raw_from="$1"
  local to="$2"
  [ -n "$raw_from" ] || return 0
  local from
  from="$(native_path "$raw_from")"
  while [ "${#from}" -gt 1 ] && [[ "$from" == */ || "$from" == *\\ ]]; do
    from="${from%?}"
  done
  case "$from" in
    ""|"/"|[A-Za-z]:) return 0 ;;
  esac
  local entry="${from}=${to}"
  local existing
  for existing in "${remap_seen[@]+"${remap_seen[@]}"}"; do
    [ "$existing" = "$entry" ] && return 0
  done
  remap_seen+=("$entry")
  rustflags+=("--remap-path-prefix=${entry}")
}

# rustc evaluates --remap-path-prefix in reverse order (last match wins),
# so register broadest prefixes first and most specific prefixes last.
REPO_ROOT_REAL="$(cd "$REPO_ROOT" && pwd -P)"
CARGO_HOME_DIR="${CARGO_HOME:-${HOME:+$HOME/.cargo}}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-${HOME:+$HOME/.rustup}}"
RUSTC_SYSROOT="$(rustc --print sysroot | tr -d '\r')"

add_remap "${HOME:-}" "/build"
add_remap "${USERPROFILE:-}" "/build"
add_remap "${CARGO_TARGET_DIR:-}" "/target"
add_remap "$REPO_ROOT" "/wasmsh"
add_remap "$REPO_ROOT_REAL" "/wasmsh"
add_remap "$RUSTUP_HOME_DIR" "/rustup"
add_remap "$RUSTC_SYSROOT" "/rust"
if [ -n "$RUSTC_SYSROOT" ]; then
  add_remap "$RUSTC_SYSROOT/lib/rustlib/src/rust" "/rustc"
fi
add_remap "$CARGO_HOME_DIR" "/cargo"
if [ -n "$CARGO_HOME_DIR" ]; then
  add_remap "$CARGO_HOME_DIR/git/checkouts" "/cargo/git/checkouts"
  add_remap "$CARGO_HOME_DIR/registry/src" "/cargo/registry/src"
  cargo_home_fs="$CARGO_HOME_DIR"
  if command -v cygpath >/dev/null 2>&1; then
    cargo_home_fs="$(cygpath -u "$CARGO_HOME_DIR" | tr -d '\r')"
  fi
  if [ -d "$cargo_home_fs/registry/src" ]; then
    for registry_dir in "$cargo_home_fs/registry/src"/*; do
      [ -d "$registry_dir" ] || continue
      add_remap "$registry_dir" "/cargo/registry/src"
    done
  fi
fi

if [ "${#rustflags[@]}" -gt 0 ]; then
  CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; printf '%s' "${rustflags[*]}")"
  export CARGO_ENCODED_RUSTFLAGS
fi

for target in bundler web nodejs; do
  target_dir="$OUT_DIR/$target"
  rm -rf "$target_dir"
  mkdir -p "$target_dir"
  out_arg="$(realpath --relative-to="$CRATE_DIR" "$target_dir")"
  echo "Building wasmsh-browser target=$target (profile=dist)"
  "$WASM_PACK_BIN" build \
    --target "$target" \
    --profile dist \
    --no-opt \
    --mode no-install \
    --out-dir "$out_arg" \
    "$CRATE_DIR" \
    --locked
done

# All three wasm-bindgen JS targets share the exact same WASM module.
# Verify pre-opt byte identity, then run wasm-opt -Os once instead of 3x.
base_wasm="$OUT_DIR/bundler/wasmsh_browser_bg.wasm"
test -f "$base_wasm"
for target in web nodejs; do
  target_wasm="$OUT_DIR/$target/wasmsh_browser_bg.wasm"
  test -f "$target_wasm"
  if ! cmp -s "$base_wasm" "$target_wasm"; then
    echo "pre-opt WASM differs between bundler and $target; refusing to share a single wasm-opt pass" >&2
    exit 1
  fi
done

opt_dir="$(mktemp -d)"
trap 'rm -rf "$opt_dir"' EXIT
opt_wasm="$opt_dir/wasmsh_browser_bg.wasm"
echo "Optimizing shared WASM once with wasm-opt -Os"
"$WASM_OPT_BIN" \
  -Os \
  --enable-bulk-memory \
  --enable-mutable-globals \
  --enable-sign-ext \
  --enable-nontrapping-float-to-int \
  "$(native_path "$base_wasm")" \
  -o "$(native_path "$opt_wasm")"

for target in bundler web nodejs; do
  cp "$opt_wasm" "$OUT_DIR/$target/wasmsh_browser_bg.wasm"
done

node "$REPO_ROOT/tools/standalone/verify-package.mjs" "$OUT_DIR"
echo "Standalone package targets verified in $OUT_DIR"
