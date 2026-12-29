# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.4.0...a2a-slimrpc-v0.5.0) - 2026-12-17

### Fixed

- *(slimrpc)* [**breaking**] upgrade slim to 3.6 ([#739](https://github.com/a2aproject/a2a-rs/pull/739))

### Other

- *(slimrpc)* pin the e2e caller identity to the client's did:key ([#603](https://github.com/a2aproject/a2a-rs/pull/603))
- *(slimrpc)* name the SLIM 3.5 line in the README ([#600](https://github.com/a2aproject/a2a-rs/pull/600))
- *(slimrpc)* mark the SLIM 3.5 move as breaking in the 0.4.0 notes ([#601](https://github.com/a2aproject/a2a-rs/pull/601))

## [0.4.0](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.5...a2a-slimrpc-v0.4.0) - 2026-11-26

### Fixed

- *(a2a-pb)* [**breaking**] reject a part with no content and a request with no message ([#510](https://github.com/a2aproject/a2a-rs/pull/510))

### Breaking changes

- *(slimrpc)* **breaking:** the SLIM crates moved to 3.5 (`agntcy-slim-rpc` 3.5, `agntcy-slim-auth` 0.19, `agntcy-slim-config` 0.18). `SlimApp` and the `slim_rpc` types are public API, so a caller still on SLIM 3.4 ends up with two copies of `slim_auth` and must move to the same versions ([#594](https://github.com/a2aproject/a2a-rs/pull/594))

### Other

- *(slimrpc)* upgrade slim to 3.5 and test with did:key identities ([#594](https://github.com/a2aproject/a2a-rs/pull/594))
- document the crates at crate level and fix the rustdoc errors ([#541](https://github.com/a2aproject/a2a-rs/pull/541))
- *(readme)* install the crates with cargo add ([#408](https://github.com/a2aproject/a2a-rs/pull/408))

## [0.3.5](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.4...a2a-slimrpc-v0.3.5) - 2026-10-18

### Other

- update Cargo.toml dependencies

## [0.3.4](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.3...a2a-slimrpc-v0.3.4) - 2026-10-16

### Fixed

- *(slimrpc)* keep slim-payload-sig and slimrpc-dir out of service params ([#358](https://github.com/a2aproject/a2a-rs/pull/358))

## [0.3.3](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.2...a2a-slimrpc-v0.3.3) - 2026-10-14

### Fixed

- *(deps)* build on SLIM 3.4.1 ([#353](https://github.com/a2aproject/a2a-rs/pull/353))

## [0.3.2](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.1...a2a-slimrpc-v0.3.2) - 2026-10-12

### Added

- *(slimrpc)* pass the verified caller identity to the RequestHandler ([#349](https://github.com/a2aproject/a2a-rs/pull/349))

## [0.3.1](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.3.0...a2a-slimrpc-v0.3.1) - 2026-10-12

### Fixed

- *(deps)* build on SLIM 3.3 ([#342](https://github.com/a2aproject/a2a-rs/pull/342))

## [0.3.0](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.11...a2a-slimrpc-v0.3.0) - 2026-10-11

### Fixed

- *(deps)* [**breaking**] build on SLIM 3.2 ([#333](https://github.com/a2aproject/a2a-rs/pull/333))

## [0.2.11](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.10...a2a-slimrpc-v0.2.11) - 2026-09-30

### Other

- updated the following local packages: a2a-lf, a2a-pb, a2a-client-lf, a2a-server-lf

## [0.2.10](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.9...a2a-slimrpc-v0.2.10) - 2026-09-30

### Added

- *(fuzz)* Phase 3 validation targets + weekly run ([#238](https://github.com/a2aproject/a2a-rs/pull/238)) ([#264](https://github.com/a2aproject/a2a-rs/pull/264))

### Other

- add the A2A Contributors copyright line to every header ([#260](https://github.com/a2aproject/a2a-rs/pull/260))

## [0.2.9](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.8...a2a-slimrpc-v0.2.9) - 2026-09-15

### Other

- updated the following local packages: a2a-client-lf

## [0.2.8](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.7...a2a-slimrpc-v0.2.8) - 2026-09-14

### Other

- updated the following local packages: a2a-lf, a2a-pb, a2a-client-lf, a2a-server-lf

## [0.2.7](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.6...a2a-slimrpc-v0.2.7) - 2026-08-27

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.2.6](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.5...a2a-slimrpc-v0.2.6) - 2026-08-26

### Other

- updated the following local packages: a2a-server-lf

## [0.2.5](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.4...a2a-slimrpc-v0.2.5) - 2026-08-25

### Other

- update Cargo.toml dependencies

## [0.2.4](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.3...a2a-slimrpc-v0.2.4) - 2026-08-05

### Other

- update Cargo.toml dependencies

## [0.2.3](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.2...a2a-slimrpc-v0.2.3) - 2026-07-22

### Added

- *(slimrpc)* add Collaborate — many-to-many messaging on SLIM group channels ([#111](https://github.com/a2aproject/a2a-rs/pull/111))

## [0.2.2](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.1...a2a-slimrpc-v0.2.2) - 2026-07-21

### Fixed

- *(slimrpc)* migrate a2a-slimrpc onto slim 0.14 native crates ([#109](https://github.com/a2aproject/a2a-rs/pull/109))

## [0.2.1](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.2.0...a2a-slimrpc-v0.2.1) - 2026-07-17

### Other

- update Cargo.toml dependencies

## [0.2.0](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.13...a2a-slimrpc-v0.2.0) - 2026-07-16

### Added

- *(slimrpc)* [**breaking**] migrate a2a-slimrpc onto native agntcy-slim-rpc ([#104](https://github.com/a2aproject/a2a-rs/pull/104))

## [0.1.13](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.12...a2a-slimrpc-v0.1.13) - 2026-05-27

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.1.12](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.11...a2a-slimrpc-v0.1.12) - 2026-05-22

### Other

- updated the following local packages: a2a-client-lf, a2a-server-lf

## [0.1.11](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.10...a2a-slimrpc-v0.1.11) - 2026-05-11

### Fixed

- use TaskPushNotificationConfig v1.0.0 ([#66](https://github.com/a2aproject/a2a-rs/pull/66))
- align error code mappings with upstream spec fix (A2A#1627) ([#58](https://github.com/a2aproject/a2a-rs/pull/58))

## [0.1.10](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.9...a2a-slimrpc-v0.1.10) - 2026-04-30

### Other

- updated the following local packages: a2a-client-lf

## [0.1.9](https://github.com/a2aproject/a2a-rs/compare/a2a-slimrpc-v0.1.8...a2a-slimrpc-v0.1.9) - 2026-04-30

### Other

- update Cargo.toml dependencies

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.7...agntcy-a2a-slimrpc-v0.1.8) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.6...agntcy-a2a-slimrpc-v0.1.7) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.5...agntcy-a2a-slimrpc-v0.1.6) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.4...agntcy-a2a-slimrpc-v0.1.5) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-server

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.3...agntcy-a2a-slimrpc-v0.1.4) - 2026-04-06

### Other

- updated the following local packages: agntcy-a2a-pb, agntcy-a2a-server, agntcy-a2a-client

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.2...agntcy-a2a-slimrpc-v0.1.3) - 2026-04-05

### Other

- updated the following local packages: agntcy-a2a, agntcy-a2a-pb, agntcy-a2a-client, agntcy-a2a-server

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.1...agntcy-a2a-slimrpc-v0.1.2) - 2026-04-05

### Other

- updated the following local packages: agntcy-a2a-pb, agntcy-a2a-client, agntcy-a2a-server

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/agntcy-a2a-slimrpc-v0.1.0...agntcy-a2a-slimrpc-v0.1.1) - 2026-04-04

### Other

- updated the following local packages: agntcy-a2a-client, agntcy-a2a-server

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/agntcy-a2a-slimrpc-v0.1.0) - 2026-04-04

### Added

- add SLIMRPC transport binding

### Fixed

- improve slimrpc transport coverage

### Other

- format slimrpc coverage changes
