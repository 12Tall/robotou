#!/bin/sh
# Starts two throwaway SSH servers, `alpha` (127.0.0.1:2201) and `beta` (127.0.0.1:2202), and
# writes an SSH config for them in DIR. Every key is made here: the client key, and each server's
# host key, whose public half goes straight into DIR/known_hosts, so no key is ever trusted on
# first use and host key checking stays strict.
#
#   ci/sshd/start.sh DIR      then   ROBOTOU_TEST_SSHD_CONFIG=DIR/ssh_config cargo test ...
#   ci/sshd/stop.sh                  removes the containers
#
# Hosts in DIR/ssh_config:
#   alpha, beta            the two servers, each checked against its own key
#   alpha-claiming-beta    alpha's address, but expecting beta's key: a wrong host
#   alpha-unknown          alpha, with no key on record
#   alpha-new              alpha, with no key on record, where ssh asks whether to trust it
#   alpha-wrong-user       alpha, as a user that does not exist
#   alpha-password         alpha, as a user who takes no key, only the password in DIR/password
#   alpha-locked           alpha, by a key whose passphrase is in DIR/passphrase
#   alpha-code             alpha, as a user who needs the key and then a code of DIR/codes (each once)
#   closed-port            a port where nothing listens
set -eu
dir=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
chmod 700 "$dir"

ssh-keygen -q -t ed25519 -N '' -C robotou-test-client -f "$dir/client"
: > "$dir/known_hosts"
od -An -N16 -tx1 /dev/urandom | tr -d ' \n' > "$dir/passphrase"
ssh-keygen -q -t ed25519 -N "$(cat "$dir/passphrase")" -C robotou-test-locked -f "$dir/client_locked"
# Eight digits each, the first not 0.
for i in 1 2 3 4 5; do
  echo "$i$(od -An -N4 -tu4 /dev/urandom | tr -d ' \n' | awk '{ printf "%07d", $1 % 10000000 }')"
done > "$dir/codes"
od -An -N16 -tx1 /dev/urandom | tr -d ' \n' > "$dir/password"
for host in alpha beta; do
  mkdir -p "$dir/$host"
  cp "$dir/password" "$dir/$host/password"
  ssh-keygen -q -t ed25519 -N '' -C "robotou-test-$host" -f "$dir/$host/host_ed25519"
  cat "$dir/client.pub" "$dir/client_locked.pub" > "$dir/$host/authorized_keys"
  cp "$dir/codes" "$dir/$host/codes"
  echo "robotou-$host $(cut -d' ' -f1,2 "$dir/$host/host_ed25519.pub")" >> "$dir/known_hosts"
done

docker build --quiet --tag robotou-test-sshd "$here"
port=2201
for host in alpha beta; do
  docker run --detach --rm --name "robotou-sshd-$host" --hostname "robotou-$host" \
    --publish "127.0.0.1:$port:22" --volume "$dir/$host:/fixture:ro" robotou-test-sshd
  port=$((port + 1))
done

cat > "$dir/ssh_config" <<CONFIG
Host alpha
  Port 2201
  HostKeyAlias robotou-alpha
Host beta
  Port 2202
  HostKeyAlias robotou-beta
Host alpha-claiming-beta
  Port 2201
  HostKeyAlias robotou-beta
Host alpha-unknown
  Port 2201
  HostKeyAlias robotou-unknown
Host alpha-new
  Port 2201
  HostKeyAlias robotou-new
  UserKnownHostsFile $dir/known_new
  StrictHostKeyChecking ask
Host alpha-wrong-user
  Port 2201
  HostKeyAlias robotou-alpha
  User robotou-no-such-user
Host alpha-password
  Port 2201
  HostKeyAlias robotou-alpha
  User robotou-pw
Host alpha-locked
  Port 2201
  HostKeyAlias robotou-alpha
  IdentityFile $dir/client_locked
Host alpha-code
  Port 2201
  HostKeyAlias robotou-alpha
  User robotou-code
Host closed-port
  Port 2209
  HostKeyAlias robotou-closed
Host * !alpha-locked
  IdentityFile $dir/client
Host *
  HostName 127.0.0.1
  User robotou
  IdentitiesOnly yes
  IdentityAgent none
  UserKnownHostsFile $dir/known_hosts
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  CheckHostIP no
  UpdateHostKeys no
CONFIG

# Wait until both servers accept the test key.
for host in alpha beta; do
  tries=0
  until ssh -F "$dir/ssh_config" -o BatchMode=yes -o ConnectTimeout=2 "$host" true 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -ge 30 ]; then
      echo "sshd $host did not come up" >&2
      docker logs "robotou-sshd-$host" >&2 || true
      exit 1
    fi
    sleep 1
  done
done
echo "sshd fixture ready: $dir/ssh_config"
