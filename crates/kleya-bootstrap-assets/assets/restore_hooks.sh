cat >/usr/local/libexec/kleyad-restore <<'RESTORE'
#!/usr/bin/env bash
bin=/opt/kleya/bin/kleyad
if [ -e "$bin.pending" ]; then
    if [ -x "$bin.previous" ]; then
        mv -f -- "$bin.previous" "$bin" && echo 'kleyad: restored the previous daemon'
    fi
    rm -f -- "$bin.pending"
fi
exit 0
RESTORE
chmod 0755 /usr/local/libexec/kleyad-restore

cat >/usr/local/libexec/kleyad-unconfirmed <<'UNCONFIRMED'
#!/usr/bin/env bash
if [ -e /opt/kleya/bin/kleyad.pending ]; then
    echo 'kleyad: the pushed daemon stopped before a controller confirmed it'
    exit 1
fi
exit 0
UNCONFIRMED
chmod 0755 /usr/local/libexec/kleyad-unconfirmed
