# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.6.0...a2a-server-lf-v0.6.1) - 2026-12-11

### Fixed

- *(a2a-server)* close the TOCTOU race on a pending input (admit a continuation under a per-task lock) ([#620](https://github.com/a2aproject/a2a-rs/pull/620))
- *(a2a-server)* treat an empty page token as the first page ([#605](https://github.com/a2aproject/a2a-rs/pull/605))
- *(a2a-server)* broadcast a cancel between turns to the waiting subscriptions ([#618](https://github.com/a2aproject/a2a-rs/pull/618))
- *(server)* pass a2a-tck CORE-CAP-003 and HTTP_JSON-SVC-001 (spec 1.0.1) ([#613](https://github.com/a2aproject/a2a-rs/pull/613))
- *(a2a-server)* begin a task stream with the task object ([#587](https://github.com/a2aproject/a2a-rs/pull/587))

### Other

- *(guides)* add the server guide ([#568](https://github.com/a2aproject/a2a-rs/pull/568))

## [0.6.0](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.5.3...a2a-server-lf-v0.6.0) - 2026-11-26

### Added

- *(rest)* serve and send the /{tenant} path prefix ([#468](https://github.com/a2aproject/a2a-rs/pull/468))
- *(server)* bound the finished tasks InMemoryTaskStore keeps ([#441](https://github.com/a2aproject/a2a-rs/pull/441))

### Fixed

- *(a2a-server)* close a message answer's stream at the message ([#588](https://github.com/a2aproject/a2a-rs/pull/588))
- distinguish encoded task IDs from REST actions ([#559](https://github.com/a2aproject/a2a-rs/pull/559))
- *(server)* close cancellation streams on push failure ([#554](https://github.com/a2aproject/a2a-rs/pull/554))
- *(server)* [**breaking**] validate client message roles ([#558](https://github.com/a2aproject/a2a-rs/pull/558))
- *(server)* finish streams on empty cancellation ([#556](https://github.com/a2aproject/a2a-rs/pull/556))
- *(a2a-pb)* [**breaking**] reject a part with no content and a request with no message ([#510](https://github.com/a2aproject/a2a-rs/pull/510))
- *(errors)* write the ErrorInfo timestamp with the Z designator ([#500](https://github.com/a2aproject/a2a-rs/pull/500))
- *(server)* push the terminal states the handler commits itself ([#498](https://github.com/a2aproject/a2a-rs/pull/498))
- *(rest)* name an error frame in a stream "error" ([#490](https://github.com/a2aproject/a2a-rs/pull/490))
- *(rest)* answer a push config deletion with an Empty body ([#489](https://github.com/a2aproject/a2a-rs/pull/489))
- *(rest)* read status=TASK_STATE_UNSPECIFIED as no filter ([#488](https://github.com/a2aproject/a2a-rs/pull/488))
- *(server)* refuse a request that skips a required extension ([#495](https://github.com/a2aproject/a2a-rs/pull/495))
- *(jsonrpc)* accept a request without params ([#494](https://github.com/a2aproject/a2a-rs/pull/494))
- *(jsonrpc)* read A2A-Version from the query parameter ([#469](https://github.com/a2aproject/a2a-rs/pull/469))
- *(server)* reject a message that does not answer the request alone ([#464](https://github.com/a2aproject/a2a-rs/pull/464))
- *(server)* apply historyLength to streamed task snapshots ([#463](https://github.com/a2aproject/a2a-rs/pull/463))
- *(server)* keep the INPUT_REQUIRED question in task history ([#462](https://github.com/a2aproject/a2a-rs/pull/462))
- *(server)* mark a task FAILED when its execution fails ([#459](https://github.com/a2aproject/a2a-rs/pull/459))
- *(rest)* pass CancelTask metadata from the request body ([#458](https://github.com/a2aproject/a2a-rs/pull/458))
- *(rest)* answer extractor rejections with google.rpc.Status ([#451](https://github.com/a2aproject/a2a-rs/pull/451))
- *(rest)* send stream errors as google.rpc.Status ([#449](https://github.com/a2aproject/a2a-rs/pull/449))
- *(server)* send push credentials of any authentication scheme ([#448](https://github.com/a2aproject/a2a-rs/pull/448))
- *(server)* omit task artifacts from ListTasks unless asked ([#447](https://github.com/a2aproject/a2a-rs/pull/447))
- *(server)* include tasks stamped at the statusTimestampAfter bound ([#445](https://github.com/a2aproject/a2a-rs/pull/445))
- *(server)* let SubscribeToTask follow a task that awaits input ([#444](https://github.com/a2aproject/a2a-rs/pull/444))
- *(server)* enforce A2A-Version on the REST and gRPC bindings ([#443](https://github.com/a2aproject/a2a-rs/pull/443))
- *(server)* send REST errors as application/json ([#455](https://github.com/a2aproject/a2a-rs/pull/455))

### Other

- remove the dependencies Rust 1.100 flags as unused ([#553](https://github.com/a2aproject/a2a-rs/pull/553))
- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))

## [0.5.3](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.5.2...a2a-server-lf-v0.5.3) - 2026-10-16

### Other

- updated the following local packages: a2a-lf, a2a-pb

## [0.5.2](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.5.1...a2a-server-lf-v0.5.2) - 2026-10-11

### Fixed

- *(a2a-server)* read the task store only when the task is unknown ([#323](https://github.com/a2aproject/a2a-rs/pull/323))
- honor task list timestamps and terminal subscribe errors ([#320](https://github.com/a2aproject/a2a-rs/pull/320))

## [0.5.1](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.5.0...a2a-server-lf-v0.5.1) - 2026-09-30

### Other

- updated the following local packages: a2a-lf, a2a-pb

## [0.5.0](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.4.4...a2a-server-lf-v0.5.0) - 2026-09-30

### Added

- *(fuzz)* Phase 3 validation targets + weekly run ([#238](https://github.com/a2aproject/a2a-rs/pull/238)) ([#264](https://github.com/a2aproject/a2a-rs/pull/264))

### Fixed

- *(server)* return InvalidParamsError (-32602) for params that fail to decode ([#305](https://github.com/a2aproject/a2a-rs/pull/305))
- *(a2a-server)* fix several SHOULD/MAY-level ACTS conformance gaps ([#302](https://github.com/a2aproject/a2a-rs/pull/302))
- *(server)* sanitize internal error messages exposed to clients ([#127](https://github.com/a2aproject/a2a-rs/pull/127))
- *(a2a-server)* screen resolved push-URL addresses at connect time ([#224](https://github.com/a2aproject/a2a-rs/pull/224)) ([#267](https://github.com/a2aproject/a2a-rs/pull/267))
- *(a2a-server)* reduce artifact updates in task snapshots ([#291](https://github.com/a2aproject/a2a-rs/pull/291))
- *(a2a-server)* backfill a missing task status timestamp ([#288](https://github.com/a2aproject/a2a-rs/pull/288))
- *(a2a-server)* keep malformed JSON-RPC bodies inside the envelope ([#282](https://github.com/a2aproject/a2a-rs/pull/282))
- *(a2a-server)* enforce the A2A-Version header on JSON-RPC ([#281](https://github.com/a2aproject/a2a-rs/pull/281))
- *(a2a-server)* validate message part content types against defaultInputModes ([#278](https://github.com/a2aproject/a2a-rs/pull/278))
- *(a2a-server)* subscribing to a terminal task reports UnsupportedOperationError ([#277](https://github.com/a2aproject/a2a-rs/pull/277))
- *(a2a-server)* reject send_message to an already-terminal task ([#276](https://github.com/a2aproject/a2a-rs/pull/276))
- *(a2a-server)* [**breaking**] enforce the spec's taskId and contextId rules ([#249](https://github.com/a2aproject/a2a-rs/pull/249))
- *(a2a-server)* [**breaking**] require TaskStore::begin_cancel instead of defaulting it ([#252](https://github.com/a2aproject/a2a-rs/pull/252))
- *(server)* protect terminal task states and make cancel transition atomic ([#126](https://github.com/a2aproject/a2a-rs/pull/126))

### Other

- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.4.4](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.4.3...a2a-server-lf-v0.4.4) - 2026-09-14

### Added

- *(a2a-server)* serve the extended Agent Card, with its own error code ([#212](https://github.com/a2aproject/a2a-rs/pull/212))

### Fixed

- *(a2a-server)* bound list responses for every store, not just the in-tree ones ([#226](https://github.com/a2aproject/a2a-rs/pull/226))
- *(a2a-server)* close the trailing-dot bypass in the push URL blocklist ([#225](https://github.com/a2aproject/a2a-rs/pull/225))
- *(server)* harden push notifications (URL validation, CRLF credentials, per-task config cap) ([#124](https://github.com/a2aproject/a2a-rs/pull/124))
- *(server)* validate list task inputs (status, pageSize, pageToken) ([#122](https://github.com/a2aproject/a2a-rs/pull/122))
- *(a2a-server)* enforce the capabilities the Agent Card declares ([#205](https://github.com/a2aproject/a2a-rs/pull/205))
- *(a2a-server)* SSE event ids, keep-alive, and a request body limit ([#202](https://github.com/a2aproject/a2a-rs/pull/202))
- *(a2a-pb)* ignore unknown fields in ProtoJSON decode (spec §5.7) ([#81](https://github.com/a2aproject/a2a-rs/pull/81))

### Other

- *(a2a-server)* pin that artifacts do not aggregate across tasks in one context ([#211](https://github.com/a2aproject/a2a-rs/pull/211))
- add authorize callback and align historyLength ([#196](https://github.com/a2aproject/a2a-rs/pull/196))

### Added

- `with_extended_agent_card` / `with_extended_agent_card_resolver` on
  `DefaultRequestHandler`, so a server can actually serve an extended Agent
  Card; configuring one also declares the capability

### Fixed

- report `EXTENDED_CARD_NOT_CONFIGURED` (-32007) when no extended card is
  configured, instead of `UNSUPPORTED_OPERATION` (-32004)

### Fixed

- apply `historyLength` on `get_task` and clamp `<= 0` on both get and list
- treat `cancel_task` on an already-`CANCELED` task as idempotent; other terminal states stay `TASK_NOT_CANCELABLE`
- assign a monotonic `id` to every SSE event, so a client can detect a gap
  and has a value for `Last-Event-ID`
- keep SSE responses alive with a 15s comment frame, so idle subscriptions
  are not dropped by intermediaries
- bound request bodies on both bindings at 10 MB, rejecting oversized ones
  with `413` instead of reading them into memory
- enforce the `AgentCapabilities` a server declares: `streaming: false` and
  `push_notifications: false` now refuse the corresponding operations instead
  of being stored and ignored. An undeclared (`None`) capability stays
  permissive, and supplying a push store no longer overrides an explicit
  `false`

### Added

- `RequestAuthorizer` callback on `DefaultRequestHandler` (`with_authorizer`)

## [0.4.3](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.4.2...a2a-server-lf-v0.4.3) - 2026-08-27

### Fixed

- *(server)* avoid buffering without subscribers ([#147](https://github.com/a2aproject/a2a-rs/pull/147))

## [0.4.2](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.4.1...a2a-server-lf-v0.4.2) - 2026-08-26

### Other

- clamp the page token offset when listing tasks ([#140](https://github.com/a2aproject/a2a-rs/pull/140))

## [0.4.1](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.4.0...a2a-server-lf-v0.4.1) - 2026-07-16

### Other

- updated the following local packages: a2a-pb

## [0.4.0](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.3.1...a2a-server-lf-v0.4.0) - 2026-05-27

### Fixed

- Upgrade to reqwest 0.13 and refactor TLS feature flags ([#78](https://github.com/a2aproject/a2a-rs/pull/78))
- a2a-client-lf fails to compile with --no-default-features ([#75](https://github.com/a2aproject/a2a-rs/pull/75))

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.3.0...a2a-server-lf-v0.3.1) - 2026-05-22

### Fixed

- *(a2a-server)* propagate HTTP headers into ServiceParams ([#70](https://github.com/a2aproject/a2a-rs/pull/70))

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.2.7...a2a-server-lf-v0.3.0) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))
- align error code mappings with upstream spec fix (A2A#1627) ([#58](https://github.com/a2aproject/a2a-rs/pull/58))

## [0.2.7](https://github.com/a2aproject/a2a-rs/compare/a2a-server-lf-v0.2.6...a2a-server-lf-v0.2.7) - 2026-04-30

### Added

- built-in TLS (rustls) support for transport factories ([#56](https://github.com/a2aproject/a2a-rs/pull/56))
- use rustls everywhere and expose TLS backend selection via feature flags ([#47](https://github.com/a2aproject/a2a-rs/pull/47))

## [0.2.6](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.5...agntcy-a2a-server-v0.2.6) - 2026-04-06

### Other

- apply rustfmt to interop changes ([#33](https://github.com/a2aproject/a2a-rs/pull/33))

## [0.2.5](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.4...agntcy-a2a-server-v0.2.5) - 2026-04-06

### Fixed

- *(interop)* align push-config JSON bindings with a2a-go ([#31](https://github.com/a2aproject/a2a-rs/pull/31))

## [0.2.4](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.3...agntcy-a2a-server-v0.2.4) - 2026-04-06

### Added

- *(a2a-server)* support resumable subscriptions and push delivery

## [0.2.3](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.2...agntcy-a2a-server-v0.2.3) - 2026-04-06

### Added

- *(server)* support push configs and gRPC list interop

## [0.2.2](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.1...agntcy-a2a-server-v0.2.2) - 2026-04-05

### Other

- updated the following local packages: agntcy-a2a, agntcy-a2a-pb

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.2.0...agntcy-a2a-server-v0.2.1) - 2026-04-05

### Added

- use ProtoJSON for JSON wire payloads

### Other

- format ProtoJSON transport changes

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.1.3...agntcy-a2a-server-v0.2.0) - 2026-04-04

### Fixed

- align HTTP+JSON REST interop

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.1.2...agntcy-a2a-server-v0.1.3) - 2026-04-04

### Fixed

- drop dotted jsonrpc aliases
- align jsonrpc and agent-card interop

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.1.1...agntcy-a2a-server-v0.1.2) - 2026-04-03

### Other

- updated the following local packages: agntcy-a2a

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-server-v0.1.0...agntcy-a2a-server-v0.1.1) - 2026-04-03

### Other

- add crate readmes for crates.io

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/a2a-server-v0.1.0) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK
