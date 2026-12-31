#!/usr/bin/env bash
# Build the source archive that Pilot downloads to set up a customer's own server.
# It holds the files of one commit, without a top folder. GitHub's own source archives have one.
# Usage: build-datacenter-source.sh COMMIT DIRECTORY
set -euo pipefail

commit=$1
file=$2/paperplanes-datacenter-source.tar.gz
# The tar has the dates of the commit and gzip stores none, so a repeated build gives the same file.
git archive --format=tar "$commit" | gzip -9n > "$file"

listed=$(tar --list --gzip --file "$file")
for needed in install/install.sh install/datacenter-guard.sh install/datacenter-hosted.sh images/manifest.json; do
    grep -Fxq "$needed" <<< "$listed" || { echo "The source archive has no $needed" >&2; exit 1; }
done
