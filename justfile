# A2A Rust SDK — build toolchain
# See https://just.systems for installation

# Default recipe: build + test
default: fmt-check lint build test

# The crates with tests that A2A 1.1 changes, and the features that turn it on
unstable_1_1_crates := "-p a2a-client-lf -p a2a-grpc -p a2a-slimrpc -p examples"
unstable_1_1 := "a2a-client-lf/unstable-1-1,a2a-grpc/unstable-1-1,a2a-slimrpc/unstable-1-1,examples/unstable-1-1"

# Install cargo hack for workspace-aware builds
cargo-hack:
    @command -v cargo-hack >/dev/null 2>&1 || cargo install cargo-hack --locked

check-compile: cargo-hack
    cargo hack check --workspace --exclude itk-rust-current-agent --all-targets --each-feature

# Build all workspace crates
build:
    cargo build --workspace --exclude itk-rust-current-agent

# Build in release mode
build-release:
    cargo build --workspace --exclude itk-rust-current-agent --release

# Run all tests
test:
    cargo test --workspace --exclude itk-rust-current-agent
    # The client as a dependent that does not ask for 1.1 builds it: the run
    # above has the flag on, which a2acli sets.
    cargo test -p a2a-client-lf

# Run the tests that A2A 1.1 changes, with 1.1 turned on
test-1-1:
    cargo test {{unstable_1_1_crates}} --features {{unstable_1_1}}

# The ITK agent is left out of the workspace recipes above: check it here
check-itk:
    cargo clippy -p itk-rust-current-agent --all-targets -- -D warnings
    cargo test -p itk-rust-current-agent

# Run tests with output shown
test-verbose:
    cargo test --workspace --exclude itk-rust-current-agent -- --nocapture

# Run clippy lints
lint: cargo-hack
    cargo hack clippy --workspace --exclude itk-rust-current-agent --all-targets --each-feature -- -D warnings

# Check formatting
fmt-check:
    cargo fmt --all -- --check

# Apply formatting
fmt:
    cargo fmt --all

# Run all checks (format, lint, test)
check: fmt-check lint test

# Generate code coverage report (requires cargo-llvm-cov)
coverage:
    rustup component add llvm-tools-preview --toolchain stable
    rustup run stable cargo llvm-cov --workspace --exclude itk-rust-current-agent --html --ignore-filename-regex 'gen/'
    @echo "Coverage report: target/llvm-cov/html/index.html"

# Generate LCOV coverage output for CI uploads
coverage-lcov:
    mkdir -p coverage
    rustup component add llvm-tools-preview --toolchain stable
    rustup run stable cargo llvm-cov --workspace --exclude itk-rust-current-agent --no-report --ignore-filename-regex 'gen/'
    rustup run stable cargo llvm-cov {{unstable_1_1_crates}} --no-report --features {{unstable_1_1}} --ignore-filename-regex 'gen/'
    rustup run stable cargo llvm-cov report --lcov --output-path coverage/lcov.info --ignore-filename-regex 'gen/'
    rm -rf target/llvm-cov/html
    rustup run stable cargo llvm-cov report --html --output-dir target/llvm-cov --ignore-filename-regex 'gen/'
    @echo "LCOV report: coverage/lcov.info"
    @echo "Coverage report: target/llvm-cov/html/index.html"

# Run the helloworld example
example:
    cargo run --bin helloworld-server --package examples

# Install the docs toolchain into .venv-docs (needs Python 3.11 or newer)
docs-install:
    python3 -m venv .venv-docs
    .venv-docs/bin/python -m pip install --require-hashes -r requirements-docs.txt

# Serve the docs site at http://127.0.0.1:8000, rebuilding on change
docs: docs-install
    .venv-docs/bin/mkdocs serve

# Build the docs site into site/, failing on any warning
docs-build: docs-install
    .venv-docs/bin/mkdocs build --strict

# Export the docs as plain Markdown for the A2A site to mount
docs-export out='docs-export': docs-install
    .venv-docs/bin/python scripts/export_docs.py {{out}}

# Clean build artifacts
clean:
    cargo clean

# fuzz/ has no lockfile of its own; derive it from the root one
fuzz-lock:
    cp Cargo.lock fuzz/Cargo.lock

# Verify copyright headers on all Rust source files
check-headers:
    #!/usr/bin/env bash
    set -euo pipefail
    missing=0
    for f in $(find . -name '*.rs' -not -path '*/gen/*' -not -path '*/target/*'); do
        if ! head -1 "$f" | grep -q '^// Copyright AGNTCY' \
           || ! sed -n 2p "$f" | grep -q '^// Copyright A2A Contributors'; then
            echo "Missing header: $f"
            missing=$((missing + 1))
        fi
    done
    if [ "$missing" -gt 0 ]; then
        echo "ERROR: $missing file(s) missing copyright header"
        exit 1
    fi
    echo "All source files have copyright headers"

# Run all CI checks
ci: check-compile check-headers fmt-check lint test
