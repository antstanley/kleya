#!/usr/bin/env bash
set -euo pipefail
# The launch firewall has no ingress, including during early cloud-init.
install -d -m 0755 /usr/local/libexec
cat >/usr/local/libexec/kleya-check-ssh <<'CHECK'
#!/usr/bin/env bash
set -euo pipefail
for unit in ssh.service ssh.socket sshd.service sshd.socket sshd@kleya-check.service ssh@kleya-check.service; do
    case "$(systemctl show -p LoadState --value "$unit")" in
        masked|not-found) ;;
        *) exit 1 ;;
    esac
done
listeners=$(ss -H -ltn 'sport = :22')
test -z "$listeners"
CHECK
chmod 0755 /usr/local/libexec/kleya-check-ssh
for unit in ssh.socket sshd.socket ssh.service sshd.service sshd@.service ssh@.service; do
    if systemctl is-active --quiet "$unit"; then systemctl stop "$unit"; fi
    if systemctl is-enabled --quiet "$unit"; then systemctl disable "$unit"; fi
    systemctl mask "$unit"
done
/usr/local/libexec/kleya-check-ssh
