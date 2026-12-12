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

The server does not serve `SendLiveMessage`, the client cannot send one, and
the agent does not declare `tck-live-echo` or `tck-live-reject`.

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `STREAM-LIVE-001` | 1.1 | all | must | no live exchange | #658, #660 |
| `STREAM-LIVE-002` | 1.1 | all | must | no live exchange | #658, #660 |
| `STREAM-LIVE-003` | 1.1 | jsonrpc, rest | should | no live exchange | #660 |
| `STREAM-LIVE-004` | 1.1 | all | must | no live exchange | #658, #660 |
| `STREAM-LIVE-005` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-006` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-007` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-008` | 1.1 | grpc | should | no live exchange | #658 |
| `STREAM-LIVE-009` | 1.1 | all | must | method not found instead of UnsupportedOperationError | #658, #660 |
| `STREAM-LIVE-010` | 1.1 | all | must | method not found instead of TaskNotFoundError | #658, #660 |
| `STREAM-LIVE-011` | 1.1 | all | should | no live exchange | #658, #660 |
| `STREAM-LIVE-012` | 1.1 | grpc | should | no live exchange | #658 |
| `STREAM-LIVE-013` | 1.1 | all | must | no live exchange | #658, #660 |
| `STREAM-LIVE-014` | 1.1 | all | should | no live exchange | #658, #660 |
| `STREAM-LIVE-015` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-016` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-017` | 1.1 | all | must | no live exchange; a message to a running task is refused | #657, #658, #660 |
| `STREAM-LIVE-018` | 1.1 | grpc | must | no live exchange | #658 |
| `STREAM-LIVE-019` | 1.1 | grpc | should | no live exchange | #658 |
| `PUSH-DELIV-004` | 1.1 | grpc | must | needs `tck-live-reject` | #658 |
| `CLIENT-PARSE-011` | 1.1 | all | must | the client cannot send a live message | #658, #660 |

## A message to a running task

The server refuses a message to a task whose turn is still running ("task
execution is already in progress"). Once it can admit one, the agent also has to
accept it while it holds a task for `tck-hold-working`.

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `STREAM-MSGUPD-001` | 1.1 | all | should | message to a running task refused | #657 |
| `STREAM-MSGUPD-002` | 1.1 | all | must | message to a running task refused | #657 |
| `STREAM-SUB-005` | 1.1 | all | must | message to a running task refused | #657 |
| `STREAM-SUB-006` | 1.1 | all | should | message to a running task refused | #657 |
| `STREAM-TS-002` | 1.1 | all | must | message to a running task refused | #657 |

## User artifacts

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `CORE-USERART-010` | 1.1 | grpc, rest | must | the runner does not read `INVALID_PARAMS` in ErrorInfo as InvalidParamsError; passes on JSON-RPC | a2a-itk runner |
| `CORE-USERART-011` | 1.1 | all | should | needs `tck-artifact-shared`: the agent cannot accept a client update to its own artifact | #657 |

## Counts

Passed of run, local runs on 2026-12-12 with `ITK_ACTS_TRANSPORTS=jsonrpc,grpc,rest`.
"Before" for 1.0 is the base commit (4cf5dc7) against a2a-itk main. "Before"
for 1.1 is the agent serving 1.1 with its 1.1 card but none of the new
behaviours. "After" is this change on top of the long-poll change (#716), which
fixes `CORE-POLL-002` and `CORE-POLL-003`. No test was skipped.

| Binding | 1.0 before | 1.0 after | 1.1 before | 1.1 after |
| --- | --- | --- | --- | --- |
| jsonrpc | 101/101 | 102/102 | 155/186 | 168/186 |
| grpc | 88/88 | 89/89 | 141/181 | 154/181 |
| rest | 94/94 | 95/95 | 146/178 | 159/178 |
