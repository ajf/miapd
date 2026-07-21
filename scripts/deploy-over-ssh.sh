#!/usr/bin/env bash
# Copy the built miapd SWIX to a switch and (re)install it over SSH.
#
# Placeholder: depends on package-swix.sh and on knowing this deployment's
# extension install path/daemon restart sequence (design brief §15).
set -euo pipefail
switch="${1:?usage: deploy-over-ssh.sh <switch-host>}"
echo "deploy-over-ssh.sh: not yet implemented (target: ${switch}; see docs/design.md §15)" >&2
exit 1
