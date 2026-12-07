#!/bin/sh
# Installs the host key and the test client's public key from /fixture (mounted read-only), then
# runs sshd in the foreground: key login for `robotou`, the fixture's password for `robotou-pw`, no
# root. Refused logins are part of the tests, so they do not shut the client out for a while.
set -eu
install -m 600 -o root -g root /fixture/host_ed25519 /etc/ssh/ssh_host_ed25519_key
install -d -m 700 -o robotou -g robotou /home/robotou/.ssh
install -m 600 -o robotou -g robotou /fixture/authorized_keys /home/robotou/.ssh/authorized_keys
echo "robotou-pw:$(cat /fixture/password)" | chpasswd
exec /usr/sbin/sshd -D -e \
  -h /etc/ssh/ssh_host_ed25519_key \
  -o PasswordAuthentication=yes \
  -o KbdInteractiveAuthentication=no \
  -o PermitRootLogin=no \
  -o PerSourcePenalties=no \
  -o "AllowUsers=robotou robotou-pw"
