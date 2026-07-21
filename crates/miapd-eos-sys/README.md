# miapd-eos-sys

`cxx` bridge + C++ shim to the Arista EOS SDK — the highest-risk piece of
`miapd` (design brief §6). This crate is the *only* place that touches the
EOS SDK's C++ API; everything above it (`miapd-eos`, `miapd-core`) sees
only the plain Rust surface in `src/bridge.rs`.

## Status: unverified against real SDK headers

This development environment has no access to the proprietary EosSdk
install (it ships only via Arista's SDK installer / on-box). `cpp/shim.h`
and `cpp/shim.cc` are written against the **documented** `agent_handler` /
`ip_intf_mgr` surface referenced in `docs/design.md` §3 and its appendix,
but every non-trivial call is marked `TODO(phase0)` where the exact method
name or signature needs confirming against the real headers.

**Do not build anything on top of this crate until Phase 0 has run on real
hardware** (design brief §17, phase 0) — that's the explicit gate the brief
sets, precisely because this bridge is the thing most likely to force a
rewrite if a wrong assumption is discovered late.

## The `sdk` feature

Building this crate's C++ side requires the feature `sdk` and the
`EOS_SDK_DIR` environment variable pointing at the on-switch SDK's
`include/` and `lib/` directories. Without `--features sdk`, this crate
builds as an empty stub (see `src/lib.rs`) so the rest of the workspace can
build/test without the SDK present.

```
EOS_SDK_DIR=/path/to/EosSdk cargo build -p miapd-eos-sys --features sdk
```

## Phase 0 checklist (run over SSH on the target 7060SX3, EOS 4.33.0F)

1. Confirm the installed EosSdk version (`show version detail` /
   on-box SDK package) — expect something in the 2.23.x train (§3).
2. Point `EOS_SDK_DIR` at that install and get `cpp/shim.cc` to compile,
   fixing each `TODO(phase0)` as real compiler errors surface incorrect
   assumptions (constructor signatures, manager accessors, `ip_addr_mask_t`
   construction, the exact main-loop entry point, etc).
3. Register a trivial agent, read one agent-option via
   `Agent::agent_option`, publish one `status_set` value and confirm it's
   visible in `show daemon <name>`.
4. Add and remove one IPv6 address on a scratch interface via
   `ip_addr_add`/`ip_addr_del` and confirm with `show ipv6 interface`.
5. Package the smoke binary as a SWIX and confirm it installs and runs.

Only once all five are green should the full daemon (miapd-eos, miapd-dhcp,
miapd) be pointed at the real `sdk` feature instead of a mock `EosControl`.
