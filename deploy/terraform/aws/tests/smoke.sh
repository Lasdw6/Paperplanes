#!/usr/bin/env bash
set -euo pipefail

smoke() {
    printf fixture-key | SMOKE_FIXTURE_CASE="$1" node \
        --import ./deploy/terraform/aws/tests/smoke-fixture.mjs \
        deploy/terraform/aws/hosted-smoke.mjs https://runtime.example.com --delete-after-check
}
expect_error() {
    local output
    if output="$(smoke "$1" 2>&1)"; then
        echo "Unexpected success in fixture $1" >&2
        exit 1
    fi
    grep -F "$2" <<< "$output"
    if grep -F 'AssertionError' <<< "$output"; then
        exit 1
    fi
    if [[ "$1" != invalid-id ]]; then
        grep -F 'Deleted test sandbox:' <<< "$output"
    fi
}

smoke sync
smoke async
expect_error invalid-id 'The API omitted a valid sandbox ID.'
expect_error replay-mismatch 'The create returned a different sandbox ID.'
expect_error replay-error 'fixture_replay_error'
expect_error poll-error 'fixture_poll_error'
