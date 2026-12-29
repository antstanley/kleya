#!/usr/bin/env bash
# Measures what a shared build cache for Spaces would save, as the change spec
# .specs/changes/2026-12-26-spaces_cache.md asks. The results are there under "Measurements".
#
#   cache-bench.sh setup                     fetch projects and tools, needs the network
#   cache-bench.sh install [TOOL...]         row 1: installs with an empty and a restored cache
#   cache-bench.sh mount [TOOL...]           row 2: the same with the project in $MOUNT_DIR
#   cache-bench.sh seed [same|recent|older]  row 3: fill the directories of sccache, once
#   cache-bench.sh compiled PLACE CASE...    row 3: PLACE is local or mount. CASE is none, empty,
#                                            same (restored from a build of the same commit in
#                                            another directory), same-path, recent
#                                            or older
#   cache-bench.sh edits                     row 4: rebuilds after edits, with and without the
#                                            caching of incremental crates
#   cache-bench.sh restore-all               row 5: all directories at once
#   cache-bench.sh capture                   row 6: a capture alone, and what it costs a build
#   cache-bench.sh sizes                     row 7: files, bytes and 8 MiB objects
#   cache-bench.sh summary                   median and range of everything measured so far
#
# Run nothing else on the host meanwhile. Each command adds to $BENCH_DIR/results.tsv.
#
#   BENCH_DIR   where everything goes, on the disk that has ~/.cache. Default /var/tmp/cache-bench
#   MOUNT_DIR   directory inside a mounted Space for rows 2 and 3. It must be ignored by Git and
#               by the Space (below target/), and is emptied
#   RUNS        runs of each case, default 3
#   BUILD_ARGS  what cargo builds, default --workspace. target/ then takes 3.5 GiB
#   PROC_MACROS 0 leaves procedural macros out of the directory of sccache, default 1
#   INCREMENTAL 1 builds as most projects do. Default 0, as in this repository
#   ALLOW_INCREMENTAL  SCCACHE_ALLOW_INCREMENTAL of rows 3 and 4, default 1
#   OLDER       commit for the case "older", default: the last one a week before HEAD
#   RECENT      commit for the case "recent", default: the last one three days before HEAD
#   STANDIN_URL public object in the region of the host. A restore reads as many bytes from it
#               as the directory has, because the script writes to no bucket. "none" for no reads
#   PNPM, SCCACHE, PYTHON  programs to use in place of those that setup fetches
#
# A "restore" here reads each object of about 8 MiB over HTTPS, 16 at a time, and decrypts,
# decompresses and unpacks it. It leaves out the BLAKE3 check, and the records and listings.
set -euo pipefail

SELF=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
REPO=$(cd "$(dirname "$0")/.." && pwd)
BENCH_DIR=${BENCH_DIR:-/var/tmp/cache-bench}
MOUNT_DIR=${MOUNT_DIR:-}
RUNS=${RUNS:-3}
BUILD_ARGS=${BUILD_ARGS:---workspace}
PROC_MACROS=${PROC_MACROS:-1}
INCREMENTAL=${INCREMENTAL:-0}
RESULTS=$BENCH_DIR/results.tsv
LOG=$BENCH_DIR/last.log

PDFJS_TAG=v5.7.284
TEMPLATE_TAG=0.10.0
PNPM_VERSION=11.29.1
SCCACHE_VERSION=0.23.0
PIP_VERSION=26.0.1

OBJECT_BYTES=8388608
FETCHES=16
STANDIN_BYTES=60000000 # The object behind STANDIN_URL has at least this many.
KEY=$(printf '%064d' 7) # No secret: it only makes the restore do the work of decryption.
IV=$(printf '%032d' 7)

TOOLS=(cargo npm pnpm uv pip)

# Settings of the caller would move or change what is measured.
unset CARGO_TARGET_DIR CARGO_INCREMENTAL CARGO_BUILD_JOBS RUSTC_WRAPPER RUSTFLAGS UV_CACHE_DIR
export CARGO_TERM_COLOR=never CARGO_NET_RETRY=5
export NPM_CONFIG_UPDATE_NOTIFIER=false NPM_CONFIG_AUDIT=false NPM_CONFIG_FUND=false
export PIP_DISABLE_PIP_VERSION_CHECK=1 UV_PYTHON_DOWNLOADS=never UV_NO_PROGRESS=1

