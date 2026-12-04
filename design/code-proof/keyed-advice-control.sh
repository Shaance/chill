#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/chill-keyed-advice.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
cp "$root/Cargo.toml" "$root/Cargo.lock" "$scratch/"
cp -R "$root/src" "$scratch/"
cd "$scratch"
export CARGO_TARGET_DIR="$scratch/target"

name=scheduler::overlap_tests::keyed_observe_reports_the_operands_used_at_the_checked_sample
run_test() {
    status=0
    cargo test --locked --offline --jobs 2 --bin chill "$name" -- --exact --color never \
        > "$scratch/test.log" 2>&1 || status=$?
    cat "$scratch/test.log"
}

# The Linux suite has already run the stable test. In this scratch copy only,
# change the reported operand after eligibility and the sample stamp are fixed.
git apply <<'PATCH'
--- a/src/scheduler.rs
+++ b/src/scheduler.rs
@@ -126,7 +126,13 @@ impl GrantCheck {
                 Some(host_memory::Level::Critical) => Pressure::Critical,
                 None => Pressure::Unavailable,
             }),
-            inputs: Some(sample.map_or_else(Default::default, |host| host.inputs)),
+            inputs: Some(sample.map_or_else(Default::default, |host| {
+                let mut inputs = host.inputs;
+                if let Some(paging) = inputs.paging.as_mut() {
+                    paging.swap_out_pages = paging.swap_in_pages;
+                }
+                inputs
+            })),
         })
     }
 }
PATCH

run_test
test "$status" -eq 101
grep -Fxq "test $name ... FAILED" "$scratch/test.log"
# Cargo also returns 101 for compile errors. Match the named test's exact panic and values.
awk -v name="$name" '
    BEGIN { quote = sprintf("%c", 39) }
    index($0, "thread " quote name quote " ") == 1 && index($0, "panicked at ") {
        if (getline > 0 && /failed: keyed swap-out operand at 1019$/ &&
            getline > 0 && $0 ~ /^[[:space:]]*left: Number\(5\)$/ &&
            getline > 0 && $0 ~ /^[[:space:]]*right: Number\(11\)$/) found = 1
    }
    END { exit !found }
' "$scratch/test.log"

cp "$root/src/scheduler.rs" src/scheduler.rs
diff -r "$root/src" src
run_test
test "$status" -eq 0
grep -Fxq "test $name ... ok" "$scratch/test.log"
