#!/usr/bin/env bash
# Offline verification suite for install.sh:
# - b3sum + cosign, b3sum-only warning, cosign-only, neither fails closed
# - tampered archive fails BLAKE3, missing digest fails, cosign failure aborts
# - download host down fails closed with zero GitHub calls
# - latest.json, --pre (latest-prerelease.json), --version, --with, --dry-run
# - Linux glibc >= 2.34 pass, < 2.34 fail (getconf + ldd fallback), macOS x86_64 rejected
# - trusted bin_dir permissions (non-group/world-writable, 0755 regular files, no symlinks)
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
INSTALLER="$ROOT/install.sh"
PASS=0

absent() {
    if grep -q "$@"; then
        echo "FAIL: unexpected match: $*" >&2
        exit 1
    fi
}

# Build real .tar.xz fixtures once into a temporary fixture directory so tar -xJf
# is exercised end-to-end across all test cases.
FIXTURES=$(mktemp -d)
trap 'rm -rf "$FIXTURES"' EXIT

build_fixtures_for_target() {
    local target="$1"
    local stage="$FIXTURES/stage-$target"
    local out="$FIXTURES/files-$target"
    mkdir -p "$stage" "$out"

    local pair pkg bin archive
    for pair in \
        kleya-cli:kleya \
        kleya-daemon:kleyad \
        space-daemon:kleya-spaced \
        node-daemon:kleya-noded \
        kleya-node-aws:kleya-node-aws \
        kleya-enroll-aws:kleya-enroll-aws; do
        pkg="${pair%%:*}"
        bin="${pair#*:}"
        mkdir -p "$stage/${pkg}-${target}"
        printf '#!/bin/sh\necho %s fixture\n' "$bin" > "$stage/${pkg}-${target}/${bin}"
        chmod 0755 "$stage/${pkg}-${target}/${bin}"
        archive="${pkg}-${target}.tar.xz"
        COPYFILE_DISABLE=1 tar -cJf "$out/$archive" -C "$stage" "${pkg}-${target}/${bin}"
    done

    # Generate deterministic 64-hex digests using sha256 (matching our b3sum stub).
    (
        cd "$out"
        for f in *.tar.xz; do
            if command -v sha256sum >/dev/null 2>&1; then
                sha256sum "$f"
            else
                shasum -a 256 "$f"
            fi
        done | awk '{printf "%s  %s\n", tolower($1), $2}' > blake3.sum
    )
}

build_fixtures_for_target "x86_64-unknown-linux-gnu"
build_fixtures_for_target "aarch64-apple-darwin"

file_mode() {
    python3 -c 'import os, sys; print(oct(os.lstat(sys.argv[1]).st_mode & 0o777)[2:])' "$1"
}

run_case() {
    local name=$1
    local b3mode=$2       # ok | none
    local cosign=$3       # ok | fail | none
    local dl=$4           # up | down | tamper | missing-sum
    local os_arch=$5      # linux-x86_64 | darwin-arm64 | darwin-x86_64
    local glibc_mode=$6   # 2.34 | 2.33 | ldd-2.35 | ldd-2.31 | none
    local expect=$7       # ok | fail
    shift 7

    local sandbox bin log home status target
    sandbox=$(mktemp -d)
    bin="$sandbox/bin"
    log="$sandbox/calls"
    home="$sandbox/home"
    mkdir -p "$bin" "$home"
    : > "$log"

    case "$os_arch" in
        linux-x86_64)
            target="x86_64-unknown-linux-gnu"
            printf '#!/bin/sh\n[ "$1" = "-s" ] && printf Linux || printf x86_64\n' > "$bin/uname"
            ;;
        darwin-arm64)
            target="aarch64-apple-darwin"
            printf '#!/bin/sh\n[ "$1" = "-s" ] && printf Darwin || printf arm64\n' > "$bin/uname"
            ;;
        darwin-x86_64)
            target="x86_64-apple-darwin"
            printf '#!/bin/sh\n[ "$1" = "-s" ] && printf Darwin || printf x86_64\n' > "$bin/uname"
            ;;
    esac

    printf '#!/bin/sh\nprintf 1000\n' > "$bin/id"

    case "$glibc_mode" in
        2.34)
            printf '#!/bin/sh\nprintf "glibc 2.34\\n"\n' > "$bin/getconf"
            ;;
        2.33)
            printf '#!/bin/sh\nprintf "glibc 2.33\\n"\n' > "$bin/getconf"
            ;;
        ldd-2.35)
            printf '#!/bin/sh\nprintf "ldd (Ubuntu GLIBC 2.35-0ubuntu3.8) 2.35\\n"\n' > "$bin/ldd"
            ;;
        ldd-2.31)
            printf '#!/bin/sh\nprintf "ldd (Debian GLIBC 2.31-13) 2.31\\n"\n' > "$bin/ldd"
            ;;
        none)
            ;;
    esac

    cat > "$bin/curl" <<'EOS'
