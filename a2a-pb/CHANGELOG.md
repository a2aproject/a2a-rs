# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.1](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.4.0...a2a-pb-v0.4.1) - 2026-12-17

### Fixed

- build the 1.85 crates without let-chains and check the MSRV in CI ([#724](https://github.com/a2aproject/a2a-rs/pull/724))

## [0.4.0](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.3.2...a2a-pb-v0.4.0) - 2026-11-26

### Fixed

- *(a2a-pb)* [**breaking**] reject a part with no content and a request with no message ([#510](https://github.com/a2aproject/a2a-rs/pull/510))
- *(pb)* write timestamps in wire form where they are serialized ([#501](https://github.com/a2aproject/a2a-rs/pull/501))
- *(a2a-pb)* keep the REQUIRED fields of ListTasksResponse and AgentCard ([#446](https://github.com/a2aproject/a2a-rs/pull/446))
- *(a2a-pb)* decode integral Value numbers as integers ([#440](https://github.com/a2aproject/a2a-rs/pull/440))
- *(a2a-pb)* generate the gRPC code into OUT_DIR ([#409](https://github.com/a2aproject/a2a-rs/pull/409))

### Other

- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))

## [0.3.2](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.3.1...a2a-pb-v0.3.2) - 2026-10-16

### Other

- updated the following local packages: a2a-lf

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.3.0...a2a-pb-v0.3.1) - 2026-09-30

### Other

- updated the following local packages: a2a-lf

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.2.1...a2a-pb-v0.3.0) - 2026-09-30

### Fixed

- *(a2a-pb)* normalize protojson timestamps to Z, not +00:00 ([#299](https://github.com/a2aproject/a2a-rs/pull/299))
- *(a2a-pb)* [**breaking**] reject out-of-range timestamps in to_proto_timestamp ([#261](https://github.com/a2aproject/a2a-rs/pull/261)) ([#266](https://github.com/a2aproject/a2a-rs/pull/266))
- *(a2a-pb)* ListTasksResponse always includes nextPageToken ([#283](https://github.com/a2aproject/a2a-rs/pull/283))

### Other

- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.2.0...a2a-pb-v0.2.1) - 2026-09-14

### Fixed

- *(a2a-pb)* ignore unknown fields in ProtoJSON decode (spec §5.7) ([#81](https://github.com/a2aproject/a2a-rs/pull/81))

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.1.8...a2a-pb-v0.2.0) - 2026-07-16

### Added

- *(slimrpc)* [**breaking**] migrate a2a-slimrpc onto native agntcy-slim-rpc ([#104](https://github.com/a2aproject/a2a-rs/pull/104))

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.1.7...a2a-pb-v0.1.8) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/a2a-pb-v0.1.6...a2a-pb-v0.1.7) - 2026-04-30

### Added

- *(a2a-pb)* upgrade tonic to 0.14, prost to 0.14, pbjson to 0.9 ([#55](https://github.com/a2aproject/a2a-rs/pull/55))

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.5...agntcy-a2a-pb-v0.1.6) - 2026-04-06

### Added

- *(server)* support push configs and gRPC list interop

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.4...agntcy-a2a-pb-v0.1.5) - 2026-04-05

### Fixed

- normalize gRPC agent card URLs

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.3...agntcy-a2a-pb-v0.1.4) - 2026-04-05

### Added

- use ProtoJSON for JSON wire payloads

### Fixed

- add missing source headers

### Other

- format ProtoJSON transport changes

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.2...agntcy-a2a-pb-v0.1.3) - 2026-04-04

### Other

- updated the following local packages: agntcy-a2a

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.1...agntcy-a2a-pb-v0.1.2) - 2026-04-03

### Other

- updated the following local packages: agntcy-a2a

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-pb-v0.1.0...agntcy-a2a-pb-v0.1.1) - 2026-04-03

### Other

- add crate readmes for crates.io

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/a2a-pb-v0.1.0) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK
