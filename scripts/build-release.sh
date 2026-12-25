#!/usr/bin/env bash
# Static (musl) release binary: target/<arch>-unknown-linux-musl/release/teamrouter.
#
#   scripts/build-release.sh                             for this machine
#   scripts/build-release.sh aarch64-unknown-linux-musl  for the other architecture, which cannot be run here
#   scripts/build-release.sh [target] -- <cargo arguments>
#
# Nothing is installed: the musl standard library, a musl-gcc wrapper (for the C parts: ring, SQLite) and, for the other
# architecture, a C compiler (zig) are kept inside this project, in tmp/musl. The release workflow runs this same script.
# On a machine where `rustup target add x86_64-unknown-linux-musl` and musl-gcc are available,
# `cargo build --release --target x86_64-unknown-linux-musl` gives the same result.
set -euo pipefail
unset TC_LANE CARGO_TARGET_DIR # the binary is looked for in target/
cd "$(dirname "$0")/.."
host=$(uname -m)
target=$host-unknown-linux-musl
case "${1:-}" in *-unknown-linux-musl) target=$1; shift ;; esac
if [ "${1:-}" = -- ]; then shift; fi
arch=${target%%-*}
case "$arch" in x86_64 | aarch64) ;; *) echo "no release is built for $target" >&2; exit 2 ;; esac
musl_version=1.2.5
musl_sha256=a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4
zig_version=0.16.0
zig_sha256=70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00
dir=$PWD/tmp/musl
dl=$dir/dl
mkdir -p "$dl"

# The name of a distrobox container that has the compiler, when this machine has none.
box=${TC_BUILD_BOX:-}

in_box() { # run a command where the compiler is (the container, or here if already inside / no distrobox)
  if [ -f /run/.containerenv ] || [ -z "$box" ]; then "$@"; return; fi
  # A clean environment: distrobox puts it on a command line that `ps` shows.
  env -i HOME="$HOME" USER="${USER:-}" PATH="$PATH" SHELL=/bin/bash XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-}" \
    XDG_DATA_HOME="$HOME/.local/share" XDG_CONFIG_HOME="$HOME/.config" \
    distrobox enter --no-workdir "$box" -- "$@"
}

settings=()
fetch() { # <file> <sha256> <url>...   from the first place that has the file with this checksum
  local file=$1 sha256=$2 url
  shift 2
  if [ -f "$file" ] && echo "$sha256  $file" | sha256sum -c --status; then return; fi
  for url in "$@"; do
    curl -sSfL --connect-timeout 15 --max-time 300 -o "$file.part" "$url" || continue
    if echo "$sha256  $file.part" | sha256sum -c --quiet; then mv "$file.part" "$file"; return; fi
  done
  echo "cannot get $(basename "$file") from any of: $*" >&2
  exit 1
}

rustc=$(in_box bash -lc '. "$HOME/.cargo/env" 2>/dev/null; cd "$1"; rustc --print sysroot; rustc --version | cut -d" " -f2' _ "$PWD" | tr -d '\r')
sysroot=$(sed -n 1p <<<"$rustc")
version=$(sed -n 2p <<<"$rustc")

if [ "$arch" = "$host" ]; then
  if [ ! -x "$dir/bin/musl-gcc" ]; then
    tarball=$dl/musl-$musl_version.tar.gz
    # musl's own site is one small server. The others keep the same file for their packages.
    fetch "$tarball" "$musl_sha256" \
      "https://musl.libc.org/releases/musl-$musl_version.tar.gz" \
      "https://sources.buildroot.net/musl/musl-$musl_version.tar.gz" \
      "https://deb.debian.org/debian/pool/main/m/musl/musl_$musl_version.orig.tar.gz"
    rm -rf "$dl/src" && mkdir "$dl/src" && tar xzf "$tarball" -C "$dl/src" --strip-components=1
    in_box bash -c 'cd "$1" && ./configure --prefix="$2" --syslibdir="$2/lib" --disable-shared >/dev/null && make -j4 >/dev/null && make install >/dev/null' _ "$dl/src" "$dir"
  fi
  cc=$dir/bin/musl-gcc
  # musl-gcc compiles the C parts but does not link: its specs add a dynamic loader to rustc's -static-pie, and the
  # result would run only where tmp/musl exists. rustc brings musl's startup files and libc.a itself.
  linker=${TC_LINKER:-cc}
  link=
