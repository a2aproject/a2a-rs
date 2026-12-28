#!/usr/bin/env bash
# Checks that the crates documented as building on the declared MSRV do.
#
#   check_msrv.sh version   print the `rust-version` of Cargo.toml
#   check_msrv.sh check     check the crates with that toolchain
#
# `check` needs the toolchain installed (`rustup toolchain install <version>`).
# Cargo.lock is replaced by one resolved for the MSRV while it runs, then put
# back: the committed lock holds dependencies that need a newer compiler, and a
# consumer of the crates resolves its own. Dev-dependencies are left out, as
# several need a newer compiler too.
set -euo pipefail

cd "$(dirname "$0")/.."

# The crates docs/install.md lists as building on the MSRV.
crates=(a2a-lf a2a-pb a2a-client-lf a2a-server-lf)

msrv=$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
if [ -z "$msrv" ]; then
    echo "no rust-version in Cargo.toml" >&2
    exit 1
fi

case "${1:-}" in
    version)
        echo "$msrv"
        ;;
    check)
        cp Cargo.lock Cargo.lock.committed
        trap 'mv Cargo.lock.committed Cargo.lock' EXIT
        rm Cargo.lock
        export CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback
        cargo "+$msrv" generate-lockfile
        args=()
        for crate in "${crates[@]}"; do
            args+=(-p "$crate")
        done
        cargo "+$msrv" hack check --no-dev-deps --each-feature "${args[@]}"
        ;;
    *)
        echo "usage: $0 version|check" >&2
        exit 2
        ;;
esac
