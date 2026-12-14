#!/usr/bin/env bash
# Time warm `kleya remote exec` invocations with the deferred and the eager
# INPUT ordering, interleaved, and summarise them.
#
#   scripts/measure-input-order.sh INSTANCE [ROUNDS] [-- KLEYA GLOBAL FLAGS]
#
# KLEYA selects the binary (default: kleya on PATH). OUT selects the raw
# sample file (default: input-order.tsv). WAN_TEST names a kleya-cli library
# test binary to use as the front end on a host without AWS credentials (it
# also needs KLEYA_WAN_ACCOUNT and KLEYA_WAN_REGION, and a daemon started by
# hand with `kleya daemon serve`). Each round runs one invocation per
# ordering and alternates which goes first. The remote program reads one byte
# of stdin, echoes it and prints how long it waited for it on its own clock,
# so the stdin figure needs no clock agreement between the two hosts.
set -euo pipefail

instance=${1:?usage: measure-input-order.sh INSTANCE [ROUNDS] [-- KLEYA GLOBAL FLAGS]}
shift
rounds=30
if [ $# -gt 0 ] && [ "$1" != "--" ]; then
    rounds=$1
    shift
fi
if [ $# -gt 0 ]; then shift; fi
kleya=${KLEYA:-kleya}
out=${OUT:-input-order.tsv}
remote='a=$(date +%s%N); head -c 1; b=$(date +%s%N); echo " $(( (b - a) / 1000 ))"'

invoke() { # ordering
    local eager=0 stdout stderr timing wait
    if [ "$1" = eager ]; then eager=1; fi
    stderr=$(mktemp)
    if [ -n "${WAN_TEST:-}" ]; then
        # No provider credentials on this host: drive the daemon through the
        # ignored `wan` test of the kleya-cli library test binary instead.
        stdout=$(printf x | KLEYA_REMOTE_TIMING=1 KLEYA_EAGER_INPUT=$eager KLEYA_WAN=exec \
            KLEYA_WAN_INSTANCE=$instance KLEYA_WAN_ARGV="[\"/bin/sh\",\"-c\",\"${remote//\"/\\\"}\"]" \
            "$WAN_TEST" --ignored --exact remote::broker::tests::wan --nocapture 2>"$stderr" |
            grep -o 'x [0-9][0-9]*$') || true
    else
        stdout=$(printf x | KLEYA_REMOTE_TIMING=1 KLEYA_EAGER_INPUT=$eager \
            "$kleya" "${@:2}" remote exec "$instance" -- /bin/sh -c "$remote" 2>"$stderr") || true
    fi
    timing=$(grep '^kleya-timing ' "$stderr" | tail -n 1 || true)
    rm -f "$stderr"
    wait=${stdout#x }
    case "$stdout" in "x "*) ;; *) wait=- ;; esac
    printf '%s remote_stdin_wait_us=%s\n' "${timing:-kleya-timing ordering=$1 failed=1}" "$wait"
}

# Leave a parked session behind before the first sample.
invoke deferred "$@" >/dev/null
: >"$out"
for round in $(seq 1 "$rounds"); do
    if [ $((round % 2)) -eq 1 ]; then order="deferred eager"; else order="eager deferred"; fi
    for ordering in $order; do
        invoke "$ordering" "$@" | tee -a "$out" >&2
    done
done

python3 - "$out" <<'PY'
import statistics, sys

rows = []
for line in open(sys.argv[1]):
    fields = dict(part.split("=", 1) for part in line.split()[1:])
    rows.append(fields)

def number(row, key):
    value = row.get(key, "-")
    return None if value == "-" else int(value)

def since(row, key, base="dispatched_us"):
    a, b = number(row, key), number(row, base)
    return None if a is None or b is None else (a - b) / 1000

METRICS = [
    ("a  start confirmed, from dispatch", lambda r: since(r, "started_us")),
    ("b  stdin wait on the box's clock", lambda r: None if number(r, "remote_stdin_wait_us") is None else number(r, "remote_stdin_wait_us") / 1000),
    ("b' first stdin byte sent, from dispatch", lambda r: since(r, "stdin_us")),
    ("c  first output byte, from dispatch", lambda r: since(r, "output_us")),
    ("d  exit status, from dispatch", lambda r: since(r, "exit_us")),
    ("   session acquired, from process start", lambda r: None if number(r, "acquired_us") is None else number(r, "acquired_us") / 1000),
    ("   readiness round trip", lambda r: since(r, "ready_us", "acquired_us")),
    ("   exit status, from process start", lambda r: None if number(r, "exit_us") is None else number(r, "exit_us") / 1000),
    ("   process end, from process start", lambda r: None if number(r, "done_us") is None else number(r, "done_us") / 1000),
]

def summary(label, group):
    print(f"\n{label}: {len(group)} warm samples (ms)")
    print(f"  {'metric':<42}{'median':>9}{'p90':>9}{'min':>9}{'max':>9}")
    for name, metric in METRICS:
        values = sorted(v for v in map(metric, group) if v is not None)
        if not values:
            continue
        p90 = values[min(len(values) - 1, int(0.9 * len(values)))]
        print(f"  {name:<42}{statistics.median(values):>9.1f}{p90:>9.1f}{values[0]:>9.1f}{values[-1]:>9.1f}")

warm = [r for r in rows if r.get("warm") == "1" and "failed" not in r]
print(f"{len(rows)} invocations, {len(rows) - len(warm)} discarded as cold or failed")
deferred = [r for r in warm if r["ordering"] == "deferred"]
eager = [r for r in warm if r["ordering"] == "eager"]
summary("deferred", deferred)
summary("eager", eager)
# The daemon serves stream requests in arrival order, so an eager command
# whose output request arrived first has its input queued behind the start.
summary("eager, input requested first", [r for r in eager if r.get("input_first") == "1"])
summary("eager, output requested first", [r for r in eager if r.get("input_first") == "0"])
PY