#!/bin/sh
printf 'curl %s\n' "$*" >> "$CALL_LOG"
out=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift 2 ;;
        --proto) shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
if [ "$DL" = down ]; then
    case "$url" in
        https://dl.kleya.dev/*) exit 22 ;;
    esac
fi
case "$url" in
    https://dl.kleya.dev/latest.json)
        printf '{"version":"1.2.3","publishedAt":"2026-12-22T00:00:00Z"}\n'
        exit 0
        ;;
    https://dl.kleya.dev/latest-prerelease.json)
        printf '{"version":"0.1.0-rc.7","publishedAt":"2026-12-22T00:00:00Z"}\n'
        exit 0
        ;;
    *.sigstore.bundle)
        printf '{"mediaType":"application/vnd.dev.sigstore.bundle.v0.3+json"}\n' > "$out"
        exit 0
        ;;
    */blake3.sum)
        if [ "$DL" = missing-sum ]; then
            grep -v 'kleya-daemon-' "$FIXTURE_DIR/blake3.sum" > "$out"
        else
            cp "$FIXTURE_DIR/blake3.sum" "$out"
        fi
        exit 0
        ;;
    *.tar.xz)
        base=$(basename "$url")
        if [ "$DL" = tamper ] && [ "$base" = "kleya-cli-${TEST_TARGET}.tar.xz" ]; then
            printf 'tampered-bytes' > "$out"
        else
            cp "$FIXTURE_DIR/$base" "$out"
        fi
        exit 0
        ;;
    *)
        exit 22
        ;;
esac
EOS

    if [ "$b3mode" = ok ]; then
        cat > "$bin/b3sum" <<'EOS'
#!/bin/sh
printf 'b3sum %s\n' "$*" >> "$CALL_LOG"
if command -v sha256sum >/dev/null 2>&1; then
    exec sha256sum "$@"
else
    exec /usr/bin/shasum -a 256 "$@"
fi
EOS
    fi

    if [ "$cosign" != none ]; then
        cat > "$bin/cosign" <<'EOS'
