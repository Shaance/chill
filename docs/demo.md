# Two-terminal demo

[Back to Chill](../README.md)

Run Terminal 1 from the root of the Chill source checkout.

Use two macOS terminals running zsh or Bash. Building from source requires Rust 1.89 or newer, Cargo, and a working macOS C toolchain such as Apple's Command Line Tools. The executable is `chill`. These jobs use shell commands so you can try the queue and replay before pointing it at a project.

### Terminal 1

Build the executable from this checkout and start `serve` as a background job. Once Job A is submitted, the commands print two lines to copy into Terminal 2.

```sh
cargo build --locked
cli="$PWD/target/debug/chill"
export CHILL_STATE_DIR="$(mktemp -d /tmp/chill.XXXXXX)"
state="$CHILL_STATE_DIR"
"$cli" serve &
daemon=$!
while ! "$cli" status >/dev/null 2>&1; do
    kill -0 "$daemon" 2>/dev/null || break
    sleep 0.1
done

"$cli" submit --key-file "$state/first.key" -- /bin/sh -c '
    i=0
    until [ -f "$CHILL_STATE_DIR/demo.go" ]; do
        [ "$i" -lt 600 ] || exit 70
        i=$((i + 1))
        sleep 0.2
    done
    printf "job A stdout\n"
'
printf 'cli=%q\nexport CHILL_STATE_DIR=%q\n' "$cli" "$state"
```

### Terminal 2

Paste the printed assignment and export lines first. Submit Job B, see why it is queued, then let Job A finish. Job A waits about two minutes for the release file and exits with code 70 if it never appears.

```sh
state="$CHILL_STATE_DIR"
"$cli" submit --key-file "$state/second.key" -- /bin/sh -c '
    printf "job B stdout\n"
    printf "job B stderr\n" >&2
    exit 7
'
"$cli" status --key-file "$state/second.key"
touch "$state/demo.go"
"$cli" wait --key-file "$state/first.key"
```

You can collect Job B here or paste the two setup lines into a fresh terminal and rejoin there. Run this twice with the same key file to replay the same result.

```sh
result=0
"$cli" wait --key-file "$CHILL_STATE_DIR/second.key" || result=$?
printf 'exit=%s\n' "$result"
```

Recorded on an isolated Mac, with the job ID and timing fields omitted. Both waits for Job B returned the same two streams and exit code.

```text
… queued reason=slot-occupied …
job A stdout
job B stdout
job B stderr
exit=7
```

After both jobs finish, run `kill "$daemon"` in Terminal 1 to stop the demo scheduler. The owner-private state directory stays available for replay when you start `serve` again or for manual deletion.
