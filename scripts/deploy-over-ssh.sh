#!/usr/bin/env bash
# Copy the built miapd SWIX to a switch and (re)install it over SSH.
#
# Placeholder: depends on package-swix.sh and on knowing this deployment's
# extension install path/daemon restart sequence. Fill in once Phase 5
# (design brief §17) is underway against a real switch.
set -euo pipefail
switch="${1:?usage: deploy-over-ssh.sh <switch-host>}"
echo "deploy-over-ssh.sh: not yet implemented (target: ${switch}; see docs/design.md §15, §17 Phase 5)" >&2
exit 1
