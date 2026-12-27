#!/usr/bin/env bash
# Runs a Node in a container of Amazon Linux 2023 without systemd, installed and started by the
# scripts that kleya-node-aws renders. Uses no AWS service.
#
# usage: run.sh DIRECTORY_OF_THE_BINARIES
# DOCKER names another program that takes the commands of docker.
set -euo pipefail
bin=$(realpath "$1")
here=$(cd "$(dirname "$0")" && pwd)
snapshots=$here/../../../kleya-node-aws/src/snapshots/kleya_node_aws__container__tests__container
docker=${DOCKER:-docker}
base=public.ecr.aws/amazonlinux/amazonlinux:2023
image=kleya-supervise-test
box=kleya-supervise-test
setup=kleya-supervise-setup
files=$(mktemp -d)
passed=0

finish() {
    status=$?
    if [ "$status" != 0 ]; then
        echo '--- the log of the container' >&2
        "$docker" logs "$box" >&2 || true
        in_box bash -c 'tail -n 30 /var/log/kleya/*.log' >&2 || true
    fi
    "$docker" rm -f "$box" "$setup" >/dev/null 2>&1 || true
    "$docker" rmi -f "$image" >/dev/null 2>&1 || true
    rm -rf -- "$files"
}
trap finish EXIT

in_box() { "$docker" exec "$box" "$@"; }
as_node() { "$docker" exec -u ec2-user "$box" "$@"; }
fail() {
    echo "FAILED: $*" >&2
    exit 1
}
ok() {
    passed=$((passed + 1))
    echo "ok: $*"
}
# Repeat a command until it succeeds.
until_ok() {
    local what=$1
    shift
    for _ in $(seq 60); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.5
    done
    fail "$what"
}
# Reads to the end. With -q the writer could fail, and with it the pipe.
log_has() { "$docker" logs "$box" 2>&1 | grep -cF -- "$1" >/dev/null; }
pid_of() { in_box pgrep -o -f -- "$1"; }
runs() { in_box pgrep -f -- "$1"; }
# Send one line to the supervisor as the account of the Node, and print its answer.
ask() {
    as_node python3 -c '
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect("/run/kleya-supervise/supervise.sock")
s.sendall(sys.argv[1].encode() + b"\n")
print(s.makefile().readline().strip())' "$1"
}

# --- What the scripts would fetch, and a stand-in for the commands that kleya-enroll-aws gets later
mkdir "$files/artifacts"
for name in kleyad kleya-noded kleya kleya-spaced; do
    strip -o "$files/artifacts/$name" "$bin/$name"
done
cat >"$files/artifacts/kleya-enroll-aws" <<'STUB'
#!/usr/bin/env bash
set -eu
case $1 in
identify)
    id -u >/run/identified
    binding=/var/lib/kleya/binding.json
    if [ ! -e "$binding" ]; then
        install -m 0600 -o ec2-user -g ec2-user /dev/stdin "$binding" <<<"$KLEYA_NODE_CONFIG"
    fi
    ;;
attest) echo "kleya-attestation: test $(id -u)"; exec sleep infinity ;;
esac
STUB
cat >"$files/curl" <<'CURL'
#!/usr/bin/env bash
# Takes the artifacts of the test instead of those of a release.
while [ $# -gt 0 ]; do
    case $1 in
    https://dl.kleya.dev/*) name=${1##*/} ;;
    -o) out=$2; shift ;;
    esac
    shift
done
cp "/artifacts/${name%-*-unknown-linux-gnu}" "$out"
CURL
chmod 0755 "$files" "$files/artifacts" "$files/artifacts/kleya-enroll-aws" "$files/curl"
sed '1,/^expression:/d; 0,/^---$/d' "${snapshots}_install_fargate.snap" |
    sed "s/!= aarch64 /!= $(uname -m) /" >"$files/install.sh"
