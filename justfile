set shell := ["bash", "-uc"]

# Default target: format check, lint, test.
default: fmt-check clippy test

# Everything CI checks; .github/workflows/ci.yml runs exactly this.
ci: fmt-check clippy test deny

# Build the workspace without the EOS SDK (stub miapd-eos-sys backend).
build:
    cargo build --workspace

# Build against a real on-box EOS SDK checkout. Requires EOS_SDK_DIR.
build-sdk:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "${EOS_SDK_DIR:-}" ]; then
        echo "EOS_SDK_DIR must point at the on-switch EOS SDK headers/libs" >&2
        exit 1
    fi
    cargo build --workspace --features miapd-eos-sys/sdk,miapd-eos/sdk,miapd/sdk --release

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all --check

clippy:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace

deny:
    cargo deny check licenses

# Read the miapd(8) manual page.
man:
    man ./docs/miapd.8

# Package the release binary as a SWIX extension (RPM inside SWIX).
# Builds inside the miapd-build container (see crates/miapd-eos-sys/README.md).
package-swix:
    ./scripts/package-swix.sh

# Tail miapd's syslog output on the switch over SSH.
tail-logs switch:
    ssh {{switch}} 'tail -f /var/log/messages | grep miapd'
