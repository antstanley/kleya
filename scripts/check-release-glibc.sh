#!/bin/sh
# check-release-glibc.sh — fail if any Linux release binary requires a newer
# non-WEAK GLIBC symbol version than MIN_GLIBC (default 2.34, the Amazon Linux
# 2023 floor), or if any of the 6 first-party binaries is missing for a target.
#
# Usage:
#   check-release-glibc.sh DIR [MIN_GLIBC]
#
# DIR holds *-linux-gnu.tar.xz release archives (e.g. dist-out in release.yml).
# Needs readelf, tar, and xz.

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

# bin_for_pkg PKG: executable filename inside PKG-<target>.tar.xz
# (matches RELEASE_BINARIES in crates/kleya-cli/src/update/release.rs).
bin_for_pkg() {
    case "$1" in
        kleya-cli)        echo "kleya" ;;
        kleya-daemon)     echo "kleyad" ;;
        node-daemon)      echo "kleya-noded" ;;
        space-daemon)     echo "kleya-spaced" ;;
        kleya-node-aws)   echo "kleya-node-aws" ;;
        kleya-enroll-aws) echo "kleya-enroll-aws" ;;
        *)                echo "$1" ;;
    esac
}

dir=${1:-}
want=${2:-2.34}
[ -n "$dir" ] || die "usage: check-release-glibc.sh DIR [MIN_GLIBC]"
[ -d "$dir" ] || die "directory not found: $dir"
case "$want" in
    *[!0-9.]*|""|.*|*.) die "invalid MIN_GLIBC version '$want' (expected X.Y, e.g. 2.34)" ;;
esac
if ! printf '%s\n' "$want" | grep -Eq '^[0-9]+\.[0-9]+$'; then
    die "invalid MIN_GLIBC version '$want' (expected X.Y, e.g. 2.34)"
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

EXPECTED_PKGS="kleya-cli kleya-daemon node-daemon space-daemon kleya-node-aws kleya-enroll-aws"

# Collect every unique Linux target present in DIR and check every *-linux-gnu.tar.xz archive.
targets=""
checked=0
failed=0

for archive in "$dir"/*-linux-gnu.tar.xz; do
    [ -f "$archive" ] || continue
    name=$(basename "$archive")
    stem=${name%.tar.xz}

    # Extract target triple (<arch>-unknown-linux-gnu) from archive stem.
    target=""
    pkg=""
    for candidate_target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
        case "$stem" in
            *-"$candidate_target")
                target="$candidate_target"
                pkg=${stem%-"$candidate_target"}
                break
                ;;
        esac
    done
    [ -n "$target" ] || die "unrecognized Linux target in archive name: $name"
    [ -n "$pkg" ] || die "missing package prefix in archive name: $name"

    case " $targets " in
        *" $target "*) ;;
        *) targets="${targets:+$targets }$target" ;;
    esac

    bin_name=$(bin_for_pkg "$pkg")
    member="${pkg}-${target}/${bin_name}"
    mkdir -p "$work/$name"
    tar -xJf "$archive" -C "$work/$name" "$member" || die "$name does not contain $member"
    bin="$work/$name/$member"
    [ -f "$bin" ] || die "$name has no $bin_name executable at $member"

    need=$(required "$bin")
    [ -n "$need" ] || die "found no GLIBC symbol versions in $name ($bin_name)"
    if newer "$need" "$want"; then
        echo "FAIL $name ($bin_name) needs GLIBC_$need; maximum allowed is $want" >&2
        failed=1
    else
        echo "ok   $name ($bin_name) needs GLIBC_$need (<= $want)"
    fi
    checked=$((checked + 1))
done

[ "$checked" -gt 0 ] || die "no *-linux-gnu.tar.xz archives found in $dir"

# Ensure all 6 first-party binary archives are present for every Linux target found.
for target in $targets; do
    for pkg in $EXPECTED_PKGS; do
        expected_archive="${pkg}-${target}.tar.xz"
        if [ ! -f "$dir/$expected_archive" ]; then
            echo "FAIL missing expected release archive: $expected_archive" >&2
            failed=1
        fi
    done
done

if [ "$failed" -ne 0 ]; then
    die "glibc check failed: ensure all 6 Linux binaries exist and require at most GLIBC_$want"
fi
