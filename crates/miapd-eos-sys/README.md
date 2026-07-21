# miapd-eos-sys

`cxx` bridge + C++ shim to the Arista EOS SDK — the highest-risk piece of
`miapd` (design brief §6). This crate is the *only* place that touches the
EOS SDK's C++ API; everything above it (`miapd-eos`, `miapd-core`) sees
only the plain Rust surface in `src/bridge.rs`.

## Status: Phase 0 complete, validated on real hardware (2026-07-21)

Phase 0 (design brief §17) ran against a real switch (Arista DCS-7050SX3
family, EOS 4.33.0F, EosSdk 2.23.1) over SSH. All five steps passed:

1. **SDK version confirmed**: `show version detail` → EosSdk 2.23.1 —
   exactly matching a tagged release at github.com/aristanetworks/EosSdk
   (`v2.23.1`), which is what `cpp/shim.h`/`cpp/shim.cc` are now written
   and verified against (BSD-3-Clause, matches the SDK's own license).
2. **`cpp/shim.cc` compiles and links** against the real headers and the
   switch's own `/usr/lib64/libeos.so.2.23.1`, built in an AlmaLinux 9.3
   container matching the switch's glibc (2.34 on both) — the switch
   itself has no C++ toolchain or internet egress, so on-switch
   compilation (the brief's first preference) wasn't available; this
   container is the "matching container/chroot" fallback the brief
   anticipated (§15).
3. **Agent registration, `agent_option`, `status_set`** confirmed via
   `crates/phase0-smoke`, visible in `show daemon phase0smoke`.
4. **`ip_addr_add`/`ip_addr_del`** confirmed by reading back
   `ip_intf_mgr::ip_addrs()` and independently via `show ipv6 interface`
   on a scratch `Loopback999` (never touched a real physical interface).
5. **SWIX packaging**: built an RPM, packaged it with the switch's own
   `/usr/bin/swix create`, installed via `copy ... extension:` /
   `extension <name>.swix`, and re-ran the smoke test from the
   RPM-installed `/usr/bin/phase0smoke` — same clean result.

### What changed from the pre-Phase-0 draft

- `eos::sdk` has an explicit-name constructor (`sdk(std::string const &
  name)`); the agent's identity comes from *that*, not a constructor
  parameter on `Agent`/`agent_handler`.
- `agent_handler` already provides `get_agent_mgr()` — no separate
  pointer needed.
- `main_loop` lives on `eos::sdk`, not the handler, and **asserts on an
  empty/null argv** — `main_loop(0, nullptr)` reliably aborts with
  SIGABRT inside `eos::sdk::SdkImpl::main_loop`. Found this the hard way
  via a crash dump on the switch; fixed by threading the process's real
  `std::env::args()` through the bridge into `main_loop(argc, argv)`.
- `eos::sdk_scoped_lock` (documented in `eos/sdk.h`) is the SDK's own
  sanctioned mechanism for calling into manager objects from a thread
  other than the one running `main_loop` — this is what resolved the
  cross-thread dispatch question the original design left open. Every
  `Agent` method but `run()` takes one internally.
- The runtime library is `libeos.so` (confirmed via `rpm -ql EosSdk` on
  the switch), not `libeossdk` as originally assumed in `build.rs`.
- **EOS SDK binary filenames cannot contain dashes** — `phase0-smoke`
  failed registration ("EosSdk binary names cannot contain dashes");
  renaming the deployed file to `phase0smoke` fixed it. `miapd`'s own
  binary name has no dash, so this doesn't affect the real daemon, but
  it's a real constraint worth remembering for any future tooling names.
- A daemon left `no shutdown` gets restarted by ProcMgr if the process
  exits on its own — expected behavior (see `agent_mgr::exit()`'s docs),
  but easy to trip over when a one-shot test process calls `stop()` and
  returns instead of idling.

See `crates/phase0-smoke/src/main.rs` for the validated pattern this all
adds up to: a dedicated OS thread runs `Agent::run()`, and other threads
touch the same `Agent` through a raw pointer wrapped in a justified
`unsafe impl Send + Sync` (see `bridge.rs`), each call taking the SDK's
own scoped lock.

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
DCS-7050SX3 running EOS 4.33.0F exactly (glibc 2.34 on both) during
Phase 0, since the switch itself has no compiler and no internet egress.

## `SdkBackend` (2026-07-21)

`miapd-eos`'s `SdkBackend` — the real `EosControl` implementation for
addressing/status — is now fully implemented and validated end to end on
real hardware (`crates/phase0-smoke/src/sdkbackend_smoke.rs`), using the
`AgentHandle` + `spawn_blocking` pattern from `phase0-smoke`. Porting it
surfaced two more real bugs (see `sdk_backend.rs`'s module doc for the
fixes): `SdkBackend::new` must wait for `on_initialized` before returning,
and `Agent::on_agent_enabled` must call `agent_shutdown_complete_is(true)`
itself, since overriding that virtual method replaces the SDK's default
implementation (without it, `daemon <name> / shutdown` hangs forever).

That module doc also has a debugging story worth reading before touching
this code again: a long real-hardware investigation initially pointed at
an apparent EOS SDK thread-affinity requirement, which turned out to be a
red herring — the actual cause was a scratch test interface accumulating
stale state after ~10 rapid reconfigurations in one session. **Lesson:
when a real-hardware test misbehaves in a way that "shouldn't be
possible," rule out stale state on whatever switch config is being reused
across iterations before concluding the code is at fault.**

## Re-running smoke tests

Re-run the on-switch smoke test whenever `shim.h`/`shim.cc` (or
`sdk_backend.rs`) change non-trivially — the container + real switch loop
used here is fast (a few minutes end to end) and cheap to repeat. Use a
freshly created scratch interface per test session rather than reusing
one across many iterations (see the lesson above).
