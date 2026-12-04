"""Check profile-case wiring and historical anchors without running TLA+."""
from hashlib import sha256
from pathlib import Path
import re
import subprocess
import sys

here = Path(__file__).resolve().parent
subprocess.run([sys.executable, "-B", str(here / "check-pair-source.py")], check=True)
pair_model = here / "QueueReservationsPair.tla"
assert sha256(pair_model.read_bytes()).hexdigest() == (
    "91144457fdaeb2de7d82362cbfe3ced20493567b402b60592760d081d32bdaaf"
)

model = (here / "QueueReservationsProfile.tla").read_text()
assert "EXTENDS QueueReservations\n" in model
assert not re.search(r"\b(enrolled|qualification|PairEligible|history)\b", model, re.I)
definitions = set(re.findall(
    r"^(\w+)(?:\([^\n]*\))?\s*==",
    model + (here / "QueueReservations.tla").read_text(),
    flags=re.M,
))
matrix = (here / "check-reservations.sh").read_text().splitlines()
cases = [line.split("|") for line in matrix if line.startswith("profile-")]
config_paths = {path.relative_to(here).as_posix() for path in (here / "profile-cases").glob("*.cfg")}
assert len(cases) == len(config_paths) == 23
assert {config for _, _, config, _, _ in cases} == config_paths

input_and_recovery = {
    "SecondGrantRequiresInputs", "PressurePreservesReservations",
    "RestartPreservesReservations", "RecoveryWaitsForDrain", "ReleaseNeedsEvidence",
}
passing_rules = {
    "profile-safety": (
        {"ProfileTypeOK", "ReservationsRepresentUnresolved", "WithinPhysicalCapacity",
         "RunningCovered", "HeldIsUnresolved", "UnfamiliarExclusive", "FIFO", "NoThird"},
        input_and_recovery | {"ProjectsToBaseProfile", "NoGrantOnIsolatedBudgetFailure",
                              "NoGrantWithoutConfiguredEstimate"},
    ),
    "profile-timeline-safety": ({"NoBadTimelineGrant"}, input_and_recovery),
    "profile-interactive": ({"NeverBothOrdinary"}, set()),
    "profile-no-estimate": ({"NeverBothOrdinary"}, {"NoGrantWithoutConfiguredEstimate"}),
    "profile-no-incumbent-estimate": ({"NeverBothOrdinary"}, {"NoGrantWithoutConfiguredEstimate"}),
}
assert {name for name, _, _, status, _ in cases if status == "0"} == passing_rules.keys()

seen_variants = set()
for name, module, config, expected_exit, message in cases:
    text = re.sub(r"\\\*[^\n]*", "", (here / config).read_text())
    assert module == "QueueReservationsProfile", name
    spec = re.search(r"^SPECIFICATION (SpecProfile|SpecTimeline)$", text, re.M)[1]
    timeline = {
        "profile-stale-free-slot", "profile-missing-free-slot", "profile-pressure-witness",
        "profile-c1-witness", "profile-stale-mutant", "profile-missing-mutant",
        "profile-revoke-mutant", "profile-third-mutant", "profile-timeline-safety",
        "profile-next-after-pressure", "profile-c1-fresh-slot",
        "profile-elevated-free-slot", "profile-pressure-bypass-mutant",
    }
    assert (spec == "SpecTimeline") == (name in timeline), name
    profile = re.search(r'^\s+Profile = "(\w+)"$', text, re.M)
    assert profile and profile[1] == ("Interactive" if name == "profile-interactive" else "Server"), name
    missing = re.search(r"^          ClassesWithoutEstimate = (.+)$", text, re.M)[1]
    if name in {"profile-no-incumbent-estimate", "profile-incumbent-estimate-mutant"}:
        assert missing == '{"cargo-build"}', name
    elif name in {"profile-no-estimate", "profile-estimate-mutant"}:
        assert missing == '{"cargo-check"}', name
    else:
        assert missing == "{}", name
    variant = re.search(r'^          Variant = "(\w+)"$', text, re.M)[1]
    seen_variants.add(variant)
    capacity = re.search(r"^CONSTANTS C = (\d+)$", text, re.M)[1]
    assert capacity == ("3" if variant == "third" else "2"), name
    clauses = re.split(r"^(INVARIANTS?|PROPERT(?:Y|IES))\s+", text, flags=re.M)
    invariants, properties = set(), set()
    for heading, values in zip(clauses[1::2], clauses[2::2]):
        (invariants if heading.startswith("INVARIANT") else properties).update(values.split())
    assert (invariants | properties) <= definitions, name
    if expected_exit == "0":
        assert variant == "None" and message == "No error has been found.", name
        assert (invariants, properties) == passing_rules[name], name
        continue
    kind, rule = re.fullmatch(r"(Invariant|Action property) (\w+) is violated\.", message).groups()
    assert rule in (invariants if kind == "Invariant" else properties), name
    assert expected_exit == ("12" if message.startswith("Invariant") else "13"), name
    assert (variant == "None") == rule.startswith("Never"), name

assert seen_variants == {
    "None", "stale", "missing", "noEstimate", "noIncumbent", "noScratch",
    "noCpu", "noPaging", "noPressure", "revoke", "third",
}
print("Profile lifecycle reuse, immutable pair model and 23 matrix cases checked. TLC not run.")
