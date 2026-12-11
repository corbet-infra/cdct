#!/usr/bin/env bash
# The files of a cdct release, made by the release run (`ccid release build`; the tests ran on the commit):
#   cdct-v<version>-x86_64-unknown-linux-musl       the conductor, daemon and command line, as one static executable (musl, linked by the
#                                                   toolchain's own rust-lld)
#   cdct-tray-v<version>-x86_64-unknown-linux-gnu   the tray client (feature `tray`), dynamic against glibc: winit opens the Wayland and
#                                                   xkbcommon libraries at run time, so it cannot be static
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CCID_RELEASE_DIR:?run by ccid release build}"
: "${CCID_RELEASE_VERSION:?run by ccid release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages and C objects: map every local prefix to a neutral one, so the binaries name no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo"
cargo build --locked --release --target "$target" --bin cdct

out="$CCID_RELEASE_DIR/cdct-v${CCID_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/cdct" "$out"
# The release must be a static binary that runs anywhere, and it must answer with the released version.
file -b "$out" | grep -q 'static' || { echo "cdct is not statically linked: $(file -b "$out")" >&2; exit 1; }
[ "$(env -i "$out" --version)" = "cdct $CCID_RELEASE_VERSION" ] || { echo "cdct --version does not name $CCID_RELEASE_VERSION" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in the binary" >&2; exit 1; fi

# The tray client: the C compiler and linker come from a pinned nixpkgs (substituted, never built), which makes a glibc build that needs nothing else
gnu=x86_64-unknown-linux-gnu
nixpkgs='github:NixOS/nixpkgs/ffb3c9b700e759be2ef13237c9d8f953b32a1e46'
gcc=$(nix build --no-link --print-out-paths "$nixpkgs#gcc" | grep -v -- '-man$' | head -n 1)
export PATH="$gcc/bin:$PATH"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$gcc/bin/gcc"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C strip=symbols ${remap[*]}"
cargo build --locked --release --target "$gnu" --features tray --bin cdct-tray
tray="$CCID_RELEASE_DIR/cdct-tray-v${CCID_RELEASE_VERSION}-$gnu"
install -m 0755 "$CARGO_TARGET_DIR/$gnu/release/cdct-tray" "$tray"
# The tray takes no arguments: it opens the display first. Without one it must get as far as the window system and say so, which proves it loads and runs.
readelf -d "$tray" | grep -q 'NEEDED.*libc\.so\.6' || { echo "cdct-tray is not a glibc build" >&2; exit 1; }
started=$(env -i "$tray" 2>&1 || true)
grep -q 'WAYLAND_DISPLAY' <<<"$started" || { echo "cdct-tray does not start: $started" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$tray"; then echo "a build path is left in cdct-tray" >&2; exit 1; fi
