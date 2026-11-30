#!/bin/sh
# Removes the containers ci/sshd/start.sh started.
docker rm --force robotou-sshd-alpha robotou-sshd-beta >/dev/null 2>&1 || true
