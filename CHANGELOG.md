# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This is the workspace changelog. Versions are `a2a-cli`'s, which sits at the top
of the dependency graph, and the entries include changes from every crate. Each
library also keeps its own: [a2a](a2a/CHANGELOG.md),
[a2a-client](a2a-client/CHANGELOG.md), [a2a-server](a2a-server/CHANGELOG.md),
[a2a-pb](a2a-pb/CHANGELOG.md), [a2a-grpc](a2a-grpc/CHANGELOG.md),
[a2a-slimrpc](a2a-slimrpc/CHANGELOG.md).

## [Unreleased]

## [0.5.1](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.5.0...a2a-cli-v0.5.1) - 2026-12-17

### Fixed

- *(deps)* update patch and minor ([#720](https://github.com/a2aproject/a2a-rs/pull/720))
- *(deps)* update patch and minor ([#630](https://github.com/a2aproject/a2a-rs/pull/630))
- *(deps)* update patch and minor ([#608](https://github.com/a2aproject/a2a-rs/pull/608))
- *(grpc)* send Struct error details to gRPC clients ([#515](https://github.com/a2aproject/a2a-rs/pull/515))
- build the 1.85 crates without let-chains and check the MSRV in CI ([#724](https://github.com/a2aproject/a2a-rs/pull/724))
- *(a2a-server)* close the TOCTOU race on a pending input (admit a continuation under a per-task lock) ([#620](https://github.com/a2aproject/a2a-rs/pull/620))
- *(a2a-server)* treat an empty page token as the first page ([#605](https://github.com/a2aproject/a2a-rs/pull/605))
- *(a2a-server)* broadcast a cancel between turns to the waiting subscriptions ([#618](https://github.com/a2aproject/a2a-rs/pull/618))
- *(server)* pass a2a-tck CORE-CAP-003 and HTTP_JSON-SVC-001 (spec 1.0.1) ([#613](https://github.com/a2aproject/a2a-rs/pull/613))
- *(a2a-server)* begin a task stream with the task object ([#587](https://github.com/a2aproject/a2a-rs/pull/587))
- *(slimrpc)* [**breaking**] upgrade slim to 3.6 ([#739](https://github.com/a2aproject/a2a-rs/pull/739))

### Other

- *(guides)* add the server guide ([#568](https://github.com/a2aproject/a2a-rs/pull/568))
- *(deps)* update the lockfile and pass rustls a crypto provider ([#738](https://github.com/a2aproject/a2a-rs/pull/738))
- *(slimrpc)* pin the e2e caller identity to the client's did:key ([#603](https://github.com/a2aproject/a2a-rs/pull/603))
- *(slimrpc)* name the SLIM 3.5 line in the README ([#600](https://github.com/a2aproject/a2a-rs/pull/600))
- *(slimrpc)* mark the SLIM 3.5 move as breaking in the 0.4.0 notes ([#601](https://github.com/a2aproject/a2a-rs/pull/601))

## [0.5.0](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.5...a2a-cli-v0.5.0) - 2026-11-26

### Added

- *(a2acli)* add --ca-cert and --unix-socket ([#513](https://github.com/a2aproject/a2a-rs/pull/513))
- *(a2acli)* add --save-fileparts to write raw file parts to disk ([#505](https://github.com/a2aproject/a2a-rs/pull/505))
- *(rest)* serve and send the /{tenant} path prefix ([#468](https://github.com/a2aproject/a2a-rs/pull/468))
- *(server)* bound the finished tasks InMemoryTaskStore keeps ([#441](https://github.com/a2aproject/a2a-rs/pull/441))

### Fixed

- *(a2acli)* correct --help descriptions ([#545](https://github.com/a2aproject/a2a-rs/pull/545))
- *(a2acli)* reconnect task subscribe after a connection fails mid-stream ([#511](https://github.com/a2aproject/a2a-rs/pull/511))
- *(agent-card)* serialize every card map deterministically ([#361](https://github.com/a2aproject/a2a-rs/pull/361)) ([#566](https://github.com/a2aproject/a2a-rs/pull/566))
- *(grpc)* keep status details and the gRPC code in client errors ([#508](https://github.com/a2aproject/a2a-rs/pull/508))
- *(errors)* write the ErrorInfo timestamp with the Z designator ([#500](https://github.com/a2aproject/a2a-rs/pull/500))
- *(server)* refuse a request that skips a required extension ([#495](https://github.com/a2aproject/a2a-rs/pull/495))
- *(a2a-pb)* [**breaking**] reject a part with no content and a request with no message ([#510](https://github.com/a2aproject/a2a-rs/pull/510))
- *(pb)* write timestamps in wire form where they are serialized ([#501](https://github.com/a2aproject/a2a-rs/pull/501))
- *(a2a-pb)* keep the REQUIRED fields of ListTasksResponse and AgentCard ([#446](https://github.com/a2aproject/a2a-rs/pull/446))
- *(a2a-pb)* decode integral Value numbers as integers ([#440](https://github.com/a2aproject/a2a-rs/pull/440))
- *(a2a-pb)* generate the gRPC code into OUT_DIR ([#409](https://github.com/a2aproject/a2a-rs/pull/409))
- *(client)* [**breaking**] validate JSON-RPC response correlation ([#560](https://github.com/a2aproject/a2a-rs/pull/560))
- *(client)* send statusTimestampAfter with the Z designator ([#502](https://github.com/a2aproject/a2a-rs/pull/502))
- *(client)* select the transport in the agent card's order ([#497](https://github.com/a2aproject/a2a-rs/pull/497))
- *(client)* percent-encode task and config ids in REST paths ([#450](https://github.com/a2aproject/a2a-rs/pull/450))
- *(rest)* send stream errors as google.rpc.Status ([#449](https://github.com/a2aproject/a2a-rs/pull/449))
- *(client)* report the HTTP status of a non-JSON-RPC error response ([#439](https://github.com/a2aproject/a2a-rs/pull/439))
- *(a2a-server)* close a message answer's stream at the message ([#588](https://github.com/a2aproject/a2a-rs/pull/588))
- distinguish encoded task IDs from REST actions ([#559](https://github.com/a2aproject/a2a-rs/pull/559))
- *(server)* close cancellation streams on push failure ([#554](https://github.com/a2aproject/a2a-rs/pull/554))
- *(server)* [**breaking**] validate client message roles ([#558](https://github.com/a2aproject/a2a-rs/pull/558))
- *(server)* finish streams on empty cancellation ([#556](https://github.com/a2aproject/a2a-rs/pull/556))
- *(server)* push the terminal states the handler commits itself ([#498](https://github.com/a2aproject/a2a-rs/pull/498))
- *(rest)* name an error frame in a stream "error" ([#490](https://github.com/a2aproject/a2a-rs/pull/490))
- *(rest)* answer a push config deletion with an Empty body ([#489](https://github.com/a2aproject/a2a-rs/pull/489))
- *(rest)* read status=TASK_STATE_UNSPECIFIED as no filter ([#488](https://github.com/a2aproject/a2a-rs/pull/488))
- *(jsonrpc)* accept a request without params ([#494](https://github.com/a2aproject/a2a-rs/pull/494))
- *(jsonrpc)* read A2A-Version from the query parameter ([#469](https://github.com/a2aproject/a2a-rs/pull/469))
- *(server)* reject a message that does not answer the request alone ([#464](https://github.com/a2aproject/a2a-rs/pull/464))
- *(server)* apply historyLength to streamed task snapshots ([#463](https://github.com/a2aproject/a2a-rs/pull/463))
- *(server)* keep the INPUT_REQUIRED question in task history ([#462](https://github.com/a2aproject/a2a-rs/pull/462))
- *(server)* mark a task FAILED when its execution fails ([#459](https://github.com/a2aproject/a2a-rs/pull/459))
- *(rest)* pass CancelTask metadata from the request body ([#458](https://github.com/a2aproject/a2a-rs/pull/458))
- *(rest)* answer extractor rejections with google.rpc.Status ([#451](https://github.com/a2aproject/a2a-rs/pull/451))
- *(server)* send push credentials of any authentication scheme ([#448](https://github.com/a2aproject/a2a-rs/pull/448))
- *(server)* omit task artifacts from ListTasks unless asked ([#447](https://github.com/a2aproject/a2a-rs/pull/447))
- *(server)* include tasks stamped at the statusTimestampAfter bound ([#445](https://github.com/a2aproject/a2a-rs/pull/445))
- *(server)* let SubscribeToTask follow a task that awaits input ([#444](https://github.com/a2aproject/a2a-rs/pull/444))
- *(server)* enforce A2A-Version on the REST and gRPC bindings ([#443](https://github.com/a2aproject/a2a-rs/pull/443))
- *(server)* send REST errors as application/json ([#455](https://github.com/a2aproject/a2a-rs/pull/455))
- *(grpc)* send every value of a service parameter ([#457](https://github.com/a2aproject/a2a-rs/pull/457))

### Other

- landing page and install guide ([#591](https://github.com/a2aproject/a2a-rs/pull/591))
- *(a2acli)* single-source the command reference from the README ([#549](https://github.com/a2aproject/a2a-rs/pull/549))
- *(a2acli)* drop the gRPC and SLIMRPC caveat from stream resumption ([#516](https://github.com/a2aproject/a2a-rs/pull/516))
- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))
- remove the dependencies Rust 1.100 flags as unused ([#553](https://github.com/a2aproject/a2a-rs/pull/553))
- *(deps)* replace unmaintained rustls-pemfile and serde_yaml ([#461](https://github.com/a2aproject/a2a-rs/pull/461))
- *(slimrpc)* upgrade slim to 3.5 and test with did:key identities ([#594](https://github.com/a2aproject/a2a-rs/pull/594))

## [0.4.5](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.4...a2a-cli-v0.4.5) - 2026-10-18

### Other

- update Cargo.toml dependencies

## [0.4.4](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.3...a2a-cli-v0.4.4) - 2026-10-16

### Fixed

- *(a2a)* accept an omitted empty security scope list ([#332](https://github.com/a2aproject/a2a-rs/pull/332))
- *(slimrpc)* keep slim-payload-sig and slimrpc-dir out of service params ([#358](https://github.com/a2aproject/a2a-rs/pull/358))

### Other

- update Cargo.lock dependencies
- serialize security requirements in v1.0 shape ([#359](https://github.com/a2aproject/a2a-rs/pull/359))

## [0.4.3](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.2...a2a-cli-v0.4.3) - 2026-10-14

### Fixed

- *(deps)* build on SLIM 3.4.1 ([#353](https://github.com/a2aproject/a2a-rs/pull/353))

## [0.4.2](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.1...a2a-cli-v0.4.2) - 2026-10-12

### Added

- *(slimrpc)* pass the verified caller identity to the RequestHandler ([#349](https://github.com/a2aproject/a2a-rs/pull/349))

## [0.4.1](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.4.0...a2a-cli-v0.4.1) - 2026-10-12

### Fixed

- *(deps)* build on SLIM 3.3 ([#342](https://github.com/a2aproject/a2a-rs/pull/342))

### Other

- update Cargo.lock dependencies

## [0.4.0](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.3.1...a2a-cli-v0.4.0) - 2026-10-11

### Fixed

- honor task list timestamps and terminal subscribe errors ([#320](https://github.com/a2aproject/a2a-rs/pull/320))
- *(a2a-server)* read the task store only when the task is unknown ([#323](https://github.com/a2aproject/a2a-rs/pull/323))
- *(deps)* [**breaking**] build on SLIM 3.2 ([#333](https://github.com/a2aproject/a2a-rs/pull/333))

### Other

- update Cargo.lock dependencies

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.3.0...a2a-cli-v0.3.1) - 2026-09-30

### Fixed

- *(a2a)* stop AgentInterface's derived Arbitrary from breaking round-trip ([#318](https://github.com/a2aproject/a2a-rs/pull/318))

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.2.1...a2a-cli-v0.3.0) - 2026-09-30

### Added

- *(a2acli)* task subscribe stream resumption ([#265](https://github.com/a2aproject/a2a-rs/pull/265))
- *(a2acli)* card get --validate against the A2A JSON schema ([#263](https://github.com/a2aproject/a2a-rs/pull/263))
- *(a2acli)* log raw wire messages under --debug, with unconditional redaction ([#256](https://github.com/a2aproject/a2a-rs/pull/256))
- *(a2acli)* verify card capabilities before a gated operation ([#258](https://github.com/a2aproject/a2a-rs/pull/258))
- *(a2acli)* add completion <shell> for shell completion scripts ([#255](https://github.com/a2aproject/a2a-rs/pull/255))
- *(fuzz)* protojson round trip and Agent Card fuzzing (#238 Phase 2) ([#262](https://github.com/a2aproject/a2a-rs/pull/262))
- *(fuzz)* Phase 3 validation targets + weekly run ([#238](https://github.com/a2aproject/a2a-rs/pull/238)) ([#264](https://github.com/a2aproject/a2a-rs/pull/264))

### Fixed

- *(deps)* update patch and minor ([#307](https://github.com/a2aproject/a2a-rs/pull/307))
- *(server)* sanitize internal error messages exposed to clients ([#127](https://github.com/a2aproject/a2a-rs/pull/127))
- *(deps)* update patch and minor ([#286](https://github.com/a2aproject/a2a-rs/pull/286))
- *(a2a-pb)* [**breaking**] reject out-of-range timestamps in to_proto_timestamp ([#261](https://github.com/a2aproject/a2a-rs/pull/261)) ([#266](https://github.com/a2aproject/a2a-rs/pull/266))
- *(a2a)* default optional AgentCard fields on deserialize (Refs #275) ([#284](https://github.com/a2aproject/a2a-rs/pull/284))
- *(a2a-pb)* normalize protojson timestamps to Z, not +00:00 ([#299](https://github.com/a2aproject/a2a-rs/pull/299))
- *(a2a-pb)* ListTasksResponse always includes nextPageToken ([#283](https://github.com/a2aproject/a2a-rs/pull/283))
- *(server)* return InvalidParamsError (-32602) for params that fail to decode ([#305](https://github.com/a2aproject/a2a-rs/pull/305))
- *(a2a-server)* fix several SHOULD/MAY-level ACTS conformance gaps ([#302](https://github.com/a2aproject/a2a-rs/pull/302))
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

- *(a2acli)* add a privacy policy ([#303](https://github.com/a2aproject/a2a-rs/pull/303))
- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.2.0...a2a-cli-v0.2.1) - 2026-09-15

### Added

- *(fuzz)* fuzz the SSE framing path ([#239](https://github.com/a2aproject/a2a-rs/pull/239))

### Other

- generate the workspace CHANGELOG at the repo root ([#243](https://github.com/a2aproject/a2a-rs/pull/243))

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.11...a2a-cli-v0.2.0) - 2026-09-14

### Added

- *(release)* sign the published CLI archives ([#216](https://github.com/a2aproject/a2a-rs/pull/216))
- *(a2acli)* report a malformed invocation as an error envelope ([#194](https://github.com/a2aproject/a2a-rs/pull/194))
- *(a2acli)* name a non-success or paused task outcome on stderr ([#192](https://github.com/a2aproject/a2a-rs/pull/192))
- *(a2acli)* --a2a-version flag and 1.x-bounded version negotiation ([#191](https://github.com/a2aproject/a2a-rs/pull/191))
- *(a2acli)* Agent Card reference resolution and direct --endpoint ([#190](https://github.com/a2aproject/a2a-rs/pull/190))
- *(a2acli)* overridable defaults, config precedence, and config show ([#177](https://github.com/a2aproject/a2a-rs/pull/177))
- *(a2acli)* auth, transport selection, and version-negotiation flags ([#176](https://github.com/a2aproject/a2a-rs/pull/176))
- *(a2acli)* text output mode, error envelope, and exit-code contract ([#173](https://github.com/a2aproject/a2a-rs/pull/173))
- *(a2acli)* blocking-by-default send, task polling, and message parts ([#172](https://github.com/a2aproject/a2a-rs/pull/172))
- *(a2acli)* [**breaking**] align command surface with the a2a-cli taxonomy ([#171](https://github.com/a2aproject/a2a-rs/pull/171))

### Fixed

- *(release)* use the cosign v3 bundle format when signing archives ([#230](https://github.com/a2aproject/a2a-rs/pull/230))
- *(a2a-client)* echo the selected interface's tenant on every request ([#200](https://github.com/a2aproject/a2a-rs/pull/200))

### Other

- *(a2acli)* verify stateless interaction-id handling (INTERACT_001-005) ([#174](https://github.com/a2aproject/a2a-rs/pull/174))

## [0.1.11](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.10...a2a-cli-v0.1.11) - 2026-08-27

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.1.10](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.9...a2a-cli-v0.1.10) - 2026-08-26

### Other

- updated the following local packages: a2a-server-lf

## [0.1.9](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.8...a2a-cli-v0.1.9) - 2026-08-25

### Other

- update Cargo.lock dependencies

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.7...a2a-cli-v0.1.8) - 2026-08-05

### Other

- update Cargo.lock dependencies

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.6...a2a-cli-v0.1.7) - 2026-07-16

### Other

- update Cargo.lock dependencies

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.5...a2a-cli-v0.1.6) - 2026-06-25

### Other

- *(a2acli)* bump version to 0.1.6 ([#89](https://github.com/a2aproject/a2a-rs/pull/89))

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.4...a2a-cli-v0.1.5) - 2026-05-27

### Fixed

- Upgrade to reqwest 0.13 and refactor TLS feature flags ([#78](https://github.com/a2aproject/a2a-rs/pull/78))

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.3...a2a-cli-v0.1.4) - 2026-05-22

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.2...a2a-cli-v0.1.3) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.1...a2a-cli-v0.1.2) - 2026-04-30

### Other

- updated the following local packages: a2a-client-lf

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/a2a-cli-v0.1.0...a2a-cli-v0.1.1) - 2026-04-30

### Added

- built-in TLS (rustls) support for transport factories ([#56](https://github.com/a2aproject/a2a-rs/pull/56))
- use rustls everywhere and expose TLS backend selection via feature flags ([#47](https://github.com/a2aproject/a2a-rs/pull/47))

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/a2a-cli-v0.1.0) - 2026-04-14

### Added

- migrate A2A crates to a2a-lf namespace ([#41](https://github.com/a2aproject/a2a-rs/pull/41))
- *(a2a-client)* make A2AClient generic over Transport to enable zero-cost static dispatch ([#43](https://github.com/a2aproject/a2a-rs/pull/43))
- add standalone a2acli CLI ([#38](https://github.com/a2aproject/a2a-rs/pull/38))

### Added

- add standalone `a2acli` binary crate
- add task push notification config CRUD commands
- make the package installable as `a2a-cli`