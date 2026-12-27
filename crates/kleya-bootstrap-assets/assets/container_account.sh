#!/usr/bin/env bash
# Runs once, as root, in a container of Amazon Linux 2023 without systemd.
set -euo pipefail
if ! command -v dnf >/dev/null; then
    microdnf swap -y microdnf-dnf dnf
fi
dnf install -y dnf-plugins-core findutils gzip procps-ng python3 shadow-utils sudo tar util-linux which xz
if ! id -u ec2-user >/dev/null 2>&1; then
    useradd --create-home --shell /bin/bash ec2-user
fi
# The image for EC2 gives the account the same right.
echo 'ec2-user ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/90-kleya-user
chmod 0440 /etc/sudoers.d/90-kleya-user
visudo -cqf /etc/sudoers.d/90-kleya-user
