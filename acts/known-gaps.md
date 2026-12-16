# Known ACTS gaps

Tests the ITK agent fails today, and what fixes each one. The ACTS workflow
compares every report with this list (`scripts/acts_known_gaps.py`): a test
that does not pass and is not listed is a regression, as is a report with no
tests or a missing one, and a listed test that passes is printed so it can be
removed here. A row names the test, the A2A version, and
the bindings it fails on (`all`, or a comma-separated list of `jsonrpc`,
`grpc` and `rest`). The A2A 1.0 corpus has no gaps.

Corpus: `scenarios/acts` of a2aproject/a2a-itk@15574694c7e1, a mirror of
`tests/acts` of a2aproject/A2A@cb936a75 (A2A#2468).

## Live messages

gRPC serves `SendLiveMessage` and its client opens one (#658). The JSON-RPC and
REST bindings do not yet (#660).

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `STREAM-LIVE-001` | 1.1 | jsonrpc, rest | must | no live exchange | #660 |
| `STREAM-LIVE-002` | 1.1 | jsonrpc, rest | must | no live exchange | #660 |
| `STREAM-LIVE-003` | 1.1 | jsonrpc, rest | should | no live exchange | #660 |
| `STREAM-LIVE-004` | 1.1 | jsonrpc, rest | must | no live exchange | #660 |
| `STREAM-LIVE-009` | 1.1 | jsonrpc, rest | must | method not found instead of UnsupportedOperationError | #660 |
| `STREAM-LIVE-010` | 1.1 | jsonrpc, rest | must | method not found instead of TaskNotFoundError | #660 |
| `STREAM-LIVE-011` | 1.1 | all | should | grpc: the snapshot that opens a new task lacks the client's artifacts, which follow as events; jsonrpc, rest: no live exchange | #660, a follow-up |
| `STREAM-LIVE-013` | 1.1 | jsonrpc, rest | must | no live exchange | #660 |
| `STREAM-LIVE-014` | 1.1 | jsonrpc, rest | should | no live exchange | #660 |
| `STREAM-LIVE-017` | 1.1 | jsonrpc, rest | must | no live exchange | #660 |
| `CLIENT-PARSE-011` | 1.1 | all | must | the fixture is a JSON-RPC stream, which the client cannot send a live message over yet | #660 |

## User artifacts

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `CORE-USERART-010` | 1.1 | grpc, rest | must | the runner does not read `INVALID_PARAMS` in ErrorInfo as InvalidParamsError; passes on JSON-RPC | a2a-itk runner |

## Counts

Passed of run, local runs with `ITK_ACTS_TRANSPORTS=jsonrpc,grpc,rest` and
`ITK_ACTS_SPEC_VERSIONS=1.0,1.1`. "Before" is `dev-1.1` at aa6dc9f, from the
runs of 2026-12-12 and 2026-12-13; "after" is #658, run on 2026-12-16. It fixes
18 tests on gRPC: `STREAM-LIVE-001`, `-002`, `-004` to `-010` and `-012` to
`-019`, and `PUSH-DELIV-004`. `PUSH-VER-003`, which failed on REST in the
earlier run, passed on all three. No test was skipped.

| Binding | 1.0 before | 1.0 after | 1.1 before | 1.1 after |
| --- | --- | --- | --- | --- |
| jsonrpc | 102/102 | 102/102 | 175/186 | 175/186 |
| grpc | 89/89 | 89/89 | 160/181 | 178/181 |
| rest | 95/95 | 95/95 | 165/178 | 166/178 |
