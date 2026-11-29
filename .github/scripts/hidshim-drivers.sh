#!/usr/bin/env bash
# Downloads a hidshim driver zip of the hidshim tag in crates/backend/Cargo.toml, checks it against
# the checksum kept beside the tag (not one from the same release), unpacks it and exports
# HIDSHIM_DRIVER_DIR. Usage: hidshim-drivers.sh <zip name> <checksum key>
set -euo pipefail
zip=$1
key=$2
manifest=crates/backend/Cargo.toml
tag=$(sed -n 's/^hidshim = .*tag = "\([^"]*\)".*/\1/p' "$manifest")
sum=$(sed -n "s/^$key = \"\([0-9a-f]\{64\}\)\"\$/\1/p" "$manifest")
test -n "$tag" && test -n "$sum"
dir="$RUNNER_TEMP/hidshim-$key"
gh release download "$tag" --repo janeblower/hidshim --pattern "$zip" --dir "$dir"
echo "$sum  $dir/$zip" | sha256sum -c -
unzip -q "$dir/$zip" -d "$dir/drivers"
echo "HIDSHIM_DRIVER_DIR=$dir/drivers" >> "$GITHUB_ENV"
