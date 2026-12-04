"""Check the labeled output of the bounded paired-release proof."""

from pathlib import Path
import subprocess
import sys


MODEL = Path(__file__).with_name("pair_release_intent.smt2")
EXPECTED = """stable P1: early or unauthorized release
unsat
stable P2: losing B while unresolved
unsat
stable P3: legacy read releases the wrong attempt
unsat
witness: two pending releases survive crash and settle independently
sat
mutant 1: beginning A overwrites pending B
sat
mutant 2: retiring A clears pending B
sat
mutant 3: early clear leaves A held without its marker after crash
sat
mutant 4: A's legacy decision releases unresolved B
sat
"""


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: check-pair-release-intent.py Z3_EXECUTABLE")
    result = subprocess.run([sys.argv[1], str(MODEL)], capture_output=True, text=True)
    print(result.stdout, end="")
    if result.returncode != 0 or result.stderr or result.stdout != EXPECTED:
        print(result.stderr, end="", file=sys.stderr)
        raise SystemExit(f"Unexpected paired-release proof transcript (Z3 exit {result.returncode})")