die() {
  echo "cache-bench: $*" >&2
  exit 1
}

region() {
  local imds=http://169.254.169.254/latest token
  token=$(curl -sf -m 2 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "$imds/api/token") ||
    return 0
  curl -sf -m 2 -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/placement/region" || true
}

# AWS publishes this package in a bucket of each region. Outside EC2, name an object yourself.
standin_url() {
  local region
  [ -z "${STANDIN_URL:-}" ] || { echo "$STANDIN_URL" && return; }
  region=$(region)
  [ -n "$region" ] || die "not on EC2: set STANDIN_URL to a public object, or to none"
  printf 'https://amazoncloudwatch-agent-%s.s3.%s.amazonaws.com/%s\n' "$region" "$region" \
    amazon_linux/arm64/latest/amazon-cloudwatch-agent.rpm
}

record() { # ROW CASE SECONDS [NOTE]
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "${4:-}" | tee -a "$RESULTS"
}

# Prints the seconds that a command takes. Its output goes to a log.
seconds() {
  local TIMEFORMAT=%R took
  if ! took=$({ time "$@" >"$LOG" 2>&1; } 2>&1); then
    tail -20 "$LOG" >&2
    die "failed: $*"
  fi
  echo "$took"
}

sum() { awk 'BEGIN { for (i = 1; i < ARGC; i++) s += ARGV[i]; printf "%.2f\n", s }' "$@"; }

# Lets the disk come to rest, so that one case does not pay for the writes of the last one.
settle() {
  sync
  sleep 1
}

# ---- Directories of the tools -------------------------------------------------------------------

# Lists the files of a cache that the change spec keeps, relative to its directory.
kept() { # CACHE DIR
  cd "$2" || return
  case $1 in
    cargo) find registry/index registry/cache -name .git -prune -o -type f -print ;;
    npm) find _cacache/content-v2 _cacache/index-v5 -type f ;;
    pnpm) find . -type f \( -path './*/files/*' -o -path './*/index.db*' \) ;;
    uv)
      find . \( -name 'environments-*' -o -name 'interpreter-*' -o -name 'builds-*' \) -prune \
        -o \( -type f -o -type l \) ! -name .lock -print
      ;;
    pip) find . -type f \( -path './http-v2/*' -o -path './wheels/*' \) ;;
    compiled) find . -type f -path './*/*/*' ! -path './preprocessor/*' ! -name '.sccachetmp*' ;;
    *) die "unknown cache $1" ;;
  esac
}

with_sizes() { # reads paths, prints "SIZE<tab>PATH"
  if [ "$(uname)" = Darwin ]; then
    tr '\n' '\0' | xargs -0 stat -f '%z%t%N'
  else
    tr '\n' '\0' | xargs -0 stat -c '%s	%n'
  fi
}

seal() { zstd -q -3 | openssl enc -aes-256-ctr -K "$KEY" -iv "$IV"; }
unseal() { openssl enc -d -aes-256-ctr -K "$KEY" -iv "$IV" | zstd -dq; }

# Packs the kept files of a directory into encrypted objects of about 8 MiB.
pack() { # CACHE DIR OUT
  local cache=$1 dir=$2 out=$3 raw packed group
  rm -rf "$out" && mkdir -p "$out/lists"
  (kept "$cache" "$dir" | LC_ALL=C sort) >"$out/files"
  [ -s "$out/files" ] || die "$cache has no files in $dir"
  # Files are grouped before they are compressed, so first find out how well they compress.
  raw=$(tar cf - --no-recursion -C "$dir" -T "$out/files" | wc -c)
  packed=$(tar cf - --no-recursion -C "$dir" -T "$out/files" | seal | wc -c)
  group=$(awk -v r="$raw" -v p="$packed" -v o="$OBJECT_BYTES" 'BEGIN { printf "%d", o * r / p }')
  (cd "$dir" && with_sizes <"$out/files") >"$out/sizes"
  awk -F '\t' -v max="$group" -v out="$out/lists" '
    BEGIN { n = 1 }
    { if (bytes && bytes + $1 > max) { n++; bytes = 0 }
      bytes += $1 + 1024; printf "%s\n", $2 > sprintf("%s/%05d", out, n) }' "$out/sizes"
  find "$out/lists" -type f | sed 's|.*/||' | sort |
    xargs -P "$FETCHES" -n 1 "$SELF" _pack-object "$dir" "$out"
  echo "$raw $packed" >"$out/bytes"
}

