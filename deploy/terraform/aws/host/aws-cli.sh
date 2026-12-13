#!/usr/bin/env bash

install_aws_cli_v2() (
    set -euo pipefail
    umask 077
    # The archive digest was recorded after verifying the AWS CLI Team
    # signature (FB5DB77FD5C118B80511ADA8A6310ACC4672475C).
    version=2.34.0
    sha256=f7137e1c4d6d5cae31fbdcfd1fe03784b71e46aead36ba046674a694e1623aa6
    stage="$(mktemp -d)"
    trap 'rm -rf -- "$stage"' EXIT
    archive="$stage/awscliv2.zip"
    curl -fsSL --retry 3 --proto '=https' \
        "https://awscli.amazonaws.com/awscli-exe-linux-x86_64-$version.zip" -o "$archive"
    printf '%s  %s\n' "$sha256" "$archive" | sha256sum --check --strict
    unzip -q "$archive" -d "$stage"
    "$stage/aws/install" --bin-dir /usr/local/bin --install-dir /usr/local/aws-cli --update
    # The vendor installer updates a tree and symlinks across two directories.
    sync
    /usr/local/bin/aws --version | grep -F "aws-cli/$version "
)
