"""Darwin sleep evidence. Only the real pmset reader is used for admission."""

from datetime import datetime, timezone
import re
import subprocess
import time

MIN_GAP = 1.0
# pmset timestamps have second resolution and sleep entry can precede suspension.
LOG_SLOP = 3
SAMPLE_SLOP = 0.05
POWER_EVENT = re.compile(
    r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d [+-]\d{4})\s+"
    r"(Sleep|Wake|DarkWake)\s+"
    r"(Entering Sleep state\b|(?:Dark)?Wake from\b|DarkWake to FullWake from\b)"
)


def sample():
    # Discard a sample interrupted by sleep or a long scheduler pause between
    # clock reads. The next sample remains comparable to the prior valid one.
    for _ in range(8):
        start = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        uptime = time.clock_gettime(time.CLOCK_UPTIME_RAW)
        wall = time.time()
        end = time.clock_gettime(time.CLOCK_MONOTONIC_RAW)
        if end - start <= SAMPLE_SLOP:
            return ((start + end) / 2, uptime, wall)
    raise RuntimeError("could not sample the host clocks together")


def sleep_gap(before, after):
    return (after[0] - before[0]) - (after[1] - before[1])


def power_pair(lines, armed, before, first_after, now):
    # Wall time only locates records. Reject a wall jump rather than use it as sleep.
    samples = (armed, before, first_after, now)
    if sleep_gap(before, first_after) < MIN_GAP:
        return None
    for start, end in zip(samples, samples[1:]):
        if (end[0] < start[0] or end[1] < start[1]
                or abs((end[2] - start[2]) - (end[0] - start[0])) > LOG_SLOP):
            return None
    entered = None
    pair = None
    for line in lines:
        row = POWER_EVENT.match(line)
        if row is None:
            continue
        try:
            when = datetime.strptime(row[1], "%Y-%m-%d %H:%M:%S %z").timestamp()
        except ValueError:
            continue
        if not armed[2] <= when <= now[2]:
            continue
        if row[2] == "Sleep" and row[3] == "Entering Sleep state":
            entered = when
            pair = None
        elif row[2] == "DarkWake" or row[3] == "DarkWake from":
            pair = None
        elif (row[2] == "Wake" and entered is not None
              and row[3] in ("Wake from", "DarkWake to FullWake from")):
            if (before[2] - LOG_SLOP <= entered <= first_after[2]
                    and when >= entered and when >= first_after[2] - LOG_SLOP
                    and when - entered + LOG_SLOP >= sleep_gap(before, now)):
                pair = (entered, when)
            entered = None
    return pair


def read_power(armed, before, first_after, timeout):
    result = subprocess.run(["/usr/bin/pmset", "-g", "log"], capture_output=True,
                            text=True, errors="replace", timeout=timeout)
    if result.returncode != 0:
        return False, None
    return True, power_pair(result.stdout.splitlines(), armed, before, first_after, sample())


def check_parser():
    def row(seconds, event):
        return f"2026-01-01 00:00:{seconds:02d} +0000 {event}\tfixture"

    wall = datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp()
    armed, before = (0, 0, wall), (4, 4, wall + 4)
    after, now = (15, 5, wall + 15), (22, 12, wall + 22)
    sleep = row(4, "Sleep Entering Sleep state")
    dark = row(14, "DarkWake DarkWake from")
    wake = row(20, "Wake DarkWake to FullWake from")
    assert power_pair([sleep, dark, wake], armed, before, after, now) == (wall + 4, wall + 20)
    assert power_pair([sleep, row(15, "Wake Wake from")], armed, before, after, now)
    for rows in ([sleep, dark], [wake], [wake, sleep], [sleep, row(6, "Wake Wake from")],
                 [sleep, wake, row(21, "Sleep Entering Sleep state")],
                 [sleep, wake, row(21, "Wake DarkWake from")],
                 [sleep, row(20, "Wake DarkWake from")],
                 [row(1, "Sleep Entering Sleep state"), row(2, "Wake Wake from")],
                 [row(0, "Sleep Entering Sleep state"), wake],
                 [sleep, row(26, "Wake Wake from")]):
        assert power_pair(rows, armed, before, after, now) is None
    assert power_pair([sleep, wake], armed, before, after, (22, 12, wall + 55)) is None
    assert power_pair([sleep, wake], armed, before, (15, 15, wall + 15), now) is None
    assert power_pair([sleep, wake], armed, before, (15, 5, wall + 25), now) is None
    assert power_pair([sleep, wake], armed, before, (15, 3, wall + 15), now) is None
    assert power_pair(["2026-99-01 00:00:04 +0000 Sleep Entering Sleep state", sleep, wake],
                      armed, before, after, now)
    print("PASS power parser fixtures (synthetic input)")
