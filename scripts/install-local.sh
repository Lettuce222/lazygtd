#!/bin/sh
# Build origin/main of this repository and install it as the lazygtd on PATH.
#
#   scripts/install-local.sh [--force]
#
# Always builds main, never the branch of the checkout it runs from, so
# workers on different branches do not overwrite each other's builds. The
# source is exported from origin/main into a cache directory; no checkout or
# worktree is changed. The build is stamped with LAZYGTD_LOCAL_BUILD, so
# `lazygtd --version` prints `<version>+main.<commit>` and the startup release
# check leaves it alone (`lazygtd update` still switches back to a release).
#
# Environment:
#   LAZYGTD_INSTALL_DEST   install path (default: ~/.local/bin/lazygtd)
#   LAZYGTD_INSTALL_CACHE  source and target cache (default: ~/.cache/lazygtd/install-local)
#   LAZYGTD_INSTALL_REMOTE remote to fetch main from (default: origin)
#   CARGO                  cargo to build with (default: rustup's ~/.cargo/bin/cargo
#                          if present, else cargo on PATH)
set -eu

force=0
case "${1-}" in
    "") ;;
    --force) force=1 ;;
    *) echo "usage: scripts/install-local.sh [--force]" >&2; exit 2 ;;
esac

fail() {
    echo "install-local: $*" >&2
    exit 1
}

repo=$(cd "$(dirname "$0")/.." && git rev-parse --show-toplevel) || fail "not inside a git checkout"
remote=${LAZYGTD_INSTALL_REMOTE:-origin}
dest=${LAZYGTD_INSTALL_DEST:-$HOME/.local/bin/lazygtd}
cache=${LAZYGTD_INSTALL_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/lazygtd/install-local}
cargo=${CARGO:-}
if [ -z "$cargo" ]; then
    # rustup's cargo honours rust-toolchain.toml; a version manager's shim may not.
    if [ -x "$HOME/.cargo/bin/cargo" ]; then cargo=$HOME/.cargo/bin/cargo; else cargo=cargo; fi
fi

git -C "$repo" fetch --quiet --tags "$remote" main || fail "could not fetch $remote main"
commit=$(git -C "$repo" rev-parse --verify "refs/remotes/$remote/main^{commit}") || fail "no $remote/main"
short=$(printf '%s' "$commit" | cut -c1-7)
build="main.$short"

version=$(git -C "$repo" show "$commit:Cargo.toml" |
    awk '/^name = "lazygtd"$/ { getline; if (sub(/^version = "/, "")) { sub(/"$/, ""); print; exit } }')
[ -n "$version" ] || fail "no lazygtd version in Cargo.toml at $short"
# CI stamps its own builds, so the manifest only provides a lower bound.
base=$version
version=$({
    printf 'v%s\n' "$base"
    git -C "$repo" tag --merged "$commit" --list 'v*'
} | awk '/^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/ { print substr($0, 2) }' |
    sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
version=${version:-$base}
expected="lazygtd $version+$build"

if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -f "$dest" ]; }; then
    fail "$dest is not a regular file; left it alone"
fi
if [ "$force" = 0 ] && [ -x "$dest" ] && [ "$("$dest" --version 2>/dev/null || true)" = "$expected" ]; then
    echo "install-local: $dest is already $expected"
    exit 0
fi

mkdir -p "$cache" "$(dirname "$dest")"
lock="$cache/lock"
waited=0
until mkdir "$lock" 2>/dev/null; do
    owner=$(cat "$lock/pid" 2>/dev/null || true)
    if [ -n "$owner" ] && ! kill -0 "$owner" 2>/dev/null; then
        rm -rf "$lock"
        continue
    fi
    [ "$waited" -lt 1800 ] || fail "another install-local holds $lock"
    [ "$waited" -gt 0 ] || echo "install-local: waiting for another install-local to finish" >&2
    sleep 1
    waited=$((waited + 1))
done
echo $$ > "$lock/pid"
staged=
trap 'rm -rf "$lock"; [ -z "$staged" ] || rm -f "$staged"' EXIT
trap 'exit 1' HUP INT TERM

src="$cache/src"
rm -rf "$src"
mkdir -p "$src"
git -C "$repo" archive "$commit" | tar -x -C "$src" || fail "could not export $short"

if [ "$version" != "$base" ]; then
    for file in "$src/Cargo.toml" "$src/Cargo.lock"; do
        awk -v version="$version" '
            /^name = "lazygtd"$/ { print; getline; $0 = "version = \"" version "\""; found++ }
            { print }
            END { if (found != 1) exit 1 }
        ' "$file" > "$file.tmp" || fail "could not stamp $file"
        mv "$file.tmp" "$file"
    done
fi

echo "install-local: building $build ($version)" >&2
(cd "$src" && CARGO_TARGET_DIR="$cache/target" LAZYGTD_LOCAL_BUILD="$build" "$cargo" build --release --locked --quiet) ||
    fail "cargo build failed for $short"

built="$cache/target/release/lazygtd"
[ "$("$built" --version)" = "$expected" ] || fail "built binary does not print $expected"

staged=$(mktemp "$(dirname "$dest")/.lazygtd-install-local.XXXXXX")
cp "$built" "$staged"
chmod 0755 "$staged"
mv -f "$staged" "$dest"
staged=
echo "install-local: installed $expected to $dest"