#!/bin/sh
printf 'cosign %s\n' "$*" >> "$CALL_LOG"
[ "$COSIGN" = fail ] && exit 1
exit 0
EOS
    fi

    # Expose only the exact minimal tools install.sh needs, preventing host b3sum/cosign/gh
    # from leaking into isolated test cases.
    for tool in bash sh env grep sed cut tr mkdir rm mv cp chmod ls mktemp dirname basename cat head sort awk tar xz xzcat timeout sha256sum shasum; do
        src=$(command -v "$tool" 2>/dev/null || true)
        if [ -n "$src" ] && [ ! -e "$bin/$tool" ]; then
            ln -s "$src" "$bin/$tool"
        fi
    done
    chmod +x "$bin"/curl "$bin"/uname "$bin"/id "$bin"/b3sum "$bin"/cosign "$bin"/getconf "$bin"/ldd 2>/dev/null || true

    set +e
    PATH="$bin" HOME="$home" CALL_LOG="$log" COSIGN="$cosign" DL="$dl" \
        FIXTURE_DIR="$FIXTURES/files-$target" TEST_TARGET="$target" \
        bash "$INSTALLER" "$@" >"$sandbox/out" 2>"$sandbox/err"
    status=$?
    set -e

    case "$expect" in
        ok)
            if [ "$status" -ne 0 ]; then
                echo "FAIL: $name expected exit 0 (got $status)" >&2
                cat "$sandbox/out" >&2
                cat "$sandbox/err" >&2
                exit 1
            fi
            ;;
        fail)
            if [ "$status" -eq 0 ]; then
                echo "FAIL: $name expected non-zero exit (got 0)" >&2
                cat "$sandbox/out" >&2
                exit 1
            fi
            if [ -e "$home/.local/bin/kleya" ] || [ -e "$home/.local/bin/kleyad" ]; then
                echo "FAIL: $name left binaries installed after failure" >&2
                exit 1
            fi
            ;;
    esac

    case "$name" in
        b3sum-and-cosign)
            test -f "$home/.local/bin/kleya" && test ! -L "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad" && test ! -L "$home/.local/bin/kleyad"
            [ "$(file_mode "$home/.local/bin/kleya")" = "755" ]
            [ "$(file_mode "$home/.local/bin/kleyad")" = "755" ]
            grep -Fq 'cosign verify-blob --bundle' "$log"
            grep -Fq -- '--certificate-identity https://github.com/antstanley/kleya/.github/workflows/release.yml@refs/tags/v1.2.3 --certificate-oidc-issuer https://token.actions.githubusercontent.com' "$log"
            grep -Fq 'releases/v1.2.3/blake3.sum.sigstore.bundle' "$log"
            grep -Fq 'releases/v1.2.3/kleya-cli-x86_64-unknown-linux-gnu.tar.xz.sigstore.bundle' "$log"
            grep -Fq 'releases/v1.2.3/kleya-daemon-x86_64-unknown-linux-gnu.tar.xz.sigstore.bundle' "$log"
            grep -Fq 'b3sum ' "$log"
            absent 'do not authenticate' "$sandbox/err"
            absent -E '^curl .*(github\.com|api\.github\.com)' "$log"
            absent '^gh ' "$log" ;;
        b3sum-only-warns)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            grep -Fq 'b3sum ' "$log"
            absent '^cosign ' "$log"
            absent 'sigstore.bundle' "$log"
            grep -Fq 'do not authenticate' "$sandbox/err"
            ;;
        cosign-only)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            grep -Fq 'cosign verify-blob' "$log"
            absent '^b3sum ' "$log"
            absent 'do not authenticate' "$sandbox/err"
            ;;
        neither-fails-closed)
            absent '^curl ' "$log"
            grep -Fq 'Neither b3sum nor cosign' "$sandbox/err"
            ;;
        tampered-archive-fails-blake3)
            grep -Fq 'BLAKE3 verification failed' "$sandbox/err"
            ;;
        missing-blake3-entry-fails)
            grep -Fq 'does not list a valid 64-hex digest' "$sandbox/err"
            ;;
        cosign-failure-aborts)
            grep -Fq 'cosign verify-blob' "$log"
            grep -Fq 'Sigstore signature verification failed' "$sandbox/err"
            ;;
        host-down-fails-closed)
            absent -E '^curl .*(github\.com|api\.github\.com|releases/download)' "$log"
            ;;
        latest-json)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            grep -Fq 'https://dl.kleya.dev/latest.json' "$log"
            grep -Fq 'https://dl.kleya.dev/releases/v1.2.3/kleya-cli-x86_64-unknown-linux-gnu.tar.xz' "$log"
            absent -E '^curl .*(github\.com|api\.github\.com)' "$log"
            ;;
        pre-latest-prerelease-json)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            grep -Fq 'https://dl.kleya.dev/latest-prerelease.json' "$log"
            grep -Fq 'https://dl.kleya.dev/releases/v0.1.0-rc.7/kleya-cli-x86_64-unknown-linux-gnu.tar.xz' "$log"
            ;;
        version-with-companions)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            test -f "$home/.local/bin/kleya-spaced"
            test -f "$home/.local/bin/kleya-node-aws"
            test ! -e "$home/.local/bin/kleya-noded"
            test ! -e "$home/.local/bin/kleya-enroll-aws"
            grep -Fq 'releases/v0.1.0-rc.7/space-daemon-aarch64-apple-darwin.tar.xz' "$log"
            grep -Fq 'releases/v0.1.0-rc.7/kleya-node-aws-aarch64-apple-darwin.tar.xz' "$log"
            ;;
        with-all)
            for b in kleya kleyad kleya-spaced kleya-noded kleya-node-aws kleya-enroll-aws; do
                test -f "$home/.local/bin/$b" && test ! -L "$home/.local/bin/$b"
            done
            ;;
        glibc-2.34-pass|glibc-ldd-2.35-pass)
            test -f "$home/.local/bin/kleya"
            test -f "$home/.local/bin/kleyad"
            ;;
        glibc-2.33-fail|glibc-ldd-2.31-fail)
            absent '^curl ' "$log"
            grep -Fq 'require glibc >= 2.34' "$sandbox/err"
            ;;
        darwin-x86_64-rejected)
            absent '^curl ' "$log"
            grep -Fq 'macOS x86_64 (Intel) is not supported' "$sandbox/err"
            ;;
        dry-run)
            test ! -e "$home/.local/bin/kleya"
            absent '^curl ' "$log"
            grep -Fq 'space-daemon-x86_64-unknown-linux-gnu.tar.xz' "$sandbox/out"
            ;;
    esac

    rm -rf "$sandbox"
    PASS=$((PASS + 1))
    printf 'ok %d - %s\n' "$PASS" "$name"
}

