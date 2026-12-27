set +x
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
# kleyad replaces the binaries in /opt/kleya/bin, so they belong to its account, and root must
# never run one. What root runs is in /usr/local/libexec/kleya, which only root can change.
install -d -m 0755 -o ec2-user -g ec2-user /opt/kleya /opt/kleya/bin
install -d -m 0755 /usr/local/libexec /usr/local/libexec/kleya /etc/kleya
install -d -m 0700 -o ec2-user -g ec2-user /var/lib/kleya /var/lib/kleya/nodes

kleya_fetch() {
    curl --proto '=https' --proto-redir '=https' -fsSL --max-time 180 "$2" -o "$work/$1"
    printf '%s  %s\n' "$3" "$work/$1" | sha256sum -c -
}
kleya_for_user() {
    install -m 0755 -o ec2-user -g ec2-user "$work/$1" "/opt/kleya/bin/$1"
}
kleya_for_root() {
    install -m 0755 "$work/$1" "/usr/local/libexec/kleya/$1"
}
