#!/bin/sh
# Installs the host key and the test client's public key from /fixture (mounted read-only), then
# runs sshd in the foreground: key login for `robotou` only, no passwords, no root.
set -eu
install -m 600 -o root -g root /fixture/host_ed25519 /etc/ssh/ssh_host_ed25519_key
install -d -m 700 -o robotou -g robotou /home/robotou/.ssh
install -m 600 -o robotou -g robotou /fixture/authorized_keys /home/robotou/.ssh/authorized_keys
exec /usr/sbin/sshd -D -e \
  -h /etc/ssh/ssh_host_ed25519_key \
  -o PasswordAuthentication=no \
  -o KbdInteractiveAuthentication=no \
  -o PermitRootLogin=no \
  -o AllowUsers=robotou
