# a2acli-transport-slimrpc

SLIMRPC transport plugin for the [Go A2A CLI](https://github.com/a2aproject/a2a-cli).
The crate builds the `a2a-transport-slimrpc` executable. Install it on `PATH` to
send A2A requests over SLIMRPC from the Go CLI's `a2a` command.

This plugin is separate from the Rust [`a2acli`](../a2acli/README.md) executable
in this workspace. It wraps [`a2a-slimrpc`](../a2a-slimrpc/README.md) using the
Go CLI's [transport-plugin contract](https://github.com/a2aproject/a2a-cli/blob/main/docs/transport-plugins.md).

## What It Provides

```text
a2a (Go CLI) -> local TLS gRPC proxy (plugin) -> SLIM gateway -> SLIMRPC agent
```

The CLI discovers the plugin with its `info` subcommand, then launches
`serve --endpoint <target>` when needed. The plugin reads its YAML configuration,
connects to the gateway, and gives the CLI a loopback address, an ephemeral TLS
certificate, and a per-launch authentication token. It forwards A2A calls to
the target agent and stops when the CLI closes its stdin. The local token is
checked by the proxy and removed before forwarding requests upstream.

## Install The Go CLI And The Plugin

The plugin only works with the [Go CLI](https://github.com/a2aproject/a2a-cli)
(`a2a`), which discovers it on `PATH` and launches it. Install both, then check
that the CLI lists `slimrpc`.

**macOS** — [Homebrew](https://brew.sh):

```sh
brew tap a2aproject/a2a-cli https://github.com/a2aproject/a2a-cli
brew install a2a
brew tap a2aproject/a2a-rs https://github.com/a2aproject/a2a-rs
brew trust a2aproject/a2a-rs
brew install a2a-transport-slimrpc
```

**Windows** — in PowerShell, no administrator rights needed:

```powershell
winget install a2aproject.a2acli
irm https://raw.githubusercontent.com/a2aproject/a2a-rs/main/scripts/install-slimrpc-plugin.ps1 | iex
```

**Linux** — install the Go CLI with Homebrew or a prebuilt binary, as its
[installation instructions](https://github.com/a2aproject/a2a-cli#installation)
describe, then install the plugin from its archive as shown
[below](#install-a-prebuilt-binary).

Open a new terminal afterwards, since a `PATH` change only reaches new ones, and
run:

```sh
a2a transport list
```

The list should include `slimrpc`. Then continue with
[Configuration](#configuration).

## Install A Prebuilt Binary

Each GitHub release tagged `a2acli-transport-slimrpc-v<version>` carries signed
archives for macOS (arm64), Linux (x86_64, arm64) and Windows (x86_64, arm64).
On an Intel Mac, build it with `cargo install a2acli-transport-slimrpc`.
The Go CLI (`a2a`) must already be installed; it is what discovers and launches
the plugin. The sections below install the plugin on its own.

**macOS** — [Homebrew](https://brew.sh):

```sh
brew tap a2aproject/a2a-rs https://github.com/a2aproject/a2a-rs
brew trust a2aproject/a2a-rs
brew install a2a-transport-slimrpc
```

**Windows** — in PowerShell (not Command Prompt), no administrator rights needed:

```powershell
irm https://raw.githubusercontent.com/a2aproject/a2a-rs/main/scripts/install-slimrpc-plugin.ps1 | iex
```

It installs the latest release: it downloads the archive, checks its SHA-256,
puts `a2a-transport-slimrpc.exe` in
`%LOCALAPPDATA%\Programs\a2a-transport-slimrpc` and adds that folder to your
user `PATH`. Open a new terminal afterwards, since a `PATH` change only reaches
new ones, and check the install:

```powershell
a2a-transport-slimrpc info
```

It should print JSON containing `"name":"slimrpc"`. Set
`$env:A2A_SLIMRPC_PLUGIN_VERSION = '<version>'` before the install command to pin
a version, or `$env:A2A_SLIMRPC_PLUGIN_INSTALL_DIR` to change the directory. The
Windows build is x86_64 only. Read the
[script](../scripts/install-slimrpc-plugin.ps1) first if you would rather not
pipe it into a shell.

Without the script, download `a2a-transport-slimrpc-v<version>-<target>.zip`
and its `.sha256` file from the release page. The target is
`x86_64-pc-windows-msvc`, or `aarch64-pc-windows-msvc` on Arm. Compare
`(Get-FileHash <zip>).Hash` with the `.sha256` file, unzip, and copy
`a2a-transport-slimrpc.exe` to a folder on your `PATH`.

**Linux** — download the archive from the
[releases page](https://github.com/a2aproject/a2a-rs/releases) and put the
`a2a-transport-slimrpc` executable on `PATH`. For example, on x86_64:

```sh
version=<version>
target=x86_64-unknown-linux-gnu
archive="a2a-transport-slimrpc-v${version}-${target}"
curl -fsSLO "https://github.com/a2aproject/a2a-rs/releases/download/a2acli-transport-slimrpc-v${version}/${archive}.tar.gz"
tar -xzf "${archive}.tar.gz"
install -m 0755 "${archive}/a2a-transport-slimrpc" ~/.local/bin/
```

Check that the Go CLI finds it:

```sh
a2a transport list
```

The list should include `slimrpc`. To verify a download, use the signature and
provenance commands in [Verifying a download](../a2acli/README.md#verifying-a-download)
with the plugin's archive name. Then continue with [Configuration](#configuration).
Building from source is covered next.

## Build And Discover

Install a current stable Rust toolchain and the
[Go CLI](https://github.com/a2aproject/a2a-cli#installation) (`a2a`). The local
example below uses the CLI release that CI tests (`A2A_CLI_VERSION`). Native
Rust dependencies also need a C/C++ toolchain and CMake. The local example
additionally needs Docker for the gateway and the Go version from the echo
agent's `go.mod`, with CGO enabled and a C compiler for the existing Go echo
agent. The agent's SLIM native libraries are installed in step 2 below.

Obtain the workspace if you do not already have a checkout:

```sh
git clone https://github.com/a2aproject/a2a-rs.git
cd a2a-rs
```

From the workspace root:

```sh
cargo build -p a2acli-transport-slimrpc --release --locked
export PATH="$PWD/target/release:$PATH"
a2a-transport-slimrpc info
a2a transport list
```

The transport list should include `slimrpc`. Its reported `GRPC` binding is the
local CLI-to-plugin connection; requests to the agent use SLIMRPC. Discovery
does not require a configuration file or running gateway and does not test
connectivity. Keep this shell open for the send commands below.

For a persistent source installation, use
`cargo install --path a2acli-transport-slimrpc --locked` and ensure Cargo's
binary directory is on `PATH`.

## Configuration

Set `A2A_SLIMRPC_PLUGIN_CONFIG` to the path of a YAML file. For the local
example, use the checked-in [plugin configuration](examples/plugin.yaml).
From the `a2a-rs` workspace root, run:

```sh
export A2A_SLIMRPC_PLUGIN_CONFIG="$PWD/a2acli-transport-slimrpc/examples/plugin.yaml"
```

Run the CLI commands below in the same terminal. The variable contains a
**file path**, not inline YAML. The file has two required sections: `client`
for the gateway connection and `app` for the plugin's routing identity and
authentication settings.

| Field | Meaning |
| --- | --- |
| `client.endpoint` | Gateway address. Use `http://host:port` for the local plaintext gateway, not `grpc://`. |
| `client.tls.insecure` | `true` disables TLS on the gateway connection for this local demo. This does not disable TLS on the CLI's loopback proxy. |
| `app.name` | The plugin's own SLIM identity, as `org/namespace/name`, without a URL scheme. |
| `app.identity_provider` | How the plugin authenticates its outgoing SLIM messages. |
| `app.identity_verifier` | How the plugin verifies incoming SLIM messages. |

`client` is a SLIM
[`ClientConfig`](https://docs.rs/agntcy-slim-config/0.16.2/slim_config/client/struct.ClientConfig.html),
including gateway authentication, TLS, timeouts, and retry settings.
The identity fields use SLIM's
[`IdentityProviderConfig`](https://docs.rs/agntcy-slim-config/0.16.2/slim_config/auth/identity/enum.IdentityProviderConfig.html)
and
[`IdentityVerifierConfig`](https://docs.rs/agntcy-slim-config/0.16.2/slim_config/auth/identity/enum.IdentityVerifierConfig.html).
The `shared_secret` example requires a secret of at least 32 bytes; both peers
must use the same secret. These public demo credentials and plaintext gateway
settings are for local testing only. Configure gateway TLS and appropriate
identity credentials for your deployment.

The CLI's `--endpoint` names the **remote agent**, not the gateway and not
`app.name`. Accepted target forms are `agntcy/demo/echo_agent`,
`slim://agntcy/demo/echo_agent`, and `slimrpc://agntcy/demo/echo_agent`.

## Local End-To-End Example

Use three terminals: one for the gateway, one for the echo agent, and the build
shell for the CLI. The gateway and CLI commands run from the `a2a-rs` workspace
root; the agent runs from a separate `slim-a2a-go` checkout. This example uses
this workspace's locked Rust dependencies and the versions that CI tests and
Renovate keeps current: export `A2A_CLI_VERSION`, `SLIM_GATEWAY_IMAGE` and
`SLIM_A2A_GO_REF` with the values in the `env:` block of
[`cli-plugin-interop.yml`](../.github/workflows/cli-plugin-interop.yml).

To run the same round trip unattended, as CI does, put `a2a`,
`a2a-transport-slimrpc` and the built echo agent (as `slimrpc-echo-agent`) on
`PATH`, then run
[`scripts/slimrpc_live_interop.sh`](../scripts/slimrpc_live_interop.sh) with
`SLIM_GATEWAY_IMAGE` set to a gateway image. It starts the gateway and agent,
checks a unary and a streaming send, and leaves logs in `interop-logs/`.

### 1. Start The Gateway

The checked-in [gateway configuration](examples/slim-gateway.yaml) starts a
plaintext listener inside the container. Publish it only on the host's loopback
interface. Run this from the `a2a-rs` workspace root:

```sh
docker run --rm --name a2a-slimrpc-demo \
  -p 127.0.0.1:46357:46357 \
  -v "$PWD/a2acli-transport-slimrpc/examples/slim-gateway.yaml:/config.yaml:ro" \
  "$SLIM_GATEWAY_IMAGE" /slim --config /config.yaml
```

Leave the gateway running. A gateway routes messages; it does not answer A2A
requests itself.

### 2. Start The Echo Agent

In a second terminal, start from the `a2a-rs` workspace root, then create a
sibling checkout of the released Go example:

```sh
cd ..
git clone https://github.com/agntcy/slim-a2a-go.git
cd slim-a2a-go
git checkout "$SLIM_A2A_GO_REF"
go run github.com/agntcy/slim-bindings-go/v3/cmd/slim-bindings-setup
GOLANG_PROTOBUF_REGISTRATION_CONFLICT=warn \
  go run ./examples/echo_agent/cmd/server \
  --a2a-version v1 --slim-endpoint http://127.0.0.1:46357
```

The setup command downloads the native libraries required by the Go SLIM
bindings pinned by this release. The environment variable lets the example
start despite protobuf registration conflicts from its A2A version imports;
`--a2a-version v1` selects the service implemented by this Rust transport.

Wait for `echo agent ready` with `slim_name=agntcy/demo/echo_agent`. This
[agent](https://github.com/agntcy/slim-a2a-go/blob/main/examples/echo_agent/cmd/server/main.go)
connects to `http://127.0.0.1:46357`, uses the shared secret shown above, and
returns the supplied text in a task artifact before completing the task. Its
fixed identity is `agntcy/demo/echo_agent`; the plugin uses the distinct identity
`org/demo/cli`. Leave this terminal running.

### 3. Send A Message

Back in the build shell, which is still in the `a2a-rs` workspace root:

```sh
export A2A_SLIMRPC_PLUGIN_CONFIG="$PWD/a2acli-transport-slimrpc/examples/plugin.yaml"
a2a send --transport slimrpc --endpoint slim://agntcy/demo/echo_agent "hello over SLIMRPC"
```

The response should include a completed task with `hello over SLIMRPC` in its
artifact, and the command should exit successfully. The CLI starts the plugin
automatically; there is no separate proxy process to start manually.

To check streaming:

```sh
a2a send --stream --transport slimrpc --endpoint slim://agntcy/demo/echo_agent "hello stream"
```

The stream should include task status updates, an artifact containing
`hello stream`, and task completion, then the command should exit. This example
finishes each task immediately; it does not demonstrate a long-lived task or
task subscription.

### 4. Stop The Example

Press Ctrl-C in the echo-agent terminal and wait for the shell prompt. Then run
`docker stop a2a-slimrpc-demo`; `--rm` removes the stopped demo container.
Unset the shell configuration with `unset A2A_SLIMRPC_PLUGIN_CONFIG`.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| `slimrpc` is missing from `a2a transport list` | The executable must be named `a2a-transport-slimrpc`, be executable, and be on the CLI's `PATH`. Run `command -v a2a-transport-slimrpc`. |
| Error mentioning `A2A_SLIMRPC_PLUGIN_CONFIG` | Export an absolute path to a readable YAML file in the shell running `a2a`. |
| Invalid gateway scheme or TLS connection failure | Use `http://127.0.0.1:46357` and `tls.insecure: true` for the local demo. TLS settings must agree with the gateway. |
| Shared-secret setup failure | Use at least 32 bytes of secret data, with matching secrets in the plugin and agent. |
| Go echo agent cannot link the SLIM native library | Run the pinned `slim-bindings-setup` command from step 2, install a C compiler, and check that `go env CGO_ENABLED` returns `1`. |
| Go echo agent reports a protobuf registration conflict | Keep `GOLANG_PROTOBUF_REGISTRATION_CONFLICT=warn` on the agent command shown above. |
| Gateway connection failure or startup timeout | Start the gateway first; check `docker logs a2a-slimrpc-demo` and host port 46357. The Go CLI's plugin handshake has its own startup deadline. |
| Discovery works, but no agent response arrives | Wait for the Go agent's ready message, use `--a2a-version v1`, and target `agntcy/demo/echo_agent`. Both plugin identity `data` fields must match the Go agent's public demo secret. |

Set `RUST_LOG=debug` on the `a2a send` command to enable plugin diagnostics;
the plugin writes logs to stderr.

## Validation

```sh
cargo test -p a2acli-transport-slimrpc --release --locked
```

The [CLI plugin interop workflow](../.github/workflows/cli-plugin-interop.yml)
checks discovery with the real Go CLI and verifies the missing-configuration
startup error. It also starts a SLIM gateway and the Go echo agent, then checks
unary and streaming sends for the exact response artifact and a completed task.
Streaming must finish without falling back to polling. The workflow pins its
CLI, gateway and agent versions independently of the local example above, and
uploads gateway, agent and CLI logs for diagnosis. This Linux CI check uses the
public demo credentials and does not validate production authentication.

## Workspace

This crate is part of the [A2A Rust SDK workspace](../README.md).
