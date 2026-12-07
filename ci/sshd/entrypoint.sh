#!/bin/sh
# Installs the host key and the test client's public key from /fixture (mounted read-only), then
# runs sshd in the foreground: key login for `robotou`, the fixture's password for `robotou-pw`, the key
# and then one of the fixture's codes for `robotou-code`, no root. Refused logins are part of the tests, so they do not shut the client out for a while.
set -eu
install -m 600 -o root -g root /fixture/host_ed25519 /etc/ssh/ssh_host_ed25519_key
install -d -m 700 -o robotou -g robotou /home/robotou/.ssh
install -m 600 -o robotou -g robotou /fixture/authorized_keys /home/robotou/.ssh/authorized_keys
echo "robotou-pw:$(cat /fixture/password)" | chpasswd
install -d -m 700 -o robotou-code -g robotou-code /home/robotou-code/.ssh
install -m 600 -o robotou-code -g robotou-code /fixture/authorized_keys /home/robotou-code/.ssh/authorized_keys
# The robotou server of `robotou-code`, which a test puts in the fixture after the build.
install -d -m 755 -o robotou-code -g robotou-code /home/robotou-code/.robotou /home/robotou-code/.robotou/bin
ln -sfn /fixture/robotou /home/robotou-code/.robotou/bin/robotou
# The authenticator's file: a secret nobody uses, and the codes, each good for one login.
{ echo JBSWY3DPEHPK3PXPJBSWY3DPEH; echo '" TOTP_AUTH'; cat /fixture/codes; } > /tmp/codes
install -m 600 -o robotou-code -g robotou-code /tmp/codes /home/robotou-code/.google_authenticator
{
  echo 'auth [success=1 default=ignore] pam_succeed_if.so quiet user != robotou-code'
  echo 'auth [success=done default=die] pam_google_authenticator.so'
  cat /etc/pam.d/sshd
} > /tmp/pam && cat /tmp/pam > /etc/pam.d/sshd
cat >> /etc/ssh/sshd_config <<CONFIG
Match User robotou-code
  KbdInteractiveAuthentication yes
  AuthenticationMethods publickey,keyboard-interactive
CONFIG
exec /usr/sbin/sshd -D -e \
  -h /etc/ssh/ssh_host_ed25519_key \
  -o PasswordAuthentication=yes \
  -o PermitRootLogin=no \
  -o PerSourcePenalties=no \
  -o "AllowUsers=robotou robotou-pw robotou-code"
