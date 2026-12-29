# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.10](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.9...a2acli-transport-slimrpc-v0.1.10) - 2026-12-17

### Other

- *(deps)* update the lockfile and pass rustls a crypto provider ([#738](https://github.com/a2aproject/a2a-rs/pull/738))
- *(release)* ship Windows arm64 binaries ([#675](https://github.com/a2aproject/a2a-rs/pull/675))
- *(release)* stop building macOS x86_64 binaries ([#673](https://github.com/a2aproject/a2a-rs/pull/673))
- *(slimrpc)* bump live interop pins and let Renovate track them ([#631](https://github.com/a2aproject/a2a-rs/pull/631))
- *(slimrpc)* exercise live CLI round trips in CI ([#506](https://github.com/a2aproject/a2a-rs/pull/506))
- *(slimrpc)* fail the serve test when the gateway connect fails ([#602](https://github.com/a2aproject/a2a-rs/pull/602))

## [0.1.9](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.8...a2acli-transport-slimrpc-v0.1.9) - 2026-11-26

### Other

- *(slimrpc)* upgrade slim to 3.5 and test with did:key identities ([#594](https://github.com/a2aproject/a2a-rs/pull/594))
- *(slimrpc)* give each scratch file a unique path ([#504](https://github.com/a2aproject/a2a-rs/pull/504))
- *(deps)* replace unmaintained rustls-pemfile and serde_yaml ([#461](https://github.com/a2aproject/a2a-rs/pull/461))

## [0.1.8](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.7...a2acli-transport-slimrpc-v0.1.8) - 2026-10-18

### Other

- update Cargo.toml dependencies

## [0.1.7](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.6...a2acli-transport-slimrpc-v0.1.7) - 2026-10-16

### Other

- *(slimrpc)* add a quick start for the Go CLI and the plugin together ([#367](https://github.com/a2aproject/a2a-rs/pull/367))

## [0.1.6](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.5...a2acli-transport-slimrpc-v0.1.6) - 2026-10-16

### Other

- *(slimrpc)* document the Windows plugin install in full ([#365](https://github.com/a2aproject/a2a-rs/pull/365))

## [0.1.5](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.4...a2acli-transport-slimrpc-v0.1.5) - 2026-10-16

### Other

- update Cargo.toml dependencies

## [0.1.4](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.3...a2acli-transport-slimrpc-v0.1.4) - 2026-10-14

### Other

- update Cargo.toml dependencies

## [0.1.3](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.2...a2acli-transport-slimrpc-v0.1.3) - 2026-10-12

### Other

- updated the following local packages: a2a-slimrpc

## [0.1.2](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.1...a2acli-transport-slimrpc-v0.1.2) - 2026-10-12

### Other

- *(release)* ship prebuilt a2a-transport-slimrpc binaries and a Homebrew formula ([#344](https://github.com/a2aproject/a2a-rs/pull/344))
- *(slimrpc)* document CLI setup with the existing Go echo agent ([#311](https://github.com/a2aproject/a2a-rs/pull/311))
- fix CLI startup and gateway reply routing ([#312](https://github.com/a2aproject/a2a-rs/pull/312))

## [0.1.1](https://github.com/a2aproject/a2a-rs/compare/a2acli-transport-slimrpc-v0.1.0...a2acli-transport-slimrpc-v0.1.1) - 2026-10-11

### Other

- update Cargo.toml dependencies

## [0.1.0](https://github.com/a2aproject/a2a-rs/releases/tag/a2acli-transport-slimrpc-v0.1.0) - 2026-09-30

### Added

- add a2a-transport-slimrpc CLI plugin crate ([#157](https://github.com/a2aproject/a2a-rs/pull/157))
