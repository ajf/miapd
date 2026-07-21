# miapd-eos-sys

`cxx` bridge + C++ shim to the Arista EOS SDK — the highest-risk piece of
`miapd` (design brief §6). This crate is the *only* place that touches the
EOS SDK's C++ API; everything above it (`miapd-eos`, `miapd-core`) sees
only the plain Rust surface in `src/bridge.rs`.

## Status: validated on real hardware

The shim ran against a real switch (Arista DCS-7050SX3-48YC12-F, EOS
4.33.0F, EosSdk 2.23.1) over SSH, via the `bridge-smoke` binary in
`crates/hw-smoke`:

1. **SDK version confirmed**: `show version detail` → EosSdk 2.23.1 —
   exactly matching a tagged release at github.com/aristanetworks/EosSdk
   (`v2.23.1`), which is what `cpp/shim.h`/`cpp/shim.cc` are written and
   verified against (BSD-3-Clause, matches the SDK's own license).
2. **`cpp/shim.cc` compiles and links** against the real headers and the
   switch's own `/usr/lib64/libeos.so.2.23.1`, built in an AlmaLinux 9.3
   container matching the switch's glibc (2.34 on both) — the switch
   itself has no C++ toolchain or internet egress, so on-switch
   compilation (the design brief's first preference, §15) wasn't
   available; this container is the "matching container/chroot" fallback
   the brief anticipated.
3. **Agent registration, `agent_option`, `status_set`** confirmed live,
   visible in `show daemon bridgesmoke`.
4. **`ip_addr_add`/`ip_addr_del`** confirmed by reading back
   `ip_intf_mgr::ip_addrs()` and independently via `show ipv6 interface`
   on a scratch loopback (never a real physical interface).
5. **SWIX packaging**: an RPM built off-box, packaged with the switch's
   own `/usr/bin/swix create`, installed via `copy ... extension:` /
   `extension <name>.swix`, and re-run from the RPM-installed path —
   same clean result.

### On-hardware findings baked into this crate

- `eos::sdk` has an explicit-name constructor (`sdk(std::string const &
  name)`); the agent's identity comes from *that*, not a constructor
  parameter on `Agent`/`agent_handler`.
- `agent_handler` already provides `get_agent_mgr()` — no separate
  pointer needed.
- `main_loop` lives on `eos::sdk`, not the handler, and **asserts on an
  empty/null argv** — `main_loop(0, nullptr)` reliably aborts with
  SIGABRT inside `eos::sdk::SdkImpl::main_loop`. Found via a crash dump
  on the switch; fixed by threading the process's real
  `std::env::args()` through the bridge into `main_loop(argc, argv)`.
- `eos::sdk_scoped_lock` (documented in `eos/sdk.h`) is the SDK's own
  sanctioned mechanism for calling into manager objects from a thread
  other than the one running `main_loop`. Every `Agent` method but
  `run()` takes one internally.
- Manager methods called **before `on_initialized` fires silently
  no-op** rather than erroring — always wait for the event (as
  `SdkBackend::new` does) before touching `agent_mgr`/`ip_intf_mgr`.
- Overriding `on_agent_enabled` replaces the SDK's default
  implementation, which normally signals shutdown completion — the shim
  therefore calls `agent_shutdown_complete_is(true)` itself on disable,
  without which `daemon <name> / shutdown` hangs forever in
  "shutting down".
- The runtime library is `libeos.so` (confirmed via `rpm -ql EosSdk` on
  the switch), not `libeossdk`.
- **EOS SDK binary filenames cannot contain dashes** — registration
  fails with "EosSdk binary names cannot contain dashes". Deployed
  binaries need dash-free names (`miapd` itself is fine).
- A daemon left `no shutdown` gets restarted by ProcMgr if the process
  exits on its own — expected behavior, but easy to trip over when a
  one-shot test process exits instead of idling.
- SDK-installed addresses **survive the agent's death** (Sysdb retains
  the agent's config), and re-adding is cleanly idempotent — which is
  why the daemon's startup reconciliation matters.

## The `sdk` feature

Building this crate's C++ side requires the feature `sdk` and the
`EOS_SDK_DIR` environment variable pointing at a directory with
`include/eos/*.h` (from the matching `EosSdk` GitHub tag) and `lib/`
containing the target switch's own `libeos.so*` (copied off the switch —
it's the runtime the produced binary must link against and later run
against, not a build tool). Without `--features sdk`, this crate builds
as an empty stub (see `src/lib.rs`) so the rest of the workspace can
build/test without any of this present.

```
EOS_SDK_DIR=/path/to/eos_sdk_dir cargo build -p miapd-eos-sys --features sdk
```

Compile in an environment whose glibc matches the target switch's (check
`ldd --version` on both) — an AlmaLinux 9.3 container matched a
DCS-7050SX3 running EOS 4.33.0F exactly (glibc 2.34 on both), since the
switch itself has no compiler and no internet egress.

## `SdkBackend` and re-testing

`miapd-eos`'s `SdkBackend` — the real `EosControl` implementation for
addressing/status — is fully implemented and validated end to end on
real hardware (`crates/hw-smoke/src/sdkbackend_smoke.rs`), using the
`AgentHandle` + `spawn_blocking` pattern from `bridge-smoke`.

Its module doc also records a debugging story worth reading before
touching this code again: a long on-hardware investigation initially
pointed at an apparent EOS SDK thread-affinity requirement, which turned
out to be a red herring — the actual cause was a scratch test interface
accumulating stale state after many rapid reconfigurations in one
session. **Lesson: when an on-hardware test misbehaves in a way that
"shouldn't be possible," rule out stale state on reused switch config
before concluding the code is at fault.**

Re-run the on-switch smoke tests (`bridge-smoke`, `sdkbackend-smoke`,
`eoscontrol-smoke`) whenever `shim.h`/`shim.cc` or the backends change
non-trivially — the container + real switch loop is fast (a few minutes
end to end) and cheap to repeat. Use a freshly created scratch interface
per test session.
