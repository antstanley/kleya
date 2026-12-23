# kleyad runs as ec2-user. It restarts a capability after replacing its binary, and this rule
# lets it do that and nothing else, also where ec2-user has no other sudo rights.
cat >"$work/restart-rule" <<'RESTART_RULE'
ec2-user ALL=(root) NOPASSWD: /usr/bin/systemctl ^restart -- kleya-[a-z][a-z0-9-]{0,31}d(@[a-z0-9][a-z0-9-]{0,62})?[.]service$
RESTART_RULE
visudo -cqf "$work/restart-rule"
install -m 0440 "$work/restart-rule" /etc/sudoers.d/90-kleya-restart