pack_object() { # DIR OUT NUMBER
  tar cf - --no-recursion -C "$1" -T "$2/lists/$3" | seal >"$2/$3.obj"
}

restore() { # PACKED DEST
  mkdir -p "$2"
  # First all directories, because several tar that make the same one can fail.
  (cd "$2" && sed -n 's|/[^/]*$||p' "$1/files" | sort -u | tr '\n' '\0' | xargs -0 mkdir -p)
  STANDIN_URL=$(standin_url)
  export STANDIN_URL
  find "$1" -name '*.obj' | sort | xargs -P "$FETCHES" -n 1 "$SELF" _unpack-object "$2"
}

unpack_object() { # DEST OBJECT
  local size got
  size=$(wc -c <"$2" | tr -d ' ')
  if [ "$STANDIN_URL" != none ]; then
    [ "$size" -le "$STANDIN_BYTES" ] || size=$STANDIN_BYTES
    got=$(curl -sf -r "0-$((size - 1))" -o /dev/null -w '%{size_download}' "$STANDIN_URL")
    [ "$got" = "$size" ] || die "read $got bytes in place of $size"
  fi
  unseal <"$2" | tar xf - -C "$1"
}

# ---- Setup --------------------------------------------------------------------------------------

fetch_source() { # COMMIT DEST
  rm -rf "$2" && mkdir -p "$2"
  git -C "$REPO" archive "$1" | tar xf - -C "$2"
}

fetch_js() {
  local base=https://raw.githubusercontent.com/mozilla/pdf.js/$PDFJS_TAG dir=$BENCH_DIR/project
  mkdir -p "$dir/npm" "$dir/pnpm" "$dir/pnpm-global" "$BENCH_DIR/tools"
  curl -sfL -o "$dir/npm/package.json" "$base/package.json"
  curl -sfL -o "$dir/npm/package-lock.json" "$base/package-lock.json"
  npm install --silent --prefix "$BENCH_DIR/tools" "pnpm@$PNPM_VERSION"
  cp "$dir/npm/"* "$dir/pnpm/"
  (cd "$dir/pnpm" && "$PNPM" import && rm package-lock.json)
  cp "$dir/pnpm/"* "$dir/pnpm-global/"
  echo 'virtualStoreType: global' >"$dir/pnpm-global/pnpm-workspace.yaml"
}

fetch_py() {
  local dir=$BENCH_DIR/project repo=https://github.com/fastapi/full-stack-fastapi-template
  mkdir -p "$dir/uv" "$dir/pip"
  curl -sfL "$repo/archive/refs/tags/$TEMPLATE_TAG.tar.gz" |
    tar xzf - --strip-components 1 -C "$dir/uv"
  (cd "$dir/uv" && uv export -q --locked --all-packages --no-hashes --no-emit-workspace \
    -p "$PYTHON" >"$dir/pip/requirements.txt")
  rm -rf "$dir/uv-central" && cp -R "$dir/uv" "$dir/uv-central"
  uv venv -q --clear -p "$PYTHON" "$BENCH_DIR/tools/pip"
  uv pip install -q -p "$BENCH_DIR/tools/pip/bin/python" "pip==$PIP_VERSION"
}

fetch_sccache() {
  local target name
  case $(uname -sm) in
    "Linux aarch64") target=aarch64-unknown-linux-musl ;;
    "Linux x86_64") target=x86_64-unknown-linux-musl ;;
    "Darwin arm64") target=aarch64-apple-darwin ;;
    *) die "no sccache for $(uname -sm)" ;;
  esac
  name=sccache-v$SCCACHE_VERSION-$target
  mkdir -p "$BENCH_DIR/tools"
  curl -sfL "https://github.com/mozilla/sccache/releases/download/v$SCCACHE_VERSION/$name.tar.gz" |
    tar xzf - --strip-components 1 -C "$BENCH_DIR/tools" "$name/sccache"
}

