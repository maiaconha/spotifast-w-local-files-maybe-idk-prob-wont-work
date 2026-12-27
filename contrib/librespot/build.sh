#!/bin/sh
# Runs cargo with librespot patched to list and play WAV and M4A local files,
# and to take back what an earlier run read from each file:
#
#   contrib/librespot/build.sh build --release
#
# The change waits in local-files.patch until librespot has it. It is applied to a
# copy of the revision Cargo.toml names, in target/librespot-patched, and
# Cargo.lock is put back afterwards.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
cd "$root"

rev=$(sed -n 's/^librespot-playback = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
source=$root/target/librespot-patched
stamp=$rev-$(git hash-object "$here/local-files.patch")
if [ "$(cat "$source/.stamp" 2>/dev/null)" != "$stamp" ]; then
    rm -rf "$source"
    git init -q "$source"
    git -C "$source" fetch -q --depth 1 https://github.com/crmne/librespot "$rev"
    git -C "$source" checkout -q FETCH_HEAD
    git -C "$source" apply "$here/local-files.patch"
    echo "$stamp" >"$source/.stamp"
fi

# All of them, so that one copy of each exists.
for crate in audio connect core metadata oauth playback protocol; do
    set -- --config "patch.crates-io.librespot-$crate.path='$source/$crate'" "$@"
done

lock=$(mktemp)
cp Cargo.lock "$lock"
trap 'cp "$lock" Cargo.lock; rm -f "$lock"' EXIT INT TERM
SPOTIFAST_PATCHED_LIBRESPOT=1 cargo "$@"
