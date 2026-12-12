# Copyright AGNTCY Contributors (https://github.com/agntcy)
# Copyright A2A Contributors (https://github.com/a2aproject)
# SPDX-License-Identifier: Apache-2.0
"""Compare ACTS reports with the known gaps listed in acts/known-gaps.md.

A test that does not pass and is not listed for its A2A version and binding is
a regression, and makes the exit status 1. So is a report with no tests, and,
given the versions and transports a run covers, a report that is missing. A
listed test that passes is printed, so the list can be pruned. Only the Python
standard library is required.

usage: acts_known_gaps.py [--versions V,...] [--transports T,...] GAPS_MD REPORT_JSON...
"""

import argparse
import itertools
import json
from pathlib import Path
import re
import sys

# A row of a gap table: | `TEST-ID` | A2A version | bindings | ...
TEST_ID = re.compile(r"^`?([A-Z][A-Z0-9]*(?:-[A-Z0-9]+)+)`?$")
FAILED = {"fail", "error"}


def load_gaps(text):
    """{(version, test id): set of bindings, or None for every binding}."""
    gaps = {}
    for line in text.splitlines():
        if not line.lstrip().startswith("|"):
            continue
        cells = [cell.strip().strip("`") for cell in line.strip().strip("|").split("|")]
        match = TEST_ID.match(cells[0]) if len(cells) >= 3 else None
        if not match:
            continue
        bindings = cells[2]
        listed = None if bindings == "all" else {b.strip() for b in bindings.split(",")}
        gaps[(cells[1], match.group(1))] = listed
    return gaps


def compare(gaps, reports, expected=()):
    """(regressions, passing gaps), each a sorted list of descriptions.

    `expected` is the (version, binding) pairs that must each have a report.
    A run that never started, or whose receiver was down, must not look clean:
    a skipped test counts as a failed one.
    """
    regressions, passing, seen = set(), set(), set()
    for report in reports:
        version, binding = report["spec_version"], report["transport"]
        seen.add((version, binding))
        tests = [test for suite in report.get("suites", []) for test in suite.get("tests", [])]
        if not tests:
            regressions.add(f"no tests ran (A2A {version}, {binding})")
        for test in tests:
            key = (version, test["id"])
            listed = key in gaps and (gaps[key] is None or binding in gaps[key])
            where = f"{test['id']} (A2A {version}, {binding})"
            result = test.get("result")
            if result == "pass":
                if listed:
                    passing.add(where)
            elif not listed:
                regressions.add(where if result in FAILED else f"{where}: {result}")
    for version, binding in sorted(set(expected) - seen):
        regressions.add(f"no report (A2A {version}, {binding})")
    return sorted(regressions), sorted(passing)


def main(argv):
    parser = argparse.ArgumentParser(description="Compare ACTS reports with the known gaps.")
    parser.add_argument("--versions", default="", help="A2A versions the run covers, comma-separated")
    parser.add_argument("--transports", default="", help="bindings the run covers, comma-separated")
    parser.add_argument("gaps", metavar="GAPS_MD")
    parser.add_argument("reports", metavar="REPORT_JSON", nargs="+")
    args = parser.parse_args(argv[1:])
    versions = [v.strip() for v in args.versions.split(",") if v.strip()]
    transports = [t.strip() for t in args.transports.split(",") if t.strip()]
    if bool(versions) != bool(transports):
        parser.error("--versions and --transports go together")
    try:
        gaps = load_gaps(Path(args.gaps).read_text(encoding="utf-8"))
        reports = [json.loads(Path(path).read_text(encoding="utf-8")) for path in args.reports]
        expected = list(itertools.product(versions, transports))
        regressions, passing = compare(gaps, reports, expected)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"Cannot compare the ACTS reports with the known gaps: {error!r}", file=sys.stderr)
        return 2
    for where in passing:
        print(f"Listed as a known gap, but passed: {where}")
    for where in regressions:
        print(f"::error::ACTS regression, not a known gap: {where}")
    print(f"{len(reports)} report(s), {len(gaps)} known gap(s), {len(regressions)} regression(s)")
    return 1 if regressions else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
