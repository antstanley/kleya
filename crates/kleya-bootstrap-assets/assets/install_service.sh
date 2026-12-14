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
install -m 0755 "$work/kleya" /usr/local/bin/kleya
install -d -m 0700 -o ec2-user -g ec2-user /var/lib/kleya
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
UMask=0077
ExecStartPre=+/usr/local/libexec/kleya-check-ssh
ExecStart=/usr/local/bin/kleya service
Restart=on-failure
RestartSec=5s
TimeoutStopSec=10s

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable kleya.service
systemctl start --no-block kleya.service
