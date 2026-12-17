# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.3.0...a2a-client-lf-v0.3.1) - 2026-12-17

### Fixed

- build the 1.85 crates without let-chains and check the MSRV in CI ([#724](https://github.com/a2aproject/a2a-rs/pull/724))

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.9...a2a-client-lf-v0.3.0) - 2026-11-26

### Added

- *(rest)* serve and send the /{tenant} path prefix ([#468](https://github.com/a2aproject/a2a-rs/pull/468))

### Fixed

- *(client)* [**breaking**] validate JSON-RPC response correlation ([#560](https://github.com/a2aproject/a2a-rs/pull/560))
- *(grpc)* keep status details and the gRPC code in client errors ([#508](https://github.com/a2aproject/a2a-rs/pull/508))
- *(client)* send statusTimestampAfter with the Z designator ([#502](https://github.com/a2aproject/a2a-rs/pull/502))
- *(client)* select the transport in the agent card's order ([#497](https://github.com/a2aproject/a2a-rs/pull/497))
- *(client)* percent-encode task and config ids in REST paths ([#450](https://github.com/a2aproject/a2a-rs/pull/450))
- *(rest)* send stream errors as google.rpc.Status ([#449](https://github.com/a2aproject/a2a-rs/pull/449))
- *(client)* report the HTTP status of a non-JSON-RPC error response ([#439](https://github.com/a2aproject/a2a-rs/pull/439))

### Other

- remove the dependencies Rust 1.100 flags as unused ([#553](https://github.com/a2aproject/a2a-rs/pull/553))
- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))

## [0.2.9](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.8...a2a-client-lf-v0.2.9) - 2026-10-16

### Other

- updated the following local packages: a2a-lf, a2a-pb

## [0.2.8](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.7...a2a-client-lf-v0.2.8) - 2026-10-11

### Fixed

- honor task list timestamps and terminal subscribe errors ([#320](https://github.com/a2aproject/a2a-rs/pull/320))

## [0.2.7](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.6...a2a-client-lf-v0.2.7) - 2026-09-30

### Other

- updated the following local packages: a2a-lf, a2a-pb

## [0.2.6](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.5...a2a-client-lf-v0.2.6) - 2026-09-30

### Added

- *(a2acli)* log raw wire messages under --debug, with unconditional redaction ([#256](https://github.com/a2aproject/a2a-rs/pull/256))

### Other

- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.2.5](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.4...a2a-client-lf-v0.2.5) - 2026-09-15

### Added

- *(fuzz)* fuzz the SSE framing path ([#239](https://github.com/a2aproject/a2a-rs/pull/239))

## [0.2.4](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.3...a2a-client-lf-v0.2.4) - 2026-09-14

### Added

- *(a2acli)* auth, transport selection, and version-negotiation flags ([#176](https://github.com/a2aproject/a2a-rs/pull/176))

### Fixed

- *(a2a-client)* echo the selected interface's tenant on every request ([#200](https://github.com/a2aproject/a2a-rs/pull/200))
- *(a2a-client)* interpret residual bytes at end of a stream ([#198](https://github.com/a2aproject/a2a-rs/pull/198))

## [0.2.3](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.2...a2a-client-lf-v0.2.3) - 2026-08-27

### Fixed

- *(a2a-client)* surface JSON-RPC errors on streaming calls ([#146](https://github.com/a2aproject/a2a-rs/pull/146))

## [0.2.2](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.1...a2a-client-lf-v0.2.2) - 2026-08-25

### Fixed

- fallback to legacy REST subscribe path ([#128](https://github.com/a2aproject/a2a-rs/pull/128))

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.2.0...a2a-client-lf-v0.2.1) - 2026-07-16

### Other

- updated the following local packages: a2a-pb

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.1.17...a2a-client-lf-v0.2.0) - 2026-05-27

### Fixed

- Upgrade to reqwest 0.13 and refactor TLS feature flags ([#78](https://github.com/a2aproject/a2a-rs/pull/78))
- a2a-client-lf fails to compile with --no-default-features ([#75](https://github.com/a2aproject/a2a-rs/pull/75))

## [0.1.17](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.1.16...a2a-client-lf-v0.1.17) - 2026-05-22

### Fixed

- *(a2a-client)* unify reqwest client constructor with custom PEM support ([#68](https://github.com/a2aproject/a2a-rs/pull/68))

## [0.1.16](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.1.15...a2a-client-lf-v0.1.16) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))
- align error code mappings with upstream spec fix (A2A#1627) ([#58](https://github.com/a2aproject/a2a-rs/pull/58))

## [0.1.15](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.1.14...a2a-client-lf-v0.1.15) - 2026-04-30

### Fixed

- allow disabling TLS in a2a-grpc ([#60](https://github.com/a2aproject/a2a-rs/pull/60))

## [0.1.14](https://github.com/a2aproject/a2a-rs/compare/a2a-client-lf-v0.1.13...a2a-client-lf-v0.1.14) - 2026-04-30

### Added

- built-in TLS (rustls) support for transport factories ([#56](https://github.com/a2aproject/a2a-rs/pull/56))
- use rustls everywhere and expose TLS backend selection via feature flags ([#47](https://github.com/a2aproject/a2a-rs/pull/47))

### Fixed

- *(a2a-client)* drain parsed SSE events before re-polling byte stream ([#50](https://github.com/a2aproject/a2a-rs/pull/50))

## [0.1.13](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.12...agntcy-a2a-client-v0.1.13) - 2026-04-06

### Fixed

- *(client)* serialize create-push requests for go interop ([#35](https://github.com/a2aproject/a2a-rs/pull/35))

## [0.1.12](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.11...agntcy-a2a-client-v0.1.12) - 2026-04-06

### Other

- apply rustfmt to interop changes ([#33](https://github.com/a2aproject/a2a-rs/pull/33))

## [0.1.11](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.10...agntcy-a2a-client-v0.1.11) - 2026-04-06

### Fixed

- *(interop)* align push-config JSON bindings with a2a-go ([#31](https://github.com/a2aproject/a2a-rs/pull/31))

## [0.1.10](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.9...agntcy-a2a-client-v0.1.10) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-pb

## [0.1.9](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.8...agntcy-a2a-client-v0.1.9) - 2026-04-05

### Other

- updated the following local packages: agntcy-a2a, agntcy-a2a-pb

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.7...agntcy-a2a-client-v0.1.8) - 2026-04-05

### Added

- use ProtoJSON for JSON wire payloads

### Other

- format ProtoJSON transport changes

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.6...agntcy-a2a-client-v0.1.7) - 2026-04-04

### Fixed

- align HTTP+JSON REST interop

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.5...agntcy-a2a-client-v0.1.6) - 2026-04-04

### Fixed

- drop dotted jsonrpc aliases
- align jsonrpc and agent-card interop

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.4...agntcy-a2a-client-v0.1.5) - 2026-04-03

### Other

- updated the following local packages: agntcy-a2a

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-client-v0.1.3...agntcy-a2a-client-v0.1.4) - 2026-04-03

### Other

- add crate readmes for crates.io

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/a2a-client-v0.1.2...a2a-client-v0.1.3) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK

### Other

- release
- release

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/a2a-client-v0.1.1...a2a-client-v0.1.2) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK

### Other

- release

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/a2a-client-v0.1.0...a2a-client-v0.1.1) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK
