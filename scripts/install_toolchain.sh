#!/bin/sh
set -eu
if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo 'usage: sh scripts/install_toolchain.sh <new-bin-directory>' >&2
    exit 2
fi
case "$1" in
    /*) destination=$1 ;;
    *) destination=$PWD/$1 ;;
esac
if [ -e "$destination" ] || [ -L "$destination" ]; then
    echo "choose a new toolchain directory: $destination" >&2
    exit 1
fi
cd "$(dirname "$0")/.."
config=llvm-config
if [ -n "${LLVM_SYS_231_PREFIX:-}" ]; then
    config=$LLVM_SYS_231_PREFIX/bin/llvm-config
fi
version=$("$config" --version 2>/dev/null || true)
case "$version" in
    23.1.*) ;;
    *) echo "expected LLVM 23.1.x at $config (PATH=$PATH), found ${version:-nothing}; set LLVM_SYS_231_PREFIX to the LLVM 23.1 installation" >&2; exit 1 ;;
esac
profile=${WINGS_PROFILE:-release}
case "$profile" in
    release) cargo_profile=release ;;
    debug) cargo_profile=dev ;;
    *) echo 'WINGS_PROFILE must be debug or release' >&2; exit 2 ;;
esac
cargo build --locked --target-dir target --profile "$cargo_profile" -p wings-compiler -p wings-runtime -p wings-lsp --bins --example wings_runtime
mkdir -p "$(dirname "$destination")"
stage=$(mktemp -d "$destination.tmp.XXXXXX")
trap 'rm -rf "$stage"' EXIT
for tool in wings wings-runtime wings-lsp; do
    install -m 755 "target/$profile/$tool" "$stage/$tool"
done
install -m 644 "target/$profile/examples/libwings_runtime.a" "$stage/libwings_runtime.a"
version=$("$stage/wings" --version)
for tool in wings-runtime wings-lsp; do
    if [ "$("$stage/$tool" --version)" != "$tool ${version#wings }" ]; then
        echo "version mismatch at $stage/$tool; rebuild the entire toolchain" >&2
        exit 1
    fi
done
mv "$stage" "$destination"
echo "Installed $version in $destination"
