# Errors and interop

An `A2AError` carries a protocol error code (the constants in `a2a::error_code`)
and a message. Each binding sends it in its own form. This page lists how each
code is sent, and which code a client recovers from what it receives.

## How an error is sent

Each column names the function and file it is read from.

| `error_code` | JSON-RPC `code`<br>(`A2AError::to_jsonrpc_error`, `a2a/src/errors.rs`) | HTTP status<br>(`A2AError::http_status_code`, `a2a/src/errors.rs`) | REST `error.status`<br>(`rest_grpc_status`, `a2a-server/src/rest.rs`) | gRPC status<br>(`a2a_error_to_status`, `a2a-grpc/src/errors.rs`) |
|---|---|---|---|---|
| `TASK_NOT_FOUND` | -32001 | 404 | `NOT_FOUND` | `NotFound` |
| `TASK_NOT_CANCELABLE` | -32002 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `PUSH_NOTIFICATION_NOT_SUPPORTED` | -32003 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `UNSUPPORTED_OPERATION` | -32004 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `CONTENT_TYPE_NOT_SUPPORTED` | -32005 | 400 | `INVALID_ARGUMENT` | `InvalidArgument` |
| `INVALID_AGENT_RESPONSE` | -32006 | 500 | `INTERNAL` | `Internal` |
| `EXTENDED_CARD_NOT_CONFIGURED` | -32007 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `EXTENSION_SUPPORT_REQUIRED` | -32008 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `VERSION_NOT_SUPPORTED` | -32009 | 400 | `FAILED_PRECONDITION` | `FailedPrecondition` |
| `PARSE_ERROR` | -32700 | 400 | `INVALID_ARGUMENT` | `InvalidArgument` |
| `INVALID_REQUEST` | -32600 | 400 | `INVALID_ARGUMENT` | `InvalidArgument` |
| `METHOD_NOT_FOUND` | -32601 | 501 | `UNIMPLEMENTED` | `Unimplemented` |
| `INVALID_PARAMS` | -32602 | 400 | `INVALID_ARGUMENT` | `InvalidArgument` |
| `INTERNAL_ERROR` | -32603 | 500 | `INTERNAL` | `Internal` |
| any other code | the code | 500 | `INTERNAL` | `Unknown` |

Every binding also attaches a `google.rpc.ErrorInfo` detail whose `reason` is
the name in the first column (`error_reason`, `a2a/src/errors.rs`) and whose
`domain` is `a2a-protocol.org` (`PROTOCOL_DOMAIN`, `a2a/src/errordetails.rs`):

- JSON-RPC puts it in the error's `data`, with the error's other details.
- REST answers with a `{"error": google.rpc.Status}` body, the HTTP status above
  and the `ErrorInfo` among its `details` (`rest_error_envelope`,
  `a2a-server/src/rest.rs`). A stream sends the same body as an event.
- gRPC sends it in the status details, with a `BadRequest` detail when the
  error has field violations (`a2a_error_to_status`, `a2a-grpc/src/errors.rs`).

Three HTTP-level failures in the REST binding have no A2A error code. They still
answer with the same `{"error": google.rpc.Status}` body and
`application/a2a+json` content type:

| Request | HTTP status | REST `error.status` | `ErrorInfo.reason` |
|---|---|---|---|
| Unknown path | 404 | `NOT_FOUND` | `ROUTE_NOT_FOUND` |
| Known path, wrong method | 405, with `Allow` | `UNIMPLEMENTED` | `METHOD_NOT_ALLOWED` |
| Body over the 10 MiB limit | 413 | `RESOURCE_EXHAUSTED` | `PAYLOAD_TOO_LARGE` |

`rest_http_error_response` in `a2a-server/src/rest.rs` builds these bodies. The
413 applies to the task action and cancel routes as well as the routes that
parse JSON.

## How a client reads an error

The status code alone cannot tell apart the errors that share one, such as the
`FAILED_PRECONDITION` group, so the clients read the `ErrorInfo` first.

- **Any binding:** if a detail is an `ErrorInfo` in the `a2a-protocol.org`
  domain, its `reason` gives the exact code. A `BadRequest` detail's field
  violations are appended to the message (`a2a_error_from_details`,
  `a2a/src/errors.rs`).
- **REST:** a body that is not a `{"error": ...}` envelope becomes
  `INTERNAL_ERROR` with the HTTP status and body in its message
  (`parse_rest_error`, `a2a-client/src/rest.rs`).
- **gRPC:** without a protocol `ErrorInfo`, the status code maps back as
  `NotFound` to `TASK_NOT_FOUND`, `FailedPrecondition` to
  `TASK_NOT_CANCELABLE`, `Unimplemented` to `METHOD_NOT_FOUND`,
  `InvalidArgument` to `INVALID_PARAMS` and `Internal` to `INTERNAL_ERROR`. Any
  other status becomes `INTERNAL_ERROR` with the gRPC code in its message
  (`status_to_a2a_error`, `a2a-grpc/src/errors.rs`).

## Interop tests

Two workflows run this SDK's test agent (`itk/`) against the shared
[a2a-itk](https://github.com/a2aproject/a2a-itk) harness through
`itk/run_itk.sh`. Their reports are in each workflow run.

- [ITK](https://github.com/a2aproject/a2a-rs/actions/workflows/itk.yaml)
  (`.github/workflows/itk.yaml`) runs the shared role-based scenarios from
  a2a-itk (`scenarios/traversal/` there). It runs on pull requests, in the
  merge queue and on pushes to `main`;
  [ITK nightly](https://github.com/a2aproject/a2a-rs/actions/workflows/itk-nightly.yaml)
  runs it daily.
- [ACTS](https://github.com/a2aproject/a2a-rs/actions/workflows/acts.yaml)
  (`.github/workflows/acts.yaml`) runs the ACTS conformance suite over the
  JSON-RPC, gRPC and REST bindings. It runs on pull requests that change the
  protocol crates, `itk/` or `acts/`, and on pushes to `main`;
  [ACTS nightly](https://github.com/a2aproject/a2a-rs/actions/workflows/acts-nightly.yaml)
  runs it daily. `acts/sut-behaviors.yaml` lists the ACTS behaviours the test
  agent implements.
