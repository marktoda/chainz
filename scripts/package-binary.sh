#!/usr/bin/env bash
# Build the release binary for one target and pack it, with the README and
# licence, as chainz-TARGET.tar.gz. The name carries no version, so that
# releases/latest/download/chainz-TARGET.tar.gz always works.
#
#   scripts/package-binary.sh TARGET [OUT_DIR]    # OUT_DIR defaults to dist
#
# The machine must be able to run what it builds: the binary has to report
# the version in Cargo.toml before it is packed.
set -euo pipefail

target=${1:?usage: scripts/package-binary.sh TARGET [OUT_DIR]}
out=${2:-dist}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")/.."

cargo build --release --locked -p chainz --target "$target"
bin="${CARGO_TARGET_DIR:-target}/$target/release/chainz"

want="chainz $(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)"
got=$("$bin" --version)
[ "$got" = "$want" ] || {
  echo "$bin reports '$got', expected '$want'" >&2
  exit 1
}

# Linux binaries must run on any distribution, whatever its libc.
case $target in
  *-linux-*)
    if readelf --program-headers "$bin" | grep -q INTERP; then
      echo "$bin is not statically linked" >&2
      exit 1
    fi
    ;;
esac

work=$(mktemp -d "${TMPDIR:-/tmp}/chainz-package.XXXXXX")
trap 'rm -rf "$work"' EXIT
name="chainz-$target"
mkdir "$work/$name"
cp "$bin" README.md LICENSE "$work/$name/"
# COPYFILE_DISABLE: no ._* metadata files from macOS's tar.
COPYFILE_DISABLE=1 tar -czf "$out/$name.tar.gz" -C "$work" "$name"
echo "$out/$name.tar.gz"