sed '1,/^expression:/d; 0,/^---$/d' "${snapshots}_start.snap" >"$files/start.sh"
for file in "$files/artifacts"/*; do
    digest=$(sha256sum "$file" | cut -d' ' -f1)
    sed -i "/^kleya_fetch '$(basename "$file")' /s/'a\{64\}'/'$digest'/" "$files/install.sh"
done
if grep -q "'a\{64\}'" "$files/install.sh"; then fail 'an artifact has no digest'; fi

# --- Install once, and keep the result as an image
"$docker" run --name "$setup" -v "$files:/files:ro" -v "$files/artifacts:/artifacts:ro" "$base" \
    /bin/bash -c 'install -m 0755 /files/curl /usr/local/bin/curl && bash /files/install.sh &&
        rm /usr/local/bin/curl && useradd --create-home laptop && ! ls -d /tmp/tmp.* 2>/dev/null &&
        install -d -m 0700 -o laptop -g laptop /home/laptop/bin &&
        install -m 0755 -o laptop -g laptop /opt/kleya/bin/kleya{,d} /home/laptop/bin/ &&
        runuser -l laptop -c "bin/kleyad serve 2>/dev/null &
            for _ in {1..50}; do
                sleep 0.2; bin/kleya daemon status >status; grep endpoint= status && break
            done; bin/kleya daemon stop"' \
    >"$files/install.log" 2>&1 || { tail -n 40 "$files/install.log" >&2; fail 'the installation'; }
"$docker" commit "$setup" "$image" >/dev/null
"$docker" rm -f "$setup" >/dev/null
ok 'the script installs a Node'

start() {
    "$docker" run -d --name "$box" --network none "$@" \
        /bin/bash -c "$(cat "$files/start.sh")" >/dev/null
}

# --- The first start. Both hosts know of each other, as after a launch.
"$docker" run --name "$box" "$image" grep -oE 'endpoint=[0-9a-f]{64}' /home/laptop/status \
    >"$files/endpoint"
"$docker" rm -f "$box" >/dev/null
nonce=$(printf '1%.0s' {1..64})
binding=$(printf '{"node_kind":"container","provider":"manual","scope":"kleya-test-mark",
    "host_id":"box","nonce":"%s","controller":"%s","node_endpoint":null,
    "enrollment":"fingerprint","state":"pending"}' \
    "$nonce" "$(cut -d= -f2 "$files/endpoint")")
start -e KLEYA_NODE_CONFIG="$binding" "$image"
until_ok 'no attestation in the log of the container' log_has 'kleya-attestation: test 1000'
until_ok 'kleyad does not run' in_box test -S /run/kleya/kleyad.sock
[ "$(in_box cat /run/identified)" = 0 ] || fail 'identify did not run as root'
[ "$(in_box cat /proc/1/comm)" = kleyad ] || fail 'the supervisor is not process 1'
ok 'the supervisor is process 1, and only the attestation reaches the log of the container'

for unit in /opt/kleya/bin/kleyad /opt/kleya/bin/kleya-noded 'sleep infinity'; do
    status=$(in_box cat "/proc/$(pid_of "$unit")/status")
    grep -q '^Uid:.1000.1000.1000.1000$' <<<"$status" || fail "$unit has another account"
    grep -q '^CapEff:.0*$' <<<"$status" || fail "$unit has capabilities"
    grep -Eq '^Groups:[[:space:]]*(1000)?[[:space:]]*$' <<<"$status" ||
        fail "$unit: $(grep Groups <<<"$status")"
done
as_node cat "/proc/$(pid_of 'sleep infinity')/environ" | tr '\0' '\n' >"$files/environ"
if grep -q kleya-test-mark "$files/environ"; then fail 'a unit sees the environment of the task'; fi
grep -q '^HOME=/home/ec2-user$' "$files/environ" || fail 'a unit has no HOME'
if in_box grep -rq kleya-test-mark /var/log/kleya || log_has kleya-test-mark; then
    fail 'the configuration of the Node is in a log'
fi
ok 'units have the account, no capability, no other group and nothing of the environment'

for path in /etc/kleya /etc/kleya/supervise.json /usr/local/libexec/kleya/kleyad \
    /usr/local/libexec/kleyad-restore /usr/local/libexec/kleyad-unconfirmed \
    /run/kleya-supervise; do
    if as_node test -w "$path"; then fail "the account can change $path"; fi
done
if as_node rm -f /run/kleya-supervise/supervise.sock 2>/dev/null; then
    fail 'the account can replace the socket'
fi
ok 'the account can change nothing that root runs or trusts'

in_box bash -c 'for i in 1 2 3 4 5; do (setsid sleep 0.2 &) ; done'
sleep 1
if in_box ps -eo stat= | grep -c '^Z' >/dev/null; then fail 'an orphan was not collected'; fi
ok 'orphans are collected'

# --- Another host pairs with it over the loopback interface and uses it
port() { # The first UDP socket over IPv4 of the account
    in_box awk '$8 == 1000 && $2 ~ /^00000000:/ {split($2, a, ":"); print a[2]; exit}' \
        /proc/net/udp
}
until_ok 'kleyad has no UDP socket' test -n "$(port)"
address=127.0.0.1:$((16#$(port)))
laptop() {
    "$docker" exec -u laptop -e HOME=/home/laptop -e USER=laptop \
        -e KLEYA_PEER_DIRECT_ADDRS="$address" "$box" /home/laptop/bin/kleya "$@"
}
fingerprint=$(as_node /opt/kleya/bin/kleyad fingerprint --system-node |
    grep -oE '[0-9a-f]{64}')
endpoint=$(as_node env KLEYA_RUNTIME_DIR=/run/kleya /opt/kleya/bin/kleya daemon status |
    grep -oE 'endpoint=[0-9a-f]{64}' | cut -d= -f2)
"$docker" exec -i -u laptop -e HOME=/home/laptop "$box" bash -c '
    umask 077 && mkdir -p ~/.config/kleya/bindings &&
    cat >~/.config/kleya/bindings/box.json' <<<"$binding"
laptop node enroll box --fingerprint "$fingerprint" --endpoint "$endpoint" --node-kind container
[ "$(laptop node exec box -- id -un)" = ec2-user ] || fail 'node exec'
ok 'a host pairs with the Node and runs a program there'

old=$(pid_of /opt/kleya/bin/kleya-noded)
in_box kill -9 "$old"
until_ok 'kleya-noded does not run again' runs /opt/kleya/bin/kleya-noded
[ "$(pid_of /opt/kleya/bin/kleya-noded)" != "$old" ] || fail 'kleya-noded was not killed'
log_has 'kleya-noded has failed' || fail 'the container does not hear of the failure'
until_ok 'the Node takes no programs after that' laptop node exec box -- true
ok 'a daemon that was killed runs again'

if laptop cap disable nodes --node box 2>"$files/refused"; then fail 'nodes was disabled'; fi
laptop cap enable nodes --node box
until_ok 'the Node takes no programs after cap enable' laptop node exec box -- true
ok 'a daemon can be enabled, but not disabled'

# --- A Space. The real daemon has no Space here, but must accept its arguments.
work='"unit":"kleya-spaced","instance":"work"'
ask "{\"version\":1,\"action\":\"restart\",$work}" >/dev/null
until_ok 'kleya-spaced has no log' in_box test -s /var/log/kleya/kleya-spaced@work.log
if in_box grep -qiE 'usage:|unexpected argument' /var/log/kleya/kleya-spaced@work.log; then
    fail 'kleya-spaced does not know its arguments'
fi
as_node bash -c "printf '%s\n' '#!/bin/bash' \
    'trap \"sleep 12; echo \$* >/var/lib/kleya/stored; exit 0\" TERM' \
    'while :; do sleep 0.1; done' >/opt/kleya/bin/new
    chmod 0755 /opt/kleya/bin/new && mv -f /opt/kleya/bin/new /opt/kleya/bin/kleya-spaced"
answer=$(ask "{\"version\":1,\"action\":\"restart\",$work}")
[ "$answer" = '{"version":1,"state":"running"}' ] || fail "the Space does not run: $answer"
ok 'a Space has a daemon of its own'

# --- The end
"$docker" stop -t 120 "$box" >/dev/null
[ "$("$docker" wait "$box")" = 0 ] || fail 'the container did not end with status 0'
"$docker" logs "$box" >"$files/container.log" 2>&1
grep -q 'all units have ended' "$files/container.log" || fail 'the end is not in the log'
if grep -qE 'kleya_node|node_daemon|kleya_net|iroh' "$files/container.log"; then
    fail 'the log of a daemon is in the log of the container'
fi
"$docker" commit "$box" "$image" >/dev/null
"$docker" rm -f "$box" >/dev/null
ok 'the container ends in order'

# --- The second start: no new privileges, a small disk for the logs, and a pause
start --security-opt no-new-privileges --tmpfs /var/log/kleya:size=64k,mode=0755 "$image"
until_ok 'kleyad does not run' in_box test -S /run/kleya/kleyad.sock
in_box grep -q -- '--space work --system-node\|--system-node --space work' /var/lib/kleya/stored ||
    fail 'the Space had no time to store its last edits'
ok 'the Space had 12 s to store its last edits'
in_box dd if=/dev/zero of=/var/log/kleya/filler bs=1k count=64 2>/dev/null || true
in_box kill -9 "$(pid_of /opt/kleya/bin/kleya-noded)"
until_ok 'kleya-noded does not run on a full disk' runs /opt/kleya/bin/kleya-noded
until_ok 'the supervisor gives no answer on a full disk' ask \
    '{"version":1,"action":"state","unit":"kleya-noded"}'
ok 'a full disk for the logs stops nothing'

"$docker" pause "$box" >/dev/null
sleep 7
"$docker" unpause "$box" >/dev/null
answer=$(ask '{"version":1,"action":"state","unit":"kleyad"}')
[ "$answer" = '{"version":1,"state":"running"}' ] || fail "after a pause: $answer"
ok 'all goes on after a pause'
"$docker" stop -t 120 "$box" >/dev/null
[ "$("$docker" wait "$box")" = 0 ] || fail 'the second container did not end with status 0'
"$docker" rm -f "$box" >/dev/null

# --- What must not start
"$docker" run --name "$box" "$image" /bin/bash -c \
    "chown ec2-user /etc/kleya/supervise.json && $(tail -n 1 "$files/start.sh")" \
    >"$files/refused" 2>&1 && fail 'a configuration of the account was accepted'
grep -q supervise.json "$files/refused" || fail 'the refusal does not name the file'
ok 'a configuration that the account can change is refused'
echo "all $passed checks have passed"