commit_before() { # DAYS
  local now
  now=$(git -C "$REPO" log -1 --format=%ct HEAD)
  git -C "$REPO" log -1 --format=%H --before="$((now - $1 * 86400))"
}

setup() {
  local older recent job
  older=${OLDER:-$(commit_before 7)}
  recent=${RECENT:-$(commit_before 3)}
  [ -n "$older" ] && [ -n "$recent" ] || die "no commit is that old"
  mkdir -p "$BENCH_DIR/project"
  fetch_js &
  fetch_py &
  fetch_sccache &
  fetch_source HEAD "$BENCH_DIR/project/cargo"
  fetch_source "$recent" "$BENCH_DIR/project/recent"
  fetch_source "$older" "$BENCH_DIR/project/older"
  for job in $(jobs -p); do wait "$job"; done
  git -C "$REPO" log -1 --format='same: %h %cs' HEAD | tee "$BENCH_DIR/commits"
  git -C "$REPO" log -1 --format='recent: %h %cs' "$recent" | tee -a "$BENCH_DIR/commits"
  git -C "$REPO" log -1 --format='older: %h %cs' "$older" | tee -a "$BENCH_DIR/commits"
}

# ---- Rows 1 and 2: installs ---------------------------------------------------------------------

# Runs one install in the current directory with the cache in $1.
install() { # TOOL CACHE_DIR
  case $1 in
    cargo) CARGO_HOME=$2 cargo fetch --locked ;;
    npm) NPM_CONFIG_CACHE=$2 npm ci --ignore-scripts ;;
    pnpm | pnpm-global)
      # In pnpm 10 a CI variable turns the global virtual store off, in 11 and 12 it does not.
      env -u CI PNPM_CONFIG_STORE_DIR="$2" "$PNPM" install --frozen-lockfile --ignore-scripts
      ;;
    uv) UV_CACHE_DIR=$2 uv sync --locked --all-packages -p "$PYTHON" ;;
    uv-central)
      UV_CACHE_DIR=$2 uv sync --locked --all-packages -p "$PYTHON" \
        --preview-features centralized-project-envs
      ;;
    pip)
      PIP_CACHE_DIR=$2 "$BENCH_DIR/tools/pip/bin/python" -m pip --python .venv/bin/python \
        install -r requirements.txt
      ;;
    *) die "unknown tool $1" ;;
  esac
}

fresh_project() { # TOOL WORK
  rm -rf "$2" && mkdir -p "$2"
  cp -R "$BENCH_DIR/project/$1/." "$2/"
  if [ "$1" = pip ]; then "$PYTHON" -m venv --without-pip "$2/.venv"; fi
}

install_rows() { # ROW WORK_ROOT TOOL...
  local row=$1 root=$2 tool cache packed work run restore_s install_s
  shift 2
  for tool in "$@"; do
    packed=$BENCH_DIR/packed/$tool
    cache=$BENCH_DIR/cache/$tool
    work=$root/work-$tool
    for run in $(seq "$RUNS"); do
      fresh_project "$tool" "$work"
      rm -rf "$cache" && mkdir -p "$cache"
      settle
      cd "$work"
      record "$row" "$tool cold" "$(seconds install "$tool" "$cache")"
      cd "$BENCH_DIR"
      [ "$run" != 1 ] || pack "${tool%%-*}" "$cache" "$packed"
      fresh_project "$tool" "$work"
      rm -rf "$cache"
      settle
      restore_s=$(seconds restore "$packed" "$cache")
      cd "$work"
      install_s=$(seconds install "$tool" "$cache")
      cd "$BENCH_DIR"
      record "$row" "$tool restored" "$(sum "$restore_s" "$install_s")" \
        "restore $restore_s, install $install_s"
    done
    rm -rf "$work"
  done
}

