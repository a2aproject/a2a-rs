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

All three bindings serve `SendLiveMessage` and their clients open one (#658,
#660). JSON-RPC and REST follow A2A#2592 at 875cc2b7: every call opens a
downlink, and input to the task is a `SendMessage` with `returnImmediately`.
The corpus predates it. Its runner sends each later request of an exchange as
a second `SendLiveMessage` call and refuses the event stream that call is
answered with, so the tests with such a request fail on JSON-RPC and REST. They
are expected from the runner's source, not from a run. `STREAM-LIVE-014`, which
the earlier rule failed, is expected to pass now: a request that names a task
opens a downlink for it.

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `STREAM-LIVE-001` | 1.1 | jsonrpc, rest | must | the runner sends the later request as a second `SendLiveMessage` call, which opens a downlink, and refuses the stream | a runner change |
| `STREAM-LIVE-002` | 1.1 | jsonrpc, rest | must | the runner sends the later requests as second `SendLiveMessage` calls, which open downlinks, and refuses the streams | a runner change |
| `STREAM-LIVE-003` | 1.1 | jsonrpc, rest | should | the runner sends the later request as a second `SendLiveMessage` call and reads a bare Task as the acknowledgment, where a `SendMessage` answers `{task: ...}` | a corpus change |
| `STREAM-LIVE-011` | 1.1 | all | should | the snapshot that opens a new task lacks the client's artifacts, which follow as events | a follow-up |

## User artifacts

| Test | A2A | Bindings | Level | Reason | Fixed by |
| --- | --- | --- | --- | --- | --- |
| `CORE-USERART-010` | 1.1 | grpc, rest | must | the runner does not read `INVALID_PARAMS` in ErrorInfo as InvalidParamsError; passes on JSON-RPC | a2a-itk runner |

## Counts

Passed of run, local runs with `ITK_ACTS_TRANSPORTS=jsonrpc,grpc,rest` and
`ITK_ACTS_SPEC_VERSIONS=1.0,1.1`. "Before" is `dev-1.1` at aa6dc9f, from the
runs of 2026-12-12 and 2026-12-13; "after" is #658 and #660, run on
2026-12-16. #658 fixes 18 tests on gRPC: `STREAM-LIVE-001`, `-002`, `-004` to
`-010` and `-012` to `-019`, and `PUSH-DELIV-004`. #660 fixes `STREAM-LIVE-001`,
`-002`, `-004`, `-009`, `-010`, `-013`, `-017` and `CLIENT-PARSE-011` on
JSON-RPC and REST, and `CLIENT-PARSE-011` on gRPC. `PUSH-VER-003`, which failed
on REST in the earlier run, passed on all three. No test was skipped.

| Binding | 1.0 before | 1.0 after | 1.1 before | 1.1 after |
| --- | --- | --- | --- | --- |
| jsonrpc | 102/102 | 102/102 | 175/186 | 183/186 |
| grpc | 89/89 | 89/89 | 160/181 | 179/181 |
| rest | 95/95 | 95/95 | 165/178 | 174/178 |
