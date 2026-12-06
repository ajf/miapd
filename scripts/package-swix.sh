#!/usr/bin/env bash
# Package miapd as an EOS SWIX extension, inside the long-running local
# miapd-build container (AlmaLinux 9.3, glibc matched to EOS; setup in the
# README's Packaging section). The build itself is scripts/build-swix.sh,
# which CI runs too; this only gets it into the container.
set -euo pipefail

container="${MIAPD_BUILD_CONTAINER:-miapd-build}"
repo_in_container="${MIAPD_REPO_IN_CONTAINER:-/workspace/miapd}"
sdk_dir_in_container="${MIAPD_SDK_DIR_IN_CONTAINER:-/workspace/eos_sdk_dir}"

if ! podman exec "$container" true 2>/dev/null; then
    echo "package-swix.sh: build container '$container' is not running" >&2
    echo "  (see the README's Packaging section for the container setup)" >&2
    exit 1
fi

podman exec -e EOS_SDK_DIR="$sdk_dir_in_container" -w "$repo_in_container" "$container" \
    bash -c '. "$HOME/.cargo/env" && ./scripts/build-swix.sh'
