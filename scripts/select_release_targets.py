#!/usr/bin/env python3
# Copyright AGNTCY Contributors (https://github.com/agntcy)
# Copyright A2A Contributors (https://github.com/a2aproject)
# SPDX-License-Identifier: Apache-2.0

"""Picks the targets a release upload builds, as a GitHub Actions matrix."""

from __future__ import annotations

import argparse
import json
import sys

# Every target a release carries, with the runner that builds it natively.
TARGETS = [
    {
        "name": "Linux x86_64",
        "runner": "ubuntu-latest",
        "target": "x86_64-unknown-linux-gnu",
    },
    {
        "name": "Linux arm64",
        "runner": "ubuntu-24.04-arm",
        "target": "aarch64-unknown-linux-gnu",
    },
    {
        "name": "macOS arm64",
        "runner": "macos-26",
        "target": "aarch64-apple-darwin",
    },
    {
        "name": "Windows x86_64",
        "runner": "windows-2025",
        "target": "x86_64-pc-windows-msvc",
    },
    {
        "name": "Windows arm64",
        "runner": "windows-11-arm",
        "target": "aarch64-pc-windows-msvc",
    },
]


def select(requested: str) -> list[dict[str, str]]:
    """The targets named in `requested`, or all of them if it names none.

    Names are separated by spaces or commas. The result keeps the order of
    `TARGETS`, and a target named twice is built once.
    """
    names = requested.replace(",", " ").split()
    if not names:
        return list(TARGETS)
    known = [target["target"] for target in TARGETS]
    unknown = [name for name in names if name not in known]
    if unknown:
        raise ValueError(
            f"unknown target {', '.join(unknown)}; known targets: {', '.join(known)}"
        )
    return [target for target in TARGETS if target["target"] in names]


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--targets",
        default="",
        help="Target triples to build, separated by spaces or commas; empty for all.",
    )
    parser.add_argument(
        "--github-output",
        required=True,
        help="Path of the GitHub Actions output file.",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        matrix = {"include": select(args.targets)}
    except ValueError as error:
        print(error, file=sys.stderr)
        return 1
    with open(args.github_output, "a", encoding="utf-8") as output:
        output.write(f"matrix={json.dumps(matrix, separators=(',', ':'))}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
