#!/bin/bash
# Puts binaryen's wasm-opt into /usr/local/bin on a GitHub runner (x86-64 Linux): one release, checked against its
# SHA-256, so that CI and a release run the same wasm-opt on the modules whatever version the runner's packages
# have. A newer version: its name below, and the hash from the .sha256 file beside the archive on binaryen's
# releases page. bench/sizes.json says which wasm-opt its sizes were recorded with: record them again then.
set -euo pipefail
version=version_120
sha256=ddb097af51d1bdb17300d986b0de7d97422f1933dedb4c9eda3510e0bf4076cc

archive="binaryen-$version-x86_64-linux.tar.gz"
cd "$(mktemp -d)"
curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 5 --output "$archive" \
  "https://github.com/WebAssembly/binaryen/releases/download/$version/$archive"
echo "$sha256  $archive" | sha256sum --check --strict -
sudo tar -xzf "$archive" -C /usr/local --strip-components=1 "binaryen-$version/bin/wasm-opt"
# The wasm-opt that the next steps find by its name must be this one, not another that comes first on the PATH.
found=$(wasm-opt --version)
echo "$found"
[ "$found" = "wasm-opt version ${version#version_} ($version)" ] || { echo "that is not binaryen $version" >&2; exit 1; }
