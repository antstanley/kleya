set +x
set -euo pipefail
/usr/local/libexec/kleya-check-ssh
case "$(uname -m)" in
    aarch64) artifact='KLEYA_ARM_URL'; checksum='KLEYA_ARM_SHA' ;;
    x86_64) artifact='KLEYA_X86_URL'; checksum='KLEYA_X86_SHA' ;;
    *) echo 'unsupported Kleya service architecture' >&2; exit 1 ;;
esac
test -n "$checksum"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
case "$artifact" in
    s3://*) timeout 180 aws s3 cp --only-show-errors "$artifact" "$work/kleya" ;;
    https://*) curl --proto '=https' --proto-redir '=https' -fsSL --max-time 180 "$artifact" -o "$work/kleya" ;;
    *) exit 1 ;;
esac
printf '%s  %s\n' "$checksum" "$work/kleya" | sha256sum -c -
# The service replaces its own executable when its controller pushes a new
# one, so the executable and its directory belong to the service's user.
install -d -m 0755 -o ec2-user -g ec2-user /opt/kleya /opt/kleya/bin
install -m 0755 -o ec2-user -g ec2-user "$work/kleya" /opt/kleya/bin/kleya
ln -sfn /opt/kleya/bin/kleya /usr/local/bin/kleya
install -d -m 0700 -o ec2-user -g ec2-user /var/lib/kleya
# A pushed service is on probation until a controller has seen it working.
# One that exits before that is replaced by the service it replaced.
cat >/usr/local/libexec/kleya-restore <<'RESTORE'
#!/usr/bin/env bash
bin=/opt/kleya/bin/kleya
if [ -e "$bin.pending" ]; then
    if [ -x "$bin.previous" ]; then
        mv -f -- "$bin.previous" "$bin" && echo 'kleya: restored the previous service'
    fi
    rm -f -- "$bin.pending"
fi
exit 0
RESTORE
chmod 0755 /usr/local/libexec/kleya-restore
# The unit starts a service again only after a failure. A pushed service
# that exits cleanly while it is on probation would leave the box without
# one, and nothing else reaches a box. This step runs after every stop, as
# the service's user, and turns that exit into a failure. The unit then
# starts again and the step above restores the previous service. systemd
# never restarts a unit that an administrator stopped, so a stop during a
# probation ends as failed and stays stopped, and the previous service is
# restored at the next start.
cat >/usr/local/libexec/kleya-unconfirmed <<'UNCONFIRMED'
#!/usr/bin/env bash
if [ -e /opt/kleya/bin/kleya.pending ]; then
    echo 'kleya: the pushed service stopped before a controller confirmed it'
    exit 1
fi
exit 0
UNCONFIRMED
chmod 0755 /usr/local/libexec/kleya-unconfirmed
cat >/etc/kleya-service.json <<'CONFIG'
KLEYA_PUBLIC_CONFIG
CONFIG
cat >/etc/systemd/system/kleya.service <<'UNIT'
[Unit]
Description=Kleya remote development service
After=network-online.target cloud-final.service
Wants=network-online.target

[Service]
User=ec2-user
WorkingDirectory=/home/ec2-user
ExecStartPre=+/usr/local/libexec/kleya-check-ssh
ExecStartPre=/usr/local/libexec/kleya-restore
ExecStart=/opt/kleya/bin/kleya service
ExecStopPost=/usr/local/libexec/kleya-unconfirmed
Restart=on-failure
RestartSec=5s
TimeoutStopSec=10s

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable kleya.service
systemctl start --no-block kleya.service
