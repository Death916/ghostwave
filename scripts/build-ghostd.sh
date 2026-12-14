#!/usr/bin/env bash
# Build static musl ghostd binaries into assets/.
#
# Why static musl: NixOS remotes have no /lib64 dynamic loader, so the
# daemon must be a self-contained static binary to run from ~/.cache
# after an ssh-stdin upload with zero installation.
#
# Primary path (any distro with rustup): two commands.
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
#   cargo build --release --target <target>   (with the flags below)
# rustup's musl targets bundle musl libc + rust-lld, so no C toolchain
# is needed anywhere.
#
# NixOS path: nixpkgs rustc can't add targets, so this script falls back
# to the official prebuilt rustc + rust-std components + patchelf (the
# same components rustup uses). The components are the HOST's own arch
# (`uname -m`), since this path cannot cross-build. Needs one cold run to
# download ~190MB into ghostd/.toolchain and populate the sysroot; later
# runs reuse that cache. Requires: curl, tar, patchelf.
#
# Usage: bash scripts/build-ghostd.sh [x86_64|aarch64|both]  (default: both)
set -euo pipefail

RUST_VERSION="1.86.0"
RUST_DATE="2025-04-03"
DIST="https://static.rust-lang.org/dist/${RUST_DATE}"
# Toolchain cache lives IN the project (ghostd/.toolchain) — /tmp gets wiped,
# forcing a full 160MB re-download + patchelf pass on every fresh boot.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
WORK="$SCRIPT_DIR/../ghostd/.toolchain"

declare -A HASHES=(
  ["rustc-${RUST_VERSION}-x86_64-unknown-linux-gnu"]="4438b809ce4a083af31ed17aeeedcc8fc60ccffc0625bef1926620751b6989d7"
  ["cargo-${RUST_VERSION}-x86_64-unknown-linux-gnu"]="c5c1590f7e9246ad9f4f97cfe26ffa92707b52a769726596a9ef81565ebd908b"
  ["rust-std-${RUST_VERSION}-x86_64-unknown-linux-musl"]="8313c108da105181d27a5a0190ab46d1ac5b3e32bb5b2e7e0a41b7b5d353cba6"
  ["rust-std-${RUST_VERSION}-aarch64-unknown-linux-musl"]="4ce6d1e5ec3678311e08d3104e61266ac4a129bbef8d3083fe6cda7d92934e58"
  ["rust-std-${RUST_VERSION}-x86_64-unknown-linux-gnu"]="67be7184ea388d8ce0feaf7fdea46f1775cfc2970930264343b3089898501d37"
  ["rustc-${RUST_VERSION}-aarch64-unknown-linux-gnu"]="ccece9e59546d2e6ff3fc3b8f4b033aab21631c271eefbe814b3cbace6628c6e"
  ["cargo-${RUST_VERSION}-aarch64-unknown-linux-gnu"]="37156542b702e8b4ffd1c5c75017632582343e93ca378285cdc92196c85c77e3"
  ["rust-std-${RUST_VERSION}-aarch64-unknown-linux-gnu"]="176129577a5d560bbd94bcd2d24c0228bb495b73219df02556b4e4b4f0815bf7"
)

# The toolchain host triple is the machine this script runs on: the NixOS path
# cannot cross-build, so hardcoding x86_64 handed an aarch64 host a toolchain it
# could not execute.
host_triple() {
  case "$(uname -m)" in
    x86_64) echo "x86_64-unknown-linux-gnu" ;;
    aarch64|arm64) echo "aarch64-unknown-linux-gnu" ;;
    *) echo "unsupported host arch $(uname -m)" >&2; return 1 ;;
  esac
}

fetch() { # name
  local f="$WORK/$1.tar.xz"
  if [ -z "${HASHES[$1]:-}" ]; then
    echo "no pinned sha256 for $1 — add it to HASHES in scripts/build-ghostd.sh" >&2
    return 1
  fi
  if [ ! -f "$f" ]; then
    mkdir -p "$WORK"
    # --retry + resume: a stalled connection used to hang the build forever.
    curl -sfL --retry 10 --retry-all-errors --retry-delay 2 --connect-timeout 15 \
      -C - "$DIST/$1.tar.xz" -o "$f"
  fi
  echo "${HASHES[$1]}  $f" | sha256sum -c - >/dev/null
}

rustup_build() { # target
  local target="$1"
  rustup target add "$target"
  local lld
  lld="$(command -v rust-lld || true)"
  if [ -z "$lld" ]; then
    lld="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | awk '/^host:/{print $2}')/bin/rust-lld"
  fi
  if [ ! -x "$lld" ]; then
    echo "rust-lld not found on PATH or in the sysroot ($lld)" >&2
    return 1
  fi
  (cd ghostd \
    && RUSTFLAGS="-C linker=$lld -C relocation-model=static" \
       cargo build --release --target "$target")
  local out="ghostd/target/$target/release/ghostd"
  cp "$out" "assets/ghostd-${target%%-*}"
  echo "built $out -> assets/ghostd-${target%%-*}"
}