#        name                           b3    cosign dl          os_arch        glibc    expect args...
run_case b3sum-and-cosign               ok    ok     up          linux-x86_64   2.34     ok     --version v1.2.3
run_case b3sum-only-warns               ok    none   up          linux-x86_64   2.34     ok     --version v1.2.3
run_case cosign-only                    none  ok     up          linux-x86_64   2.34     ok     --version v1.2.3
run_case neither-fails-closed           none  none   up          linux-x86_64   2.34     fail   --version v1.2.3
run_case tampered-archive-fails-blake3  ok    ok     tamper      linux-x86_64   2.34     fail   --version v1.2.3
run_case missing-blake3-entry-fails     ok    ok     missing-sum linux-x86_64   2.34     fail   --version v1.2.3
run_case cosign-failure-aborts          ok    fail   up          linux-x86_64   2.34     fail   --version v1.2.3
run_case host-down-fails-closed         ok    ok     down        linux-x86_64   2.34     fail   --version v1.2.3
run_case latest-json                    ok    ok     up          linux-x86_64   2.34     ok
run_case pre-latest-prerelease-json     ok    ok     up          linux-x86_64   2.34     ok     --pre
run_case version-with-companions        ok    ok     up          darwin-arm64   none     ok     --version 0.1.0-rc.7 --with spaces,aws
run_case with-all                       ok    ok     up          linux-x86_64   2.34     ok     --version v1.2.3 --with all
run_case glibc-2.34-pass                ok    ok     up          linux-x86_64   2.34     ok     --version v1.2.3
run_case glibc-2.33-fail                ok    ok     up          linux-x86_64   2.33     fail   --version v1.2.3
run_case glibc-ldd-2.35-pass            ok    ok     up          linux-x86_64   ldd-2.35 ok     --version v1.2.3
run_case glibc-ldd-2.31-fail            ok    ok     up          linux-x86_64   ldd-2.31 fail   --version v1.2.3
run_case darwin-x86_64-rejected         ok    ok     up          darwin-x86_64  none     fail   --version v1.2.3
run_case dry-run                        ok    ok     up          linux-x86_64   2.34     ok     --version v1.2.3 --with spaces --dry-run

[ "$PASS" -eq 18 ]
printf '1..%d\n' "$PASS"
