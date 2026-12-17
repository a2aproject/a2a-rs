# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.1](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.4.0...a2a-grpc-v0.4.1) - 2026-12-17

### Fixed

- *(grpc)* send Struct error details to gRPC clients ([#515](https://github.com/a2aproject/a2a-rs/pull/515))

### Other

- *(deps)* update the lockfile and pass rustls a crypto provider ([#738](https://github.com/a2aproject/a2a-rs/pull/738))

## [0.4.0](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.11...a2a-grpc-v0.4.0) - 2026-11-26

### Fixed

- *(server)* [**breaking**] validate client message roles ([#558](https://github.com/a2aproject/a2a-rs/pull/558))
- *(a2a-pb)* [**breaking**] reject a part with no content and a request with no message ([#510](https://github.com/a2aproject/a2a-rs/pull/510))
- *(grpc)* keep status details and the gRPC code in client errors ([#508](https://github.com/a2aproject/a2a-rs/pull/508))
- *(grpc)* send every value of a service parameter ([#457](https://github.com/a2aproject/a2a-rs/pull/457))
- *(server)* enforce A2A-Version on the REST and gRPC bindings ([#443](https://github.com/a2aproject/a2a-rs/pull/443))

### Other

- remove the dependencies Rust 1.100 flags as unused ([#553](https://github.com/a2aproject/a2a-rs/pull/553))
- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(deps)* replace unmaintained rustls-pemfile and serde_yaml ([#461](https://github.com/a2aproject/a2a-rs/pull/461))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))

## [0.3.11](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.10...a2a-grpc-v0.3.11) - 2026-10-16

### Other

- updated the following local packages: a2a-lf, a2a-pb, a2a-client-lf, a2a-server-lf

## [0.3.10](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.9...a2a-grpc-v0.3.10) - 2026-10-11

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.3.9](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.8...a2a-grpc-v0.3.9) - 2026-09-30

### Other

- updated the following local packages: a2a-lf, a2a-pb, a2a-client-lf, a2a-server-lf

## [0.3.8](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.7...a2a-grpc-v0.3.8) - 2026-09-30

### Other

- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.3.7](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.6...a2a-grpc-v0.3.7) - 2026-09-15

### Other

- updated the following local packages: a2a-client-lf

## [0.3.6](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.5...a2a-grpc-v0.3.6) - 2026-09-14

### Other

- update Cargo.toml dependencies

## [0.3.5](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.4...a2a-grpc-v0.3.5) - 2026-08-27

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.3.4](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.3...a2a-grpc-v0.3.4) - 2026-08-26

### Other

- updated the following local packages: a2a-server-lf

## [0.3.3](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.2...a2a-grpc-v0.3.3) - 2026-08-25

### Other

- updated the following local packages: a2a-client-lf

## [0.3.2](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.1...a2a-grpc-v0.3.2) - 2026-07-27

### Fixed

- *(a2a-grpc)* preserve precise A2A error codes ([#114](https://github.com/a2aproject/a2a-rs/pull/114))

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.3.0...a2a-grpc-v0.3.1) - 2026-07-16

### Other

- updated the following local packages: a2a-pb, a2a-client-lf, a2a-server-lf

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.2.3...a2a-grpc-v0.3.0) - 2026-05-27

### Fixed

- Upgrade to reqwest 0.13 and refactor TLS feature flags ([#78](https://github.com/a2aproject/a2a-rs/pull/78))
- a2a-client-lf fails to compile with --no-default-features ([#75](https://github.com/a2aproject/a2a-rs/pull/75))

## [0.2.3](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.2.2...a2a-grpc-v0.2.3) - 2026-05-22

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.2.2](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.2.1...a2a-grpc-v0.2.2) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))
- align error code mappings with upstream spec fix (A2A#1627) ([#58](https://github.com/a2aproject/a2a-rs/pull/58))

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.2.0...a2a-grpc-v0.2.1) - 2026-04-30

### Fixed

- allow disabling TLS in a2a-grpc ([#60](https://github.com/a2aproject/a2a-rs/pull/60))

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/a2a-grpc-v0.1.11...a2a-grpc-v0.2.0) - 2026-04-30

### Added

- built-in TLS (rustls) support for transport factories ([#56](https://github.com/a2aproject/a2a-rs/pull/56))

## [0.1.11](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.10...agntcy-a2a-grpc-v0.1.11) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client

## [0.1.10](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.9...agntcy-a2a-grpc-v0.1.10) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.9](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.8...agntcy-a2a-grpc-v0.1.9) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.7...agntcy-a2a-grpc-v0.1.8) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-server

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.6...agntcy-a2a-grpc-v0.1.7) - 2026-04-06

### Added

- *(server)* support push configs and gRPC list interop

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.5...agntcy-a2a-grpc-v0.1.6) - 2026-04-05

### Fixed

- normalize gRPC agent card URLs

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.4...agntcy-a2a-grpc-v0.1.5) - 2026-04-05

### Fixed

- accept bare gRPC endpoints

### Other

- avoid serializing gRPC client calls

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.3...agntcy-a2a-grpc-v0.1.4) - 2026-04-04

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.2...agntcy-a2a-grpc-v0.1.3) - 2026-04-04

### Other

- updated the following local packages: agntcy-a2a, agntcy-a2a-client, agntcy-a2a-server, agntcy-a2a-pb

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.1...agntcy-a2a-grpc-v0.1.2) - 2026-04-03

### Other

- updated the following local packages: agntcy-a2a, agntcy-a2a-client, agntcy-a2a-server, agntcy-a2a-pb

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-grpc-v0.1.0...agntcy-a2a-grpc-v0.1.1) - 2026-04-03

### Other

- add crate readmes for crates.io

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/a2a-grpc-v0.1.0) - 2026-04-03

### Added

- initialize a2a-rs Rust SDK
