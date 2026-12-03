#!/bin/sh
set -eu

root=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/wc-replay-mutant.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM

mkdir "$scratch/source"
cp "$root/Cargo.toml" "$root/Cargo.lock" "$scratch/source/"
cp -R "$root/src" "$scratch/source/"
cd "$scratch/source"
patch="$root/design/code-proof/drop-replay-fence.patch"
probe="$root/design/code-proof/probe.py"
export CARGO_TARGET_DIR="${WC_PROOF_TARGET_DIR:-$scratch/target}"
binary="$CARGO_TARGET_DIR/debug/chill"

git apply "$patch"
cargo build --locked --offline --jobs 2
status=0
python3 "$probe" "$binary" > "$scratch/mutant.log" 2>&1 || status=$?
expected='RuntimeError: fresh B started beside unresolved A; B observed overlap'
if [ "$status" -ne 1 ] || ! grep -Fxq "$expected" "$scratch/mutant.log"; then
    cat "$scratch/mutant.log" >&2
    printf 'Replay mutant exited %s (expected exit 1 and the overlap observation)\n' "$status" >&2
    exit 1
fi
cat "$scratch/mutant.log"

git apply -R "$patch"
diff -r src "$root/src"
cargo build --locked --offline --jobs 2
python3 "$probe" "$binary"
