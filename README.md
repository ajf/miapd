# miapd

`miapd` — the IA_PD that's *Missing In Arista*.

A DHCPv6 Prefix Delegation (IA_PD) client daemon for Arista EOS. It solicits
a delegated prefix from an upstream DHCPv6 server, carves it into per-interface
`/64`s for a set of configured downstream interfaces, assigns the switch's own
address on each via the EOS SDK, and drives EOS's native Router Advertisement
(`ipv6 nd prefix`) via eAPI so downstream hosts autoconfigure — including
graceful migration when the upstream delegation changes.

Full design brief: [`docs/design.md`](docs/design.md).

## Status

The full daemon works end to end and has been validated on real hardware
(Arista DCS-7050SX3-48YC12-F, EOS 4.33.0F, EosSdk 2.23.1) against an on-box
Kea DHCPv6-PD lab server:

- **EOS SDK bridge** (`miapd-eos-sys`): agent lifecycle, agent-options,
  `status_set`, and `ip_intf_mgr` address add/del/read all confirmed
  working through the cxx shim, including SWIX packaging/installation via
  the switch's own `swix` tool. See
  [`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md) for
  the on-hardware findings that shaped the shim.
- **`EosControl` implementation** (`miapd-eos`): both halves validated on
  the switch — the SDK backend (addressing, with Sysdb event confirmation
  in single-digit milliseconds, surviving restarts and `kill -9`) and the
  eAPI backend (`ipv6 nd prefix` writes and typed readback over the local
  unix socket).
- **The daemon itself** (`miapd`): full lifecycle observed live against
  Kea — solicit→bound in ~40 ms, T1 renewals on schedule, restart-resume
  from the persisted lease with no re-solicit, graceful prefix-change
  migration (new prefix installed, old deprecated through a drain window,
  then withdrawn), and clean teardown + re-acquisition across server
  death and lease expiry.
- **Status publication** (design brief §12): `show daemon miapd` reports
  the client state, delegated prefix + lifetimes, per-interface /64
  assignments, last-renewal time, and last error; on lease loss the
  prefix reads `none (lease lost)` and the per-interface entries are
  removed via `status_del`. Verified live through a full
  bound→expiry→re-acquisition cycle.

- **SWIX packaging** (design brief §15): `just package-swix` +
  `just deploy-over-ssh` — verified on the switch: extension installs
  (available/installed/boot), the daemon runs from the RPM-installed
  `/usr/bin/miapd`, and redeploy cleanly replaces a prior version.

- **Runtime re-planning** (design brief §12): agent-option changes apply
  without a restart — added downstreams are planned from the current
  lease, removed ones are deprecated and drained through the §9
  migration machinery, invalid changes are rejected (published as
  `last-error`, the old config keeps running), and client-affecting
  changes (upstream interface, prefix hint, rapid-commit) rebuild the
  DHCPv6 client in-process, resuming the persisted lease. All four
  paths verified live on the switch.

Remaining work: a decision on `ip_addr_merge_mode` policy (design
brief §18).

## Layout

```
crates/
  miapd/           binary crate — daemon entrypoint, config, wiring
  miapd-core/      domain types, PrefixPlanner, LeaseStore, EosControl trait
  miapd-dhcp/      DHCPv6 IA_PD client state machine (RFC 8415, dhcproto)
  miapd-eos/       real EosControl impl: SDK backend + eAPI backend
  miapd-eos-sys/   cxx bridge + C++ shim to the EOS SDK (feature-gated)
  hw-smoke/        on-hardware smoke-test binaries (bridge-smoke,
                   sdkbackend-smoke, eoscontrol-smoke) — rerun after
                   non-trivial changes to the SDK/eAPI layers
```

## Building

Requires Rust 1.87+ (the design brief's stated floor is 1.85+; `dhcproto`
0.15 itself needs 1.87, so `rust-toolchain.toml` pins 1.92 to avoid an
MSRV mismatch).

Local development (no EOS SDK required — builds `miapd-eos-sys` as a stub):

```
just build
just test
just clippy
```

SDK-enabled build, against the real EOS SDK headers/libs (design brief
§15). The target switch has no C++ toolchain and no internet egress, so
build in an environment whose glibc matches the switch (an AlmaLinux 9.3
container matched a DCS-7050SX3 on EOS 4.33.0F exactly) rather than on
the switch itself — see
[`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md) for the
full recipe:

```
just build-sdk   # requires EOS_SDK_DIR pointing at include/eos + the switch's libeos.so*
```

## Packaging and deploying

```
just package-swix                # → target/swix/miapd-<version>.x86_64.swix
just deploy-over-ssh admin@sw1   # install/replace the extension, bounce the daemon
```

`package-swix` builds the release binary in the build container, wraps it
in an RPM installing `/usr/bin/miapd`, and produces the SWIX (a stored zip
of `manifest.txt` + the RPM — the same layout the on-switch
`/usr/bin/swix create` tool emits). `deploy-over-ssh` copies the SWIX
over, uninstalls any previous miapd extension, installs the new one,
persists it across reboots (`copy installed-extensions boot-extensions`),
and restarts `daemon miapd` if configured. Extra ssh flags (a key, a
port) go in `MIAPD_SSH_OPTS`.

## Running on a switch

The daemon needs eAPI's local unix-socket endpoint enabled (no network
listener required):

```
management api http-commands
   protocol unix-socket
   no shutdown
```

Then register it as an EOS daemon (the binary name must not contain
dashes — EOS rejects them):

```
daemon miapd
   exec /usr/bin/miapd
   option upstream-interface value Vlan100
   option prefix-hint-length value 56
   option downstream value Ethernet1:0:1,Ethernet2:1:beef
   option max-drain-seconds value 60
   no shutdown
```

Lease state persists in `/mnt/flash/miapd/miapd.db` (override with
`MIAPD_DB_PATH`); daemon logs land in `/var/log/agents/miapd-*`.

For hardware-free local runs (built without the `sdk` feature), the same
option names are read from `MIAPD_*` environment variables
(`MIAPD_UPSTREAM_INTERFACE`, `MIAPD_DOWNSTREAM`, ...).

## Lab testing against Kea

EOS ships `kea-dhcp6` (its native dhcp-server feature is Kea-based), so a
self-contained DHCPv6-PD lab needs no extra hardware: create a scratch SVI
(`interface Vlan3999`, `no autostate`, `ipv6 enable`), run `kea-dhcp6`
from bash with a `pd-pools` config bound to the SVI's kernel netdev
(`vlan3999`), and point miapd's `upstream-interface` at the same SVI — the
kernel loops the link-local multicast locally. Kea quirks on EOS: set
`KEA_PIDFILE_DIR`/`KEA_LOCKFILE_DIR` to a writable directory and use
`"server-id": { "type": "LLT", "persist": false }`. Use short
lifetimes (e.g. renew 30 / rebind 50 / preferred 60 / valid 90) to observe
renewals and migrations in minutes, and a freshly created scratch
interface per test session rather than reusing one across many rapid
reconfigurations.

## License

GPLv3. See [`LICENSE`](LICENSE). The EOS SDK (BSD-3-Clause) and bundled
SQLite (public domain) are permissive dependencies compatible with GPLv3 —
see design brief §14 for the full audit.
