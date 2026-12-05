#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
export LC_ALL=C

/usr/bin/python3 scripts/third-party-notices.py --check-licences cargo
/usr/bin/python3 scripts/third-party-notices.py cargo >/dev/null

cargo fmt --check
cargo clippy --release --all-targets -- -D warnings
CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true cargo test --release

fail() {
    echo "$1" >&2
    exit 1
}

names() {
    awk '{ print $1 }' | sort -u | tr '\n' ' '
}

boundary() {
    crate=$1
    members=$2
    forbidden=$3
    tree=$(cargo tree --prefix none --all-features -p "$crate")
    actual=$(printf '%s\n' "$tree" | awk -v crate="$crate" '$3 ~ /^\(\// && $1 != crate' | names)
    [ "$actual" = "$members" ] || fail "$crate depends on workspace crates: $actual(allowed: $members)"
    outside=$(printf '%s\n' "$tree" | awk -v pattern="$forbidden" '$1 ~ pattern' | names)
    [ -z "$outside" ] || fail "$crate must not depend on: $outside"
}

screen='^(gpui|objc2|block2)'
engine='^alacritty'

boundary fief-core "" "$screen|$engine"
boundary fief-external "fief-core " "$screen|$engine"
boundary fief-model "fief-core fief-external " "$screen|$engine"
boundary fief-host "fief-core fief-external " "$screen"
boundary fief-app "fief-core fief-external fief-model " "$engine"

tree=$(cargo tree --prefix none --all-features --depth 1 -p fief-core)
direct=$(printf '%s\n' "$tree" | awk '$1 != "fief-core"' | names)
[ "$direct" = "postcard serde " ] || fail "fief-core depends on: $direct(allowed: postcard serde)"
