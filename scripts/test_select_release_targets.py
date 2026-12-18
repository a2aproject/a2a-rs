# Copyright AGNTCY Contributors (https://github.com/agntcy)
# Copyright A2A Contributors (https://github.com/a2aproject)
# SPDX-License-Identifier: Apache-2.0

import json
import re
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import select_release_targets as targets

ROOT = Path(__file__).resolve().parent.parent
ALL = [target["target"] for target in targets.TARGETS]


class SelectTest(unittest.TestCase):
    def test_no_names_select_every_target(self):
        for requested in ("", "  ", ","):
            with self.subTest(requested=requested):
                self.assertEqual(targets.select(requested), targets.TARGETS)

    def test_one_name_selects_that_target_alone(self):
        chosen = targets.select("aarch64-unknown-linux-gnu")
        self.assertEqual([t["target"] for t in chosen], ["aarch64-unknown-linux-gnu"])
        self.assertEqual(chosen[0]["runner"], "ubuntu-24.04-arm")

    def test_names_may_be_separated_by_commas_or_spaces_and_repeated(self):
        chosen = targets.select("aarch64-apple-darwin, x86_64-unknown-linux-gnu aarch64-apple-darwin")
        self.assertEqual(
            [t["target"] for t in chosen],
            ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
        )

    def test_an_unknown_name_is_refused_and_named(self):
        with self.assertRaisesRegex(ValueError, "x86_64-apple-darwin"):
            targets.select("aarch64-apple-darwin x86_64-apple-darwin")

    def test_every_target_has_a_name_a_runner_and_a_triple(self):
        for target in targets.TARGETS:
            self.assertEqual(set(target), {"name", "runner", "target"})
        self.assertEqual(len(set(ALL)), len(ALL))

    def test_a_release_builds_what_the_pull_request_build_does(self):
        # release-binaries.yml checks on every pull request that a2acli
        # builds for the targets a release ships.
        workflow = (ROOT / ".github/workflows/release-binaries.yml").read_text()
        built = re.findall(r"^\s+target: (\S+)$", workflow, re.MULTILINE)
        self.assertCountEqual(built, ALL)


class MainTest(unittest.TestCase):
    def run_main(self, requested):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            argv = ["select_release_targets.py", "--github-output", str(output)]
            if requested is not None:
                argv += ["--targets", requested]
            with unittest.mock.patch("sys.argv", argv):
                status = targets.main()
            return status, output.read_text() if output.exists() else ""

    def test_the_matrix_is_written_as_one_json_line(self):
        status, written = self.run_main("aarch64-unknown-linux-gnu")
        self.assertEqual(status, 0)
        self.assertTrue(written.startswith("matrix="))
        self.assertEqual(written.count("\n"), 1)
        matrix = json.loads(written[len("matrix="):])
        self.assertEqual(
            [t["target"] for t in matrix["include"]], ["aarch64-unknown-linux-gnu"]
        )

    def test_no_targets_option_writes_every_target(self):
        status, written = self.run_main(None)
        self.assertEqual(status, 0)
        matrix = json.loads(written[len("matrix="):])
        self.assertEqual([t["target"] for t in matrix["include"]], ALL)

    def test_an_unknown_target_writes_nothing_and_fails(self):
        status, written = self.run_main("riscv64gc-unknown-linux-gnu")
        self.assertEqual(status, 1)
        self.assertEqual(written, "")


if __name__ == "__main__":
    unittest.main()