need_mount() {
  [ -n "$MOUNT_DIR" ] || die "set MOUNT_DIR to a directory below target/ in a workspace"
  case $MOUNT_DIR in */target/*) ;; *) die "MOUNT_DIR has to be below a directory target/" ;; esac
  mkdir -p "$MOUNT_DIR"
}

# ---- Rows 3 and 4: compiled results -------------------------------------------------------------

compiled_env() { # SCCACHE_DIR WORKSPACE
  export RUSTC_WRAPPER=$SCCACHE SCCACHE_DIR=$1 SCCACHE_CACHE_SIZE=10G
  export SCCACHE_SERVER_UDS=$BENCH_DIR/s.sock SCCACHE_IGNORE_SERVER_IO_ERROR=1
  export SCCACHE_BASEDIRS=$2:$BENCH_DIR/cargo-home
  export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS=CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH
  export SCCACHE_ALLOW_INCREMENTAL=${ALLOW_INCREMENTAL:-1}
  if [ "$PROC_MACROS" = 1 ]; then export SCCACHE_CACHE_PROC_MACROS=1; fi
}

stop_sccache() {
  SCCACHE_SERVER_UDS=$BENCH_DIR/s.sock "$SCCACHE" --stop-server >/dev/null 2>&1 || true
}

build() {
  local args
  # Set only if asked for, because sccache hashes the variable.
  if [ "$INCREMENTAL" = 1 ]; then export CARGO_INCREMENTAL=1; fi
  read -ra args <<<"$BUILD_ARGS"
  cargo build "${args[@]}" --locked --offline
}

hits() {
  "$SCCACHE" --show-stats --stats-format json | jq -r '.stats |
    "hits \(.cache_hits.counts | add // 0), misses \(.cache_misses.counts | add // 0)"'
}

# sccache hashes the files of a crate in the order of their absolute paths, also those that a build
# script writes to target/. So workspaces have to sort on one side of CARGO_HOME, as they do on a
# Node: here the "a-" does that, for a mount below /home and BENCH_DIR below /var.
# Each directory is made at another path than the one that is built later, as on another host.
seed() {
  local which project name
  export CARGO_HOME=$BENCH_DIR/cargo-home
  mkdir -p "$CARGO_HOME"
  for which in "$@"; do
    name=compiled-$which-pm$PROC_MACROS
    project=$BENCH_DIR/project/cargo
    [ "$which" = same ] || project=$BENCH_DIR/project/$which
    (cd "$project" && cargo fetch --locked)
    rm -rf "$BENCH_DIR/a-seed-$which" "$BENCH_DIR/cache/$name"
    cp -R "$project" "$BENCH_DIR/a-seed-$which"
    mkdir -p "$BENCH_DIR/cache/$name"
    (
      compiled_env "$BENCH_DIR/cache/$name" "$BENCH_DIR/a-seed-$which"
      cd "$BENCH_DIR/a-seed-$which"
      record 3 "seed $which$(commit_of "$which"), macros $PROC_MACROS" "$(seconds build)" "$(hits)"
      stop_sccache
    )
    echo "KiB in target/: $(du -sk "$BENCH_DIR/a-seed-$which/target" | cut -f 1)"
    rm -rf "$BENCH_DIR/a-seed-$which"
    pack compiled "$BENCH_DIR/cache/$name" "$BENCH_DIR/packed/$name"
  done
}

commit_of() { # CASE
  awk -v c="${1%-path}:" '$1 == c { print " " $2 }' "$BENCH_DIR/commits"
}

compiled() { # PLACE CASE...
  local place=$1 root=$BENCH_DIR case run work dir packed restore_s build_s note label
  shift
  if [ "$place" = mount ]; then need_mount && root=$MOUNT_DIR; fi
  export CARGO_HOME=$BENCH_DIR/cargo-home
  dir=$BENCH_DIR/cache/compiled-run
  for run in $(seq "$RUNS"); do
    for case in "$@"; do
      work=$root/a-work
      [ "$case" != same-path ] || work=$BENCH_DIR/a-seed-same
      fresh_project cargo "$work"
      rm -rf "$dir" && mkdir -p "$dir"
      settle
      restore_s=0
      packed=$BENCH_DIR/packed/compiled-${case%-path}-pm$PROC_MACROS
      case $case in
        same | same-path | recent | older) restore_s=$(seconds restore "$packed" "$dir") ;;
      esac
      cd "$work"
      if [ "$case" = none ]; then
        build_s=$(seconds build)
        note="run $run"
      else
        compiled_env "$dir" "$work"
        build_s=$(seconds build)
        note="restore $restore_s, build $build_s, $(hits)"
        stop_sccache
        unset RUSTC_WRAPPER
      fi
      cd "$BENCH_DIR"
      rm -rf "$work"
      label="macros $PROC_MACROS, incremental $INCREMENTAL (${ALLOW_INCREMENTAL:-1}), $BUILD_ARGS"
      record 3 "$place $case$(commit_of "$case"), $label" \
        "$(sum "$restore_s" "$build_s")" "$note"
    done
  done
  rm -rf "$dir"
}

# Edits one line of space-core ten times. This repository turns incremental compilation off, so
# the row turns it on, as most projects have it.
edits() {
  local mode work=$BENCH_DIR/a-edits dir=$BENCH_DIR/cache/compiled-edits edit before after
  export CARGO_HOME=$BENCH_DIR/cargo-home CARGO_INCREMENTAL=1
  for mode in none cache 1; do
    fresh_project cargo "$work"
    rm -rf "$dir" && mkdir -p "$dir"
    cd "$work"
    if [ "$mode" != none ]; then ALLOW_INCREMENTAL=$mode compiled_env "$dir" "$work"; fi
    record 4 "first build, incremental $mode" "$(seconds build)"
    for edit in $(seq 10); do
      printf '\n#[doc(hidden)]\npub fn bench_edit() -> u32 {\n    %s\n}\n' "$edit" \
        >"$work/crates/space-core/src/bench_edit.rs"
      [ "$edit" != 1 ] || echo '#[doc(hidden)] pub mod bench_edit;' \
        >>"$work/crates/space-core/src/lib.rs"
      before=$(du -sk "$dir" | cut -f1)
      settle
      after=$(seconds build)
      record 4 "edit, incremental $mode" "$after" \
        "KiB added $(($(du -sk "$dir" | cut -f1) - before))"
    done
    cd "$BENCH_DIR"
    if [ "$mode" != none ]; then stop_sccache && unset RUSTC_WRAPPER; fi
  done
  rm -rf "$work" "$dir"
}

# ---- Rows 5 to 7 --------------------------------------------------------------------------------

restore_six() {
  local cache packed
  for cache in "${TOOLS[@]}" compiled; do
    packed=$BENCH_DIR/packed/$cache
    [ "$cache" != compiled ] || packed=$packed-same-pm$PROC_MACROS
    restore "$packed" "$BENCH_DIR/cache/all/$cache" &
  done
  wait
}

restore_all() {
  local run
  for run in $(seq "$RUNS"); do
    rm -rf "$BENCH_DIR/cache/all" && settle
    record 5 "restore of all six" "$(seconds restore_six)" "run $run"
  done
  rm -rf "$BENCH_DIR/cache/all"
}

# 100,000 files as sccache would have them, and 1 GiB that does not compress.
capture_input() {
  local dir=$BENCH_DIR/cache/capture
  [ ! -d "$dir" ] || return 0
  mkdir -p "$dir/many" "$dir/new"
  (cd "$dir/many" && seq 100000 | split -a 3 -l 1000 - list. &&
    for list in list.*; do mkdir "d$list" && (cd "d$list" && xargs touch <"../$list"); done)
  (cd "$dir/new" && head -c 1073741824 /dev/zero | openssl enc -aes-256-ctr -K "$KEY" -iv "$IV" |
    split -a 4 -b 262144 -)
}

list_files() { (cd "$BENCH_DIR/cache/capture" && find many -type f | with_sizes); }

# One thread, as a daemon that yields would do it: hash, compress, encrypt.
hash_and_pack() {
  local new=$BENCH_DIR/cache/capture/new
  # shellcheck disable=SC2016  # The inner shell expands its own arguments.
  nice -n "$1" bash -c '
    openssl dgst -sha256 "$1"/* >/dev/null
    tar cf - -C "$1" . | zstd -q -3 -T1 | openssl enc -aes-256-ctr -K "$2" -iv "$3" >/dev/null
  ' _ "$new" "$KEY" "$IV"
}

# Prints the seconds of a build while captures follow each other without a pause.
build_with_captures() { # NICE
  local flag=$BENCH_DIR/capturing
  touch "$flag"
  (while [ -e "$flag" ]; do list_files >/dev/null && hash_and_pack "$1"; done) >/dev/null &
  seconds build
  rm "$flag"
  wait
}

capture() {
  local run work=$BENCH_DIR/a-work case
  capture_input
  export CARGO_HOME=$BENCH_DIR/cargo-home
  for run in $(seq "$RUNS"); do
    settle
    record 6 "list 100,000 files" "$(seconds list_files)" "run $run"
    record 6 "hash and pack 1 GiB" "$(seconds hash_and_pack 0)" "run $run"
    for case in alone "with captures" "with captures at nice 19"; do
      fresh_project cargo "$work" && settle
      cd "$work"
      case $case in
        alone) record 6 "build $case" "$(seconds build)" "run $run" ;;
        *19) record 6 "build $case" "$(build_with_captures 19)" "run $run" ;;
        *) record 6 "build $case" "$(build_with_captures 0)" "run $run" ;;
      esac
      cd "$BENCH_DIR"
    done
  done
  rm -rf "$work"
}

sizes() {
  local packed objects
  printf 'cache\tfiles\tbytes\tpacked bytes\tobjects\n'
  for packed in "$BENCH_DIR"/packed/*; do
    objects=$(find "$packed" -name '*.obj' | wc -l | tr -d ' ')
    printf '%s\t%s\t%s\t%s\t%s\n' "$(basename "$packed")" "$(wc -l <"$packed/files" | tr -d ' ')" \
      "$(awk -F '\t' '{ s += $1 } END { printf "%d", s }' "$packed/sizes")" \
      "$(cut -d ' ' -f 2 "$packed/bytes")" "$objects"
  done
}

summary() {
  printf 'row\tcase\truns\tmedian\tmin\tmax\n'
  cut -f 1-3 "$RESULTS" | sort -t "$(printf '\t')" -k1,1n -k2,2 -k3,3n | awk -F '\t' '
    function out() { if (n) printf "%s\t%d\t%.2f\t%.2f\t%.2f\n", key, n,
      (v[int((n + 1) / 2)] + v[int(n / 2) + 1]) / 2, v[1], v[n] }
    { k = $1 "\t" $2; if (k != key) { out(); key = k; n = 0 } v[++n] = $3 }
    END { out() }'
}

main() {
  local command=${1:-}
  [ -n "$command" ] || { awk 'NR > 1 { if (!sub(/^# ?/, "")) exit; print }' "$SELF" && exit 2; }
  shift
  export BENCH_DIR
  export PNPM=${PNPM:-$BENCH_DIR/tools/node_modules/.bin/pnpm}
  export SCCACHE=${SCCACHE:-$BENCH_DIR/tools/sccache}
  export PYTHON=${PYTHON:-python3.12}
  mkdir -p "$BENCH_DIR"
  case $command in
    setup) setup ;;
    install)
      [ $# != 0 ] || set -- "${TOOLS[@]}"
      install_rows 1 "$BENCH_DIR" "$@"
      ;;
    mount)
      need_mount
      [ $# != 0 ] || set -- npm pnpm pnpm-global uv uv-central pip
      install_rows 2 "$MOUNT_DIR" "$@"
      ;;
    seed)
      [ $# != 0 ] || set -- same recent older
      seed "$@"
      ;;
    compiled) compiled "$@" ;;
    edits) edits ;;
    restore-all) restore_all ;;
    capture) capture ;;
    sizes) sizes ;;
    summary) summary ;;
    _pack-object) pack_object "$@" ;;
    _unpack-object) unpack_object "$@" ;;
    *) die "unknown command $command" ;;
  esac
}

main "$@"
