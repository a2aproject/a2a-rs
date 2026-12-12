# Copyright AGNTCY Contributors (https://github.com/agntcy)
# Copyright A2A Contributors (https://github.com/a2aproject)
# SPDX-License-Identifier: Apache-2.0
"""Tests for acts_known_gaps.py (no ACTS run needed)."""

from pathlib import Path
import unittest

from acts_known_gaps import compare, load_gaps

GAPS = """
| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `CORE-POLL-002` | 1.1 | all | should | no long-poll | #653 |
| `STREAM-LIVE-001` | 1.1 | grpc | must | no live exchange | #658 |
"""


def report(version, binding, **results):
    tests = [{"id": test.replace("_", "-"), "result": result} for test, result in results.items()]
    return {"spec_version": version, "transport": binding, "suites": [{"tests": tests}]}


class KnownGaps(unittest.TestCase):
    def test_a_row_names_a_test_its_version_and_bindings(self):
        self.assertEqual(
            load_gaps(GAPS),
            {("1.1", "CORE-POLL-002"): None, ("1.1", "STREAM-LIVE-001"): {"grpc"}},
        )

    def test_a_listed_failure_is_not_a_regression(self):
        reports = [report("1.1", "rest", CORE_POLL_002="fail")]
        self.assertEqual(compare(load_gaps(GAPS), reports), ([], []))

    def test_an_unlisted_failure_is_a_regression(self):
        reports = [
            report("1.0", "rest", CORE_POLL_002="fail"),
            report("1.1", "rest", STREAM_LIVE_001="error"),
        ]
        regressions, _ = compare(load_gaps(GAPS), reports)
        self.assertEqual(
            regressions,
            ["CORE-POLL-002 (A2A 1.0, rest)", "STREAM-LIVE-001 (A2A 1.1, rest)"],
        )

    def test_a_listed_gap_that_passes_is_reported(self):
        reports = [report("1.1", "grpc", STREAM_LIVE_001="pass", CORE_POLL_002="skip")]
        self.assertEqual(
            compare(load_gaps(GAPS), reports),
            ([], ["STREAM-LIVE-001 (A2A 1.1, grpc)"]),
        )

    def test_an_unlisted_skip_is_a_regression(self):
        reports = [report("1.1", "rest", CORE_POLL_002="skip", STREAM_LIVE_001="skip")]
        regressions, _ = compare(load_gaps(GAPS), reports)
        self.assertEqual(regressions, ["STREAM-LIVE-001 (A2A 1.1, rest): skip"])

    def test_a_report_with_no_tests_is_a_regression(self):
        empty = {"spec_version": "1.1", "transport": "rest", "suites": []}
        regressions, _ = compare(load_gaps(GAPS), [empty])
        self.assertEqual(regressions, ["no tests ran (A2A 1.1, rest)"])

    def test_a_missing_report_is_a_regression(self):
        reports = [report("1.0", "rest", CORE_POLL_002="pass")]
        expected = [("1.0", "rest"), ("1.1", "rest"), ("1.1", "grpc")]
        regressions, _ = compare(load_gaps(GAPS), reports, expected)
        self.assertEqual(regressions, ["no report (A2A 1.1, grpc)", "no report (A2A 1.1, rest)"])

    def test_every_expected_report_present_is_clean(self):
        reports = [report("1.0", "rest", CORE_POLL_002="pass"), report("1.1", "rest", X_Y="pass")]
        expected = [("1.0", "rest"), ("1.1", "rest")]
        self.assertEqual(compare(load_gaps(GAPS), reports, expected), ([], []))

    def test_the_repository_list_parses(self):
        path = Path(__file__).resolve().parent.parent / "acts" / "known-gaps.md"
        self.assertTrue(load_gaps(path.read_text(encoding="utf-8")))


if __name__ == "__main__":
    unittest.main()
