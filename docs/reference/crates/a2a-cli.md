# a2a-cli

[crates.io](https://crates.io/crates/a2a-cli) · [docs.rs](https://docs.rs/a2a-cli)

The package that builds the `a2acli` command-line client. Its library,
imported as `a2acli`, is what the binary runs; the
[command reference](../a2acli.md) covers using it.

## Feature flags

| Feature | Default | What it does |
|---|---|---|
| `rustls-tls` | yes | TLS with `rustls` for the client's HTTP connections. |
| `native-tls` | no | TLS with the platform's native stack. |
