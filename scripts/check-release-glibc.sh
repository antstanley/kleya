#!/bin/sh
# check-release-glibc.sh — fail if a Linux binary of a release needs a newer
# glibc than the shell installer declares for it.
#
# The installer refuses a system whose glibc is older than the minimum it
# declares, which is `min-glibc-version` in the root Cargo.toml. That minimum
# is written by hand, so this checks it against the glibc symbol versions the
# built binaries actually require. The release workflow runs it on the
# artifacts it is about to publish.
#
# Usage:
#   check-release-glibc.sh DIR
#
# DIR holds kleya-cli-installer.sh and the kleya-cli-*-linux-gnu.tar.xz
# archives (target/distrib in the release workflow). Needs readelf, tar
# and xz.

set -eu

die() {
    echo "error: $*" >&2
    exit 1
}

# newer A B: succeed if glibc version A is newer than B, by major and minor.
newer() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        split(a, x, "."); split(b, y, ".")
        exit !((x[1] + 0 > y[1] + 0) || (x[1] + 0 == y[1] + 0 && x[2] + 0 > y[2] + 0))
    }'
}

# declared NAME: the minimum glibc the installer declares for archive NAME,
# from the first `check_glibc "2" "34"` after `_archive="NAME"`.
declared() {
    awk -v want="_archive=\"$1\"" '
        index($0, want) { found = 1; next }
        found && /check_glibc "[0-9]+" "[0-9]+"/ {
            split($0, f, "\""); print f[2] "." f[4]; exit
        }
        found && /_archive="/ { exit }
    ' "$installer"
}

# required BIN: the newest GLIBC_x.y version BIN needs. Only the version
# needs the loader enforces count: one whose every reference is weak (Rust's
# std probes newer functions that way) is flagged WEAK, and the loader runs
# the binary without it.
required() {
    readelf --version-info --wide "$1" |
        awk '/Name: GLIBC_[0-9]/ && !/Flags:.*WEAK/ {
            sub(/.*Name: GLIBC_/, ""); sub(/[^0-9.].*/, ""); print
        }' |
        sort -t. -k1,1n -k2,2n -k3,3n |
        tail -n 1
}

dir=${1:-}
[ -n "$dir" ] || die "usage: check-release-glibc.sh DIR"
installer="$dir/kleya-cli-installer.sh"
[ -f "$installer" ] || die "$installer not found"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

checked=0
failed=0
for archive in "$dir"/kleya-cli-*-linux-gnu.tar.xz; do
    [ -f "$archive" ] || continue
    name=$(basename "$archive")
    want=$(declared "$name")
    [ -n "$want" ] || die "the installer declares no minimum glibc for $name"
    mkdir "$work/$name"
    tar -xJf "$archive" -C "$work/$name"
    bin=$(find "$work/$name" -type f -name kleya | head -n 1)
    [ -n "$bin" ] || die "$name has no kleya executable"
    need=$(required "$bin")
    [ -n "$need" ] || die "found no GLIBC symbol versions in $name"
    if newer "$need" "$want"; then
        echo "FAIL $name needs GLIBC_$need; the installer declares $want" >&2
        failed=1
    else
        echo "ok   $name needs GLIBC_$need; the installer declares $want"
    fi
    checked=$((checked + 1))
done

[ "$checked" -gt 0 ] || die "no kleya-cli-*-linux-gnu.tar.xz archives in $dir"
if [ "$failed" -ne 0 ]; then
    die "raise min-glibc-version in Cargo.toml to what the binaries need, or build them against an older glibc"
fi