else
  [ "$host" = x86_64 ] || { echo "cross builds start from x86_64" >&2; exit 2; }
  zig=$dir/zig-$zig_version
  if [ ! -x "$zig/zig" ]; then
    tarball=$dl/zig-$zig_version.tar.xz
    fetch "$tarball" "$zig_sha256" "https://ziglang.org/download/$zig_version/zig-x86_64-linux-$zig_version.tar.xz"
    rm -rf "$zig" && mkdir "$zig" && tar xJf "$tarball" -C "$zig" --strip-components=1
  fi
  # zig names its targets without a vendor, and cc-rs adds the name as rustc has it.
  cc=$dir/bin/$arch-musl-cc
  mkdir -p "$dir/bin"
  cat > "$cc" <<EOF
#!/usr/bin/env bash
args=()
for a in "\$@"; do case "\$a" in --target=*) ;; *) args+=("\$a") ;; esac; done
export ZIG_GLOBAL_CACHE_DIR="$dir/zig-cache" ZIG_LOCAL_CACHE_DIR="$dir/zig-cache"
exec "$zig/zig" cc -target $arch-linux-musl "\${args[@]}"
EOF
  cat > "$dir/bin/$arch-musl-ar" <<EOF
#!/bin/sh
exec "$zig/zig" ar "\$@"
EOF
  chmod +x "$cc" "$dir/bin/$arch-musl-ar"
  # Not as a variable: scripts/cargo.sh passes on few of them.
  settings=(--config "env.AR_${target//-/_}='$dir/bin/$arch-musl-ar'")
  # The linker rustc ships, with the startup files and libc.a it brings.
  linker=rust-lld
  link=" -C linker-flavor=ld.lld -C link-self-contained=yes"
fi

flags=()
if [ ! -d "$sysroot/lib/rustlib/$target" ]; then
  root=$dir/sysroot-$version
  if [ ! -d "$root/lib/rustlib/$target" ]; then
    name=rust-std-$version-$target
    for f in "$name.tar.xz" "$name.tar.xz.sha256"; do
      [ -f "$dl/$f" ] || curl -sSfL -o "$dl/$f" "https://static.rust-lang.org/dist/$f"
    done
    (cd "$dl" && sha256sum -c --quiet "$name.tar.xz.sha256")
    rm -rf "$dl/std" && mkdir -p "$root" "$dl/std"
    tar xJf "$dl/$name.tar.xz" -C "$dl/std" --strip-components=1
    cp -r "$dl/std/rust-std-$target/lib" "$root/"
    rm -rf "$dl/std"
  fi
  flags=(--sysroot "$root")
fi

name=${target//-/_}
# The paths of this machine have no place in a program that others get.
flags+=("--remap-path-prefix=$HOME/.cargo/registry/src=" "--remap-path-prefix=$PWD/=")
export "CARGO_TARGET_${name^^}_RUSTFLAGS=${flags[*]} -C target-feature=+crt-static$link"
export "CC_$name=$cc"
export "CARGO_TARGET_${name^^}_LINKER=$linker"
# One heavy build at a time on the development machine; elsewhere just cargo.
cargo=(cargo)
dcargo=${DCARGO:-$HOME/.local/bin/dcargo}
if [ -x "$dcargo" ]; then cargo=("$dcargo"); if [ -x scripts/cargo.sh ]; then cargo=(scripts/cargo.sh); fi; fi
"${cargo[@]}" build --release --locked --target "$target" "${settings[@]}" "$@"
binary=target/$target/release/teamrouter
if readelf -l "$binary" 2>/dev/null | grep -q INTERP; then
  echo "$binary is not static" >&2
  exit 1
fi
# The one way to point the updater elsewhere is for debug builds (src/updater/source.rs).
if grep -qa TC_TEST_UPDATE_PORT "$binary"; then
  echo "$binary has the test switch of the updater" >&2
  exit 1
fi
ls -l "$binary"
