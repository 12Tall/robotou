#!/bin/sh
# Run last, after server_ssh has tested the clean hosts and removed its server.
# Only the two disposable containers from start.sh are modified.
set -eu
: "${ROBOTOU_TEST_SSHD_CONFIG:?expected ci/sshd/start.sh's ssh_config}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
strip -o "$work/robotou" "${ROBOTOU_TEST_SSH_SERVER:-target/debug/robotou}"
for host in robotou-sshd-alpha robotou-sshd-beta; do
  docker cp "$work/robotou" "$host:/tmp/robotou-ci"
  docker exec -u robotou "$host" sh -ec '
    install -D -m 755 /tmp/robotou-ci /home/robotou/.robotou/bin/robotou
    mkdir /home/robotou/ci-workspace
  '
done

# Exercise the real server installer without downloading Go or third-party packages.
# A second invocation is observable even if both clients ultimately see a launcher.
docker exec -i robotou-sshd-alpha tee /usr/local/bin/go >/dev/null <<'GO'
#!/bin/sh
set -eu
test "$1" = install
test "$GOTOOLCHAIN" = local
printf 'install\n' >> "$HOME/ci-go-installs"
sleep 1
printf '#!/bin/sh\nexit 0\n' > "$GOBIN/gopls"
chmod +x "$GOBIN/gopls"
GO
docker exec robotou-sshd-alpha chmod 755 /usr/local/bin/go
docker exec -u robotou robotou-sshd-alpha sh -ec '
  cd /home/robotou/ci-workspace
  mkdir -p source/package/empty peer
  printf "from alpha\n" > "source/package/first file.txt"
  printf "hidden\n" > source/package/.hidden
'
docker exec -u robotou robotou-sshd-beta mkdir -p /home/robotou/ci-workspace/target/inbox

export ROBOTOU_HOME="$work/client"
cargo test --locked -p robotou --no-default-features --features mail --bin robotou -- --ignored --exact \
  remote_tests::sshd::shared_language_tools_and_cross_host_copy --nocapture
# Also fail if a test rename accidentally filtered out the entire acceptance gate.
docker exec -u robotou robotou-sshd-alpha sh -ec '
  test "$(wc -l < /home/robotou/ci-go-installs)" -eq 1
  test -f "/home/robotou/ci-workspace/source/package/first file.txt"
'
docker exec -u robotou robotou-sshd-beta sh -ec '
  cd /home/robotou/ci-workspace/target/inbox/package
  test -d empty
  test "$(head -1 "first file.txt")" = "from alpha"
  test "$(head -1 .hidden)" = hidden
'
