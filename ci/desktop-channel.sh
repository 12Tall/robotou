#!/usr/bin/env bash
# Both native and static builds verify the exact version_line() of the installed CLI.
set -euo pipefail
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)
if [ "$STABLE" = true ]; then
    echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'
    echo "ROBOTOU_COMMIT=$GITHUB_SHA" >> "$GITHUB_ENV"
    version="$version (${GITHUB_SHA:0:7})"
else
    echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+-preview\.[0-9]+$'
    echo "ROBOTOU_PREVIEW=1" >> "$GITHUB_ENV"
fi
echo "EXPECTED_VERSION=robotou $version" >> "$GITHUB_ENV"
