#!/usr/bin/env bash
# Copyright AGNTCY Contributors (https://github.com/agntcy)
# Copyright A2A Contributors (https://github.com/a2aproject)
# SPDX-License-Identifier: Apache-2.0
#
# Usage: sign_and_upload_release.sh TAG DIR PROVENANCE
#
# Signs every release archive in DIR and uploads it to the GitHub release TAG
# with its checksum, its Sigstore bundle and its build provenance.
#
# Signing is keyless: the certificate binds the signature to this workflow's
# OIDC identity, so there is no private key to hold or rotate. Each archive
# gets one Sigstore bundle, `<archive>.sigstore.json`, not the older
# --output-signature plus --output-certificate pair: cosign v3 defaults
# --new-bundle-format to true, which ignores both of those.
#
# PROVENANCE is the one attestation bundle that covers every archive. Each
# archive gets a copy named `<archive>.intoto.jsonl`.
set -euo pipefail

tag=${1:?usage: sign_and_upload_release.sh TAG DIR PROVENANCE}
dir=${2:?usage: sign_and_upload_release.sh TAG DIR PROVENANCE}
provenance=${3:?usage: sign_and_upload_release.sh TAG DIR PROVENANCE}

shopt -s nullglob
archives=("$dir"/*.tar.gz "$dir"/*.zip)
if [ "${#archives[@]}" -eq 0 ]; then
  echo "no release archives in $dir" >&2
  exit 1
fi

assets=()
for archive in "${archives[@]}"; do
  if [ ! -f "${archive}.sha256" ]; then
    echo "missing checksum for $archive" >&2
    exit 1
  fi
  cosign sign-blob --yes --bundle "${archive}.sigstore.json" "$archive"
  cp "$provenance" "${archive}.intoto.jsonl"
  assets+=("$archive" "${archive}.sha256" "${archive}.sigstore.json" "${archive}.intoto.jsonl")
done

gh release upload "$tag" "${assets[@]}" --repo "$GITHUB_REPOSITORY" --clobber
