#!/usr/bin/env bash
# Time warm `kleya remote exec` invocations with the deferred and the eager
# INPUT ordering, against a service that relays output at once and against
# one that holds it until INPUT arrives, and summarise them.
#
#   scripts/measure-input-order.sh INSTANCE [ROUNDS] [-- KLEYA GLOBAL FLAGS]
#
# KLEYA selects the binary (default: kleya on PATH). OUT selects the raw
# sample file (default: input-order.tsv). WAN_TEST names a kleya-cli library
# test binary to use as the front end on a host without AWS credentials (it
# also needs KLEYA_WAN_ACCOUNT and KLEYA_WAN_REGION, and a daemon started by
# hand with `kleya daemon serve`).
#
# Each round covers both relay orders, in alternating sequence. The relay
# order is switched by reconfiguring the machine environment, which REPLACES
# the box's machine document: run this only against a disposable box. Within
# a relay order every command runs once per INPUT ordering, alternating which
# goes first. Three commands are timed:
#   echo  reads one byte of stdin, echoes it and prints how long it waited
#         for it on its own clock, so that figure needs no clock agreement
#   quiet prints without reading stdin
#   slow  sleeps 300 ms, then prints without reading stdin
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
wan=(--ignored --exact remote::broker::tests::wan --nocapture)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

program() { # command
    case "$1" in
        echo) echo 'a=$(date +%s%N); head -c 1; b=$(date +%s%N); echo " $(( (b - a) / 1000 ))"' ;;
        quiet) echo 'echo y' ;;
        slow) echo 'sleep 0.3; echo y' ;;
    esac
}

relay() { # immediate|gated
    local document='{"version":1}'
    if [ "$1" = gated ]; then document='{"version":1,"env":{"KLEYA_GATED_INPUT":"1"}}'; fi
    if [ -n "${WAN_TEST:-}" ]; then
        KLEYA_WAN=configure KLEYA_WAN_INSTANCE=$instance KLEYA_WAN_MACHINE=$document \
            "$WAN_TEST" "${wan[@]}" >/dev/null 2>&1
    else
        printf '%s' "$document" >"$work/machine.json"
        "$kleya" "${@:2}" remote configure "$instance" "$work/machine.json" >/dev/null
    fi
}

invoke() { # relay command ordering
    local eager=0 script stdout timing wait=-
    if [ "$3" = eager ]; then eager=1; fi
    script=$(program "$2")
    if [ -n "${WAN_TEST:-}" ]; then
        # No provider credentials on this host: drive the daemon through the
        # ignored `wan` test of the kleya-cli library test binary instead.
        stdout=$(printf x | KLEYA_REMOTE_TIMING=1 KLEYA_EAGER_INPUT=$eager KLEYA_WAN=exec \
            KLEYA_WAN_INSTANCE=$instance KLEYA_WAN_ARGV="[\"/bin/sh\",\"-c\",\"${script//\"/\\\"}\"]" \
            "$WAN_TEST" "${wan[@]}" 2>"$work/stderr" | grep -oE '(x [0-9]+|^y)$') || true
    else
        stdout=$(printf x | KLEYA_REMOTE_TIMING=1 KLEYA_EAGER_INPUT=$eager \
            "$kleya" "${@:4}" remote exec "$instance" -- /bin/sh -c "$script" 2>"$work/stderr") || true
    fi
    timing=$(grep '^kleya-timing ' "$work/stderr" | tail -n 1 || true)
    case "$stdout" in
        "x "*) wait=${stdout#x } ;;
        y) ;;
        *) timing="kleya-timing ordering=$3 failed=1" ;;
    esac
    printf '%s relay=%s command=%s remote_stdin_wait_us=%s\n' \
        "${timing:-kleya-timing ordering=$3 failed=1}" "$1" "$2" "$wait"
}

# Leave a parked session behind before the first sample.
relay immediate "$@"
: >"$out"
for round in $(seq 1 "$rounds"); do
    if [ $((round % 2)) -eq 1 ]; then relays="immediate gated"; else relays="gated immediate"; fi
    for mode in $relays; do
        relay "$mode" "$@"
        for name in echo quiet slow; do
            if [ $(((round + ${#name}) % 2)) -eq 1 ]; then order="deferred eager"; else order="eager deferred"; fi
            for ordering in $order; do
                invoke "$mode" "$name" "$ordering" "$@" | tee -a "$out" >&2
            done
        done
    done
done
relay immediate "$@"

python3 - "$out" <<'PY'
import statistics, sys

rows = [dict(part.split("=", 1) for part in line.split()[1:]) for line in open(sys.argv[1])]

def number(row, key):
    value = row.get(key, "-")
    return None if value == "-" else int(value)

def since(row, key, base="dispatched_us"):
    a, b = number(row, key), number(row, base)
    return None if a is None or b is None else (a - b) / 1000

METRICS = [
    ("a start confirmed", lambda r: since(r, "started_us")),
    ("b stdin wait, box clock", lambda r: None if number(r, "remote_stdin_wait_us") is None else number(r, "remote_stdin_wait_us") / 1000),
    ("c first output byte", lambda r: since(r, "output_us")),
    ("d exit status", lambda r: since(r, "exit_us")),
    ("  session acquired", lambda r: None if number(r, "acquired_us") is None else number(r, "acquired_us") / 1000),
    ("  whole process", lambda r: None if number(r, "done_us") is None else number(r, "done_us") / 1000),
]

warm = [r for r in rows if r.get("warm") == "1" and "failed" not in r]
print(f"{len(rows)} invocations, {len(rows) - len(warm)} discarded as cold or failed")
print("ms from the start request (a-d) or from process start; median / p90 / min / max")
# The daemon serves stream requests in arrival order, so an eager command
# whose output request arrived first has its input queued behind the start.
ORDERINGS = [
    ("deferred", lambda r: r["ordering"] == "deferred"),
    ("eager", lambda r: r["ordering"] == "eager"),
    ("eager, input first", lambda r: r["ordering"] == "eager" and r.get("input_first") == "1"),
    ("eager, output first", lambda r: r["ordering"] == "eager" and r.get("input_first") == "0"),
]
for command in ("echo", "quiet", "slow"):
    for relay in ("gated", "immediate"):
        print(f"\n{command}, {relay} relay")
        for label, keep in ORDERINGS:
            group = [r for r in warm if r["command"] == command and r["relay"] == relay and keep(r)]
            print(f"  {label} ({len(group)} samples)")
            for name, metric in METRICS:
                values = sorted(v for v in map(metric, group) if v is not None)
                if not values:
                    continue
                p90 = values[min(len(values) - 1, int(0.9 * len(values)))]
                print(f"    {name:<26}{statistics.median(values):>8.1f}{p90:>8.1f}{values[0]:>8.1f}{values[-1]:>8.1f}")
PY
