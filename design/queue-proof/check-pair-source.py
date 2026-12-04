"""Check source anchors and seed provenance. Does not execute TLA+."""
import argparse
from hashlib import sha256
from pathlib import Path
import re
import subprocess

here = Path(__file__).resolve().parent
base = here / "QueueReservations.tla"
model = (here / "QueueReservationsPair.tla").read_text()
original = "5a1aecfcceaf8de554ff38bdf55622e8fc1b2e2ba95274305ba902fd5287d9e9"

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--full-trace", type=Path, help="optionally verify original native log")
args = parser.parse_args()
assert sha256(base.read_bytes()).hexdigest() == "3c5fa73c869309a7b1956851eabcf1195a531f729642d49ea7831d61a8aabdb1"
assert subprocess.check_output(["git", "hash-object", base], text=True).strip() == "23422517732f5d75b1b04378214e3f6cea69ed11"
assert sha256((here / "QueueRecovery.tla").read_bytes()).hexdigest() == "d46881efb8cc92dbc7d1e28239f1ae36342d9f37c1174024651c8b1e504aeca5"
excerpt = (here / "pair-cases/base-seed-trace.txt").read_bytes()
assert sha256(excerpt).hexdigest() == "6ba5699a283b5837eb78f2817de52c202068bddccecb502481f95878604130fa"
if args.full_trace:
    raw = args.full_trace.read_bytes()
    assert sha256(raw).hexdigest() == original and excerpt in raw

states = re.split(r"^State \d+: <([^>]+)>\n", excerpt.decode(), flags=re.M)
assert [line.split()[0] for line in states[1::2]] == [
    "Initial", "DurablyGrant", "Spawn", "ObserveHealthy", "DurablyGrant", "Spawn"
]
seed = dict(re.findall(r"^/\\ (\w+) = (.+)$", states[8], re.M))
assert seed["sample"] == '"Healthy"' and seed["cooldown"] == "0"
seed_body = re.search(r"^InitSeed ==\n(.*?)\n\n", model, re.M|re.S)[1]
for name in ("phase","execution","class","reserved","held","evidence","up"):
    expected = f"{name} = {seed[name]}"
    assert expected.replace(" ","") in seed_body.replace(" ",""), expected
assert 'sample = IF scenario = "G10" THEN "Warning" ELSE "Healthy"' in seed_body
assert 'cooldown = IF scenario = "G10" THEN CoolingSamples ELSE 0' in seed_body
assert '/\\ sample\' = "Warning" /\\ cooldown\' = CoolingSamples' in base.read_text()

def definition(name):
    return re.search(rf"^{name}\b[^\n]*==(.*?)(?=^\w[^\n]*==|^====)",
                     model, re.S|re.M)[1]

for pred in ("PairEligible", "Reason", "QualificationMatches"):
    body = definition(pred)
    assert not re.search(r"\b(JobClass|Pair|retry|attempt|permit|phase|execution|reserved)\b", body), pred
assert 'QualificationMatches(key, TRUE)' in definition("PairEligible")
assert 'LiveInEnvelope' in definition("PairEligible")
answers = ('paging', 'notEnrolled', 'noRecord', 'wrongPair', 'wrongHost',
           'staleEpoch', 'buildChanged', 'expired', 'liveUnknown', 'outsideEnvelope', 'ok')
assert re.findall(r'"([a-z][A-Za-z]*)"', definition("Reason")) == list(answers)
expected = dict(re.findall(r'k = "(G\d+)" -> "([A-Za-z]+)"', definition("Expected")))
assert expected == {
    "G1":"noRecord", "G2":"wrongPair", "G3":"wrongHost", "G4":"staleEpoch", "G5":"expired",
    "G6":"buildChanged", "G7":"liveUnknown", "G8":"outsideEnvelope", "G9":"notEnrolled", "G10":"paging",
}
assert "Reason(Pair12) = Expected[scenario]" in definition("ReasonMatches")
assert 'EvidenceVars\' # EvidenceVars => reserved\' = reserved' in definition("NoRevokeOnEvidence")
assert "EnvP" not in definition("NoRevokeOnEvidence")
assert "Next \\/ UNCHANGED vars" in definition("ProjectsToBase")
for token in ('qualification\' = RecordFor(Pair23, host, epoch, builds)', 'live\' = "Outside"'):
    assert token in definition("QualifyNextPair")
assert "live' = qualification.envelope" in definition("RecoverReading")
assert "PairEligible(Pair23)" in definition("NeverNextPairRecovered")

required = {
    "MCPairGate":"ReasonMatches", "MCPairStaticProgress":"SerialAfterSettlement",
    "MCPairWitness":"NeverExactSecond", "MCPairDynamic":"NoRevokeOnEvidence",
    "MCPairBothOutsideWitness":"NeverBothWhileOutside", "MCPairNextOutsideWitness":"NeverExactNextPairOutside",
    "MCPairNextRecoveredWitness":"NeverNextPairRecovered", "MCPairBase":"SecondGrantExact",
    "MCPairNoHost":"SecondGrantExact", "MCPairUnknownInside":"SecondGrantExact",
    "MCPairRevoke":"NoRevokeOnEvidence", "MCPairSerialWitness":"NeverExactSecond",
    "MCPairSerialProgress":"ProgressWithExactPair",
}
for name, check in required.items():
    config = (here / "pair-cases" / f"{name}.cfg").read_text()
    assert check in config, name
    assert 'C = 2' in config and 'Fault = "None"' in config
assert len(list((here / "pair-cases").glob("*.cfg"))) == len(required)
print(f"Base/oracle pins, native seed excerpt, class-key-only evidence and {len(required)} configuration anchors checked. TLC not run.")