nixos_setup() { # sets SYSROOT, CARGO_DIR
  local tc="$WORK/toolchain"
  local host
  host="$(host_triple)"
  local std="rust-std-${RUST_VERSION}-${host}"
  mkdir -p "$tc"
  SYSROOT="$tc/rustc-${RUST_VERSION}-${host}/rustc"
  CARGO_DIR="$tc/cargo-${RUST_VERSION}-${host}/cargo"
  # Toolchain already extracted + patchelf'd → reuse (skips the download
  # and the ~1min patchelf pass over hundreds of binaries). The guard is
  # a REAL run test: rustc --version fails if the rpath is broken. Host
  # std must be present too: rustc + cargo extract fine without it, but
  # then every crate fails with E0463 "can't find crate for `std`".
  if [ -x "$SYSROOT/bin/rustc" ] && [ -x "$CARGO_DIR/bin/cargo" ] \
     && [ -d "$SYSROOT/lib/rustlib/$host/lib" ] \
     && "$SYSROOT/bin/rustc" --version >/dev/null 2>&1; then
    echo "toolchain cached at $WORK — skipping extract/patchelf"
    return
  fi
  fetch "rustc-${RUST_VERSION}-${host}"
  fetch "cargo-${RUST_VERSION}-${host}"
  fetch "$std"
  tar -xf "$WORK/rustc-${RUST_VERSION}-${host}.tar.xz" -C "$tc"
  tar -xf "$WORK/cargo-${RUST_VERSION}-${host}.tar.xz" -C "$tc"
  tar -xf "$WORK/$std.tar.xz" -C "$tc"
  chmod -R u+w "$SYSROOT" "$CARGO_DIR"
  local interp rpath loader
  case "$host" in
    aarch64-unknown-linux-gnu) loader="ld-linux-aarch64.so.1" ;;
    *) loader="ld-linux-x86-64.so.2" ;;
  esac
  interp=$(ls /nix/store/*glibc*/lib/"$loader" 2>/dev/null | head -1)
  if [ -z "$interp" ]; then
    echo "no $loader in /nix/store — is this a NixOS box with glibc?" >&2
    return 1
  fi
  # rustc/cargo also dlopen zlib + libstdc++/libgcc_s, which live OUTSIDE
  # the glibc dir — without them the toolchain dies with
  # "libz.so.1: cannot open shared object file".
  local extra=""
  for lib in libz.so.1 libstdc++.so.6 libgcc_s.so.1; do
    extra="$extra:$(find /nix/store -maxdepth 3 -name "$lib" -printf '%h\n' -quit 2>/dev/null)"
  done
  rpath="$(dirname "$interp"):$SYSROOT/lib$extra"
  for f in $(find "$SYSROOT/bin" "$SYSROOT/lib" "$SYSROOT/libexec" \
                  "$SYSROOT/lib/rustlib/$host/bin" \
                  "$CARGO_DIR" -type f); do
    patchelf --set-interpreter "$interp" "$f" 2>/dev/null || true
    patchelf --add-rpath "$rpath" "$f" 2>/dev/null || true
  done
  # rustc only looks for std inside its own sysroot; the rust-std component
  # extracts as a sibling package, so copy its host rustlib in (same shape
  # as the musl targets below) or the first crate fails with E0463.
  cp -rL "$tc/$std/rust-std-$host/lib/rustlib/$host" "$SYSROOT/lib/rustlib/"
  chmod -R u+w "$SYSROOT/lib/rustlib/$host"
}

nixos_build() { # target
  local target="$1"
  local host std
  host="$(host_triple)"
  std="rust-std-${RUST_VERSION}-$target"
  fetch "$std"
  tar -xf "$WORK/$std.tar.xz" -C "$WORK"
  cp -rL "$WORK/$std/rust-std-$target/lib/rustlib/$target" "$SYSROOT/lib/rustlib/"
  chmod -R u+w "$SYSROOT/lib/rustlib/$target"
  local sc="$SYSROOT/lib/rustlib/$target/lib/self-contained"
  for a in libpthread.a libm.a libdl.a libutil.a librt.a; do
    ln -sf libc.a "$sc/$a"
  done
  ln -sf libunwind.a "$sc/libgcc_s.a"
  export PATH="$SYSROOT/bin:$CARGO_DIR/bin:$PATH"
  export RUSTC="$SYSROOT/bin/rustc"
  export RUSTFLAGS="-C relocation-model=static \
-C linker=$SYSROOT/lib/rustlib/$host/bin/rust-lld \
-L native=$SYSROOT/lib/rustlib/$target/lib/self-contained"
  local offline=()
  if [ "${GHOSTD_OFFLINE:-0}" = "1" ]; then
    offline=(--offline)
  fi
  (cd ghostd && cargo build --release --target "$target" ${offline[@]+"${offline[@]}"})
  cp "ghostd/target/$target/release/ghostd" "assets/ghostd-${target%%-*}"
  echo "built -> assets/ghostd-${target%%-*}"
}

cd "$(dirname "$0")/.."
if command -v rustup >/dev/null 2>&1; then
  case "${1:-both}" in
    x86_64) rustup_build x86_64-unknown-linux-musl ;;
    aarch64) rustup_build aarch64-unknown-linux-musl ;;
    *) rustup_build x86_64-unknown-linux-musl; rustup_build aarch64-unknown-linux-musl ;;
  esac
else
  echo "no rustup found — using the official-toolchain (NixOS) path"
  command -v patchelf >/dev/null || { echo "need patchelf"; exit 1; }
  nixos_setup
  case "${1:-both}" in
    x86_64) nixos_build x86_64-unknown-linux-musl ;;
    aarch64) nixos_build aarch64-unknown-linux-musl ;;
    *) nixos_build x86_64-unknown-linux-musl; nixos_build aarch64-unknown-linux-musl ;;
  esac
fi
