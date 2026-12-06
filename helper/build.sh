#!/bin/sh
set -eu
if [ "$#" -ne 1 ]; then
    echo 'Usage: helper/build.sh /absolute/path/to/elite-studio-profile' >&2
    exit 2
fi
case "$1" in
    /*) ;;
    *) echo 'The output path must be absolute.' >&2; exit 2 ;;
esac
project=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$project"
export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-27.0}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$project/target"}
cargo build --release --locked -p elite-studio-profile
install -m 755 "$CARGO_TARGET_DIR/release/elite-studio-profile" "$1"
