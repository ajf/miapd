# miapd — DHCPv6 Prefix Delegation Daemon for Arista EOS — Implementation Brief

**Name:** `miapd` — the IA_PD that's *Missing In Arista*. Use this everywhere: crate name (`miapd`), binary name, SWIX package name, EOS daemon name (`daemon miapd` in running-config, `show daemon miapd` for status), and syslog identity.

**Status:** Implemented and validated on real hardware — see §17 for what's done and what remains. This document stays the contract for requirements and shape; where reality diverged from an assumption, an *[implemented]* note marks it inline.
**Target hardware:** Arista DCS-7050SX3-48YC12-F (x86-64 control plane), Arista **EOS 4.33.0F (fixed — cannot be upgraded)**.
**Language:** Rust (2024 edition; requires Rust 1.85+ toolchain), idiomatic. *[implemented: the actual floor is 1.87 (required by `dhcproto` 0.15); `rust-toolchain.toml` pins 1.92.]*
**License:** GPLv3.

This document is the contract. It captures *what* to build and *how it must be shaped*, plus the platform facts and design decisions already resolved. Where a decision is still open it is flagged **OPEN**. Do not silently deviate from the resolved decisions.

---

## 1. Problem statement

Arista EOS has no built-in DHCPv6 client that performs **prefix delegation (IA_PD)**. We need a daemon that runs on the switch, requests an IPv6 prefix (IA_PD only, never IA_NA) from an upstream DHCPv6 server over a configured upstream interface, carves that prefix into per-interface /64s for a configured set of downstream interfaces, and keeps EOS's interface addressing and Router Advertisements in sync with the current lease — including graceful migration when the upstream delegation changes.

This is the classic "ISP hands you a /56, you light up your internal subnets from it" behaviour, implemented natively on EOS.

---

## 2. Goals and non-goals

**Goals**

- Act as a DHCPv6 **client** on one configured upstream interface, requesting **IA_PD only**.
- Support a requested prefix hint size (e.g. `/56`, `/60`).
- Distribute the delegated prefix across configured downstream interfaces, each at a configured **offset**, each receiving a **fixed /64** (resolved decision — see §7).
- Assign the switch's own IPv6 address on each downstream interface (from that /64) via the EOS SDK.
- Drive EOS's native Router Advertisement so downstream hosts autoconfigure from the delegated /64s (resolved decision — see §6).
- On upstream prefix change, **deprecate** the old prefix by lowering its advertised valid/preferred lifetimes so existing hosts migrate to the new prefix, then withdraw the old prefix once drained.
- **Reconcile** on startup: remove stale IPv6 prefixes/addresses left on configured interfaces from a previous run or delegation.
- Be a **single process**.
- Integrate with **native EOS services**: agent lifecycle, configuration, status (`show daemon <name>`), and logging.

**Non-goals**

- No IA_NA (normal address leasing). The client must never request or install IA_NA addresses.
- No DHCPv6 *server* functionality.
- No management of interfaces not listed in config.
- No implementation of a full RA/ND stack (we lean on EOS's — resolved decision §6).
- No live testing against the production ISP (Comcast). See §16.

---

## 3. Target platform facts (validated)

- **EOS SDK is C++ only**, BSD-3-Clause licensed. There is **no C API** and **no mature public Rust binding** (the crates named `eos-sys` / `rust-eos` are Epic Online Services and EOSIO blockchain respectively — unrelated). Native SDK use therefore requires a **thin C++ shim** bridged to Rust.
- The EOS SDK **agent model** (`agent_handler` / `agent_mgr`) provides: `on_initialized`, `on_agent_enabled(bool)`, `on_agent_option(name, value)`, `on_agent_rpc`, config read via `agent_option(name)`, status publish via `status_set(key, value)` (surfaced through `show daemon <name>` and eAPI). This is our integration point for lifecycle, config, and status.
- The EOS SDK **`ip_intf_mgr`** can read and modify interface IP addresses (`ip_addrs`, `ip_addr_add`, `ip_addr_del`, `ip_addrs_is`, plus `ip_addr_merge_mode` to control merge-vs-replace against CLI config). It covers IPv4 and IPv6. It exposes **no** control over Router Advertisements, ND, or address/prefix **lifetimes**.
- RA / prefix lifetime control lives in the EOS CLI command **`ipv6 nd prefix <prefix> [<valid-lifetime> [<preferred-lifetime>]] [no-autoconfig | no-advertise]`** (defaults: valid 2 592 000 s, preferred 604 800 s). Setting at least one `ipv6 nd prefix` on an interface switches it to advertising only the explicitly listed prefixes. This is reachable via **eAPI** (JSON-RPC), not the SDK.
- The 7050SX3 control plane is x86-64. We will **compile on the switch over SSH** (user-provided), sidestepping glibc/toolchain-mismatch risk from cross-compiling against EOS's runtime. *[implemented differently: the switch turned out to have no C++ toolchain and no internet egress, so builds happen in an AlmaLinux 9.3 container whose glibc (2.34) exactly matches the switch's — the "matching container/chroot" fallback anticipated in §15.]*
- **EOS version is pinned at 4.33.0F.** The matching EosSdk train is **2.23.x** (published releases bracket it: v2.23.0 ↔ EOS 4.32.1F, v2.23.2 ↔ EOS 4.33.1F; no tagged release for 4.33.0F specifically). Therefore: build against the SDK headers/libs as found on the switch, verify the installed SDK version up front (`show version detail` / SDK stubs on-box), and do not use API surface introduced after 2.23.x. All SDK features this design relies on (agent, ip_intf) long predate 2.23, so this is a build-environment constraint, not a feature risk. *[implemented: the switch reports EosSdk 2.23.1, which does have a matching GitHub tag (`v2.23.1`) — headers come from that tag, and the link target is the switch's own `/usr/lib64/libeos.so.2.23.1` copied off-box.]*

---

## 4. Resolved design decisions

1. **RA strategy:** Use EOS's built-in Router Advertisement. The daemon assigns interface addresses via the SDK and manages `ipv6 nd prefix` entries and their valid/preferred lifetimes via eAPI. EOS ND emits the RAs. We do **not** send our own RAs.
2. **Downstream prefix size:** Fixed **/64** per downstream interface. Each interface's configured **offset** indexes a /64 within the delegated block (offset *n* → the *n*-th /64).
3. **Configuration source:** Native EOS **`daemon` agent-options**, read via the SDK's `on_agent_option` / `agent_option`. Config appears in running-config, as EOS operators expect. **This supersedes the original "TOML config file" requirement** — there is no TOML config file for runtime settings. (Retain TOML only if some purely-local, non-operational settings emerge; none are currently identified.)

> **Note on the style guide:** the original brief said "use TOML for config file format." The resolved decision above replaces that for runtime configuration. Flagging explicitly so the implementer does not add a redundant TOML layer.

---

## 5. High-level architecture

Single Rust binary, packaged as an EOS extension (SWIX), run as an EOS daemon. Internally, an async runtime (tokio) with these cooperating components, each a distinct type with a clear responsibility:

```
                    ┌──────────────────────────────────────────────┐
                    │                  Daemon (root)                │
                    │  owns config, wiring, shutdown, supervision   │
                    └───────┬───────────────┬───────────────┬───────┘
                            │               │               │
              ┌─────────────▼──┐   ┌─────────▼────────┐   ┌──▼───────────────┐
              │ Dhcp6Client    │   │ LeaseStore       │   │ EosControl       │
              │ (IA_PD state   │   │ (sqlite          │   │ (trait; SDK+eAPI │
              │  machine over  │   │  persistence)    │   │  behind it)      │
              │  UDP + dhcproto│   └──────────────────┘   └──┬────────────┬──┘
              └───────┬────────┘                            │            │
                      │ lease events                        │            │
              ┌───────▼───────────────────────────┐  ┌──────▼──────┐ ┌───▼─────────┐
              │ PrefixPlanner                       │  │ SdkBackend  │ │ EapiBackend │
              │ delegated prefix + offsets → desired│  │ (ip_intf,   │ │ (ipv6 nd    │
              │ per-interface /64 + switch address  │  │  agent,     │ │  prefix,    │
              │ + reconciliation diff               │  │  status)    │ │  lifetimes) │
              └─────────────────────────────────────┘  └─────────────┘ └─────────────┘
```

Key seam: **`EosControl` is a trait.** The real implementation talks to the SDK (via the C++ shim) and eAPI; a mock implementation backs unit tests. Nothing above `EosControl` knows whether it's talking to a real switch. This is what makes the daemon testable without hardware and without touching the ISP.

---

## 6. Rust ↔ EOS SDK bridge (the highest-risk piece)

The SDK is C++. Approach:

- Write a **minimal C++ shim** exposing only the SDK surface we need (agent registration/lifecycle, option reads, `status_set`, and `ip_intf_mgr` add/del/read for IPv6 addresses). Bridge it to Rust with the **`cxx`** crate (preferred — safe, idiomatic, generates the FFI both ways) or hand-rolled `extern "C"` + `bindgen` if `cxx` proves awkward against the SDK's manager/handler pattern.
- The SDK's event loop is callback-driven (`agent_main_loop`). Decide the threading model early: run the SDK loop on its own thread and bridge events to the tokio world via channels, OR drive everything from the SDK loop and use a current-thread tokio runtime. **Recommendation:** SDK loop on a dedicated thread; forward `on_agent_option` / `on_agent_enabled` / reconnect events into an `mpsc` channel the async core consumes. Keep all SDK object access on the SDK thread (SDK managers are not thread-safe).

**De-risk before writing the daemon (explicit user instruction):** Build and run a *tiny* binary on the switch that: links the shim, registers a trivial agent, reads one agent-option, publishes one `status_set` value visible in `show daemon`, and adds+removes one IPv6 address on a scratch interface via `ip_intf_mgr`. Do **not** proceed to the full daemon until this compiles and runs on the target switch. This validates the toolchain, the C++/Rust bridge, the SWIX packaging, and the SDK linkage in one shot — the four things most likely to force a rewrite if discovered late. *[done: this de-risk pass ran clean on real hardware — see `crates/miapd-eos-sys/README.md` for the findings it surfaced.]*

---

## 7. Prefix allocation model

- Upstream delegates a prefix of the negotiated size (hint from config, actual from server), e.g. `2001:db8:abcd::/56`.
- Each downstream interface config entry: `{ interface: "Ethernet1", offset: <u64> }`.
- Interface receives the /64 = `delegated_prefix` with bits `[delegated_len .. 64)` set to `offset`. Validate `offset < 2^(64 - delegated_len)`; reject config where an offset overflows the delegation.
- The switch's own address on that interface: the /64 combined with a **per-interface, user-configured host offset** (the interface-identifier / host part of the address). This is explicit configuration — **do not assume `::1`**. If omitted for an interface, default to `::1`, but the option must exist and be honoured per interface. This is the address `ip_intf_mgr` installs and the address EOS ND will advertise the prefix for. Model it as its own type (e.g. `HostOffset(u64)` or a 64-bit interface-identifier newtype), validated to fit within the host bits.
- Represent prefixes/addresses with the `ipnet` + `std::net::Ipv6Addr` types; do prefix math with checked shifts, never string manipulation.

---

## 8. DHCPv6 IA_PD client state machine

Implement per **RFC 8415**, IA_PD only. `dhcproto::v6` handles wire encode/decode (`Message`, `MessageType`, `DhcpOption`, `IAPD`, `IAPrefix`, `ORO`, `StatusCode`, client/server `DUID`). We own the state machine and timers.

- **Transport:** UDP socket bound to the upstream interface's link-local address, client port **546**, sending to `ff02::1:2` (All_DHCP_Relay_Agents_and_Servers) port **547**. Must bind to the specific upstream interface (SO_BINDTODEVICE / scope id) — the link-local multicast requires the correct scope.
- **DUID:** generate once, persist (see §11). DUID-LLT or DUID-LL from the upstream interface MAC.
- **States:** `Soliciting → Requesting → Bound → Renewing (T1) → Rebinding (T2) → (Bound | Soliciting)`. Handle `Advertise` selection (highest preference / first), `Reply` with IA_PD + IAPrefix, and `StatusCode` (e.g. `NoPrefixAvail`). Honour `Rapid Commit` only if we choose to send it (**OPEN**, default: no rapid commit).
- **Timers:** T1/T2 from the IA_PD; per-prefix preferred/valid lifetimes from IAPrefix. Use tokio timers. Apply jitter/backoff per RFC 8415 §15 (SOL_MAX_RT etc.) — do not hand-roll arbitrary retransmit constants; use the RFC values.
- **Lifetime = 0 / prefix withdrawn:** treat as release of that prefix; trigger downstream withdrawal + migration (§9).

The state machine should be a `Dhcp6Client` type with an `impl` exposing something like `async fn run(self, ...) -> !` that emits `LeaseEvent`s (`Acquired { prefix, t1, t2, preferred, valid }`, `Renewed { .. }`, `Changed { old, new }`, `Lost`) to the core. Transitions modelled with an internal `enum State`; no sprawling free functions.

---

## 9. Applying a lease + prefix-change migration

On each `LeaseEvent`, `PrefixPlanner` computes the **desired state**: for every configured downstream interface, the /64 (from current delegation + offset), the switch address, and the RA prefix entry with lifetimes derived from the DHCPv6 IAPrefix lifetimes. Then `EosControl` reconciles actual → desired.

**Steady state (Acquired / Renewed):**
- Ensure each interface has its `<prefix>::1/64` address (SDK `ip_addr_add`, idempotent).
- Ensure `ipv6 nd prefix <prefix>/64 <valid> <preferred>` is configured per interface (eAPI), lifetimes tracking the delegated prefix's remaining lifetimes.

**Prefix change (`Changed { old, new }`) — graceful migration:**
1. Add the **new** prefix's address + `ipv6 nd prefix` entry on each interface (hosts start seeing the new prefix).
2. **Deprecate the old** prefix: reconfigure its `ipv6 nd prefix` with a low **preferred-lifetime (0 → deprecated)** and a short **valid-lifetime**, so RFC 4862 host behaviour deprecates the old addresses and prefers the new ones. Do *not* yank it instantly.
3. After a drain interval (≥ the old valid-lifetime we advertised, bounded by a config max), **withdraw** the old prefix: remove `ipv6 nd prefix` and the old interface address.

Model migration as an explicit small state machine per (interface, prefix) so a second change mid-migration is handled deterministically rather than racing.

**Reconciliation on startup:** read actual addresses (`ip_intf_mgr.ip_addrs`) and actual `ipv6 nd prefix` entries (eAPI `show`), diff against desired for the *current persisted lease*, and remove anything on a configured interface that isn't in the desired set (stale prefixes from a prior delegation/run). Never touch addresses on interfaces not in config.

---

## 10. EOS integration surfaces — summary

| Concern | Mechanism | Why |
|---|---|---|
| Lifecycle, enable/disable, config, status | EOS SDK agent (`agent_handler`/`agent_mgr`) via C++ shim | Native `show daemon`, running-config, operator UX |
| Assign/remove switch IPv6 address on interface | eAPI (`config` → `interface` → `ipv6 address …`) | *[revised from `ip_intf_mgr`: SDK-written addresses silently lose source arbitration on any interface already carrying CLI IPv6 config (even bare `ipv6 enable`) — observed live on a production SVI. CLI-source writes coexist deterministically; the SDK remains for operational reads.]* |
| RA prefix advertisement + valid/preferred lifetimes | eAPI (`config` → `interface` → `ipv6 nd prefix …`) | SDK cannot do RA/lifetimes |
| Read current `ipv6 nd prefix` state for reconciliation | eAPI (`show` / `show running-config`) | SDK cannot read RA config |
| Logging | syslog via SDK/tracing → EOS logs | Native log integration |

For eAPI from a local on-switch process, connect over the local Unix domain socket / loopback eAPI endpoint (no off-box credentials). Wrap eAPI in an async client type; model command sets as typed structs serialized to the eAPI JSON-RPC request, responses parsed into typed results. **Do not** shell out to `Cli`/`FastCli` — go through eAPI.

---

## 11. Persistence (sqlite)

Persist the minimum needed to survive a daemon restart without a full re-solicit and to enable reconciliation:

- `client_duid` (blob) — stable identity.
- Current lease: server DUID, IAID, delegated prefix, T1/T2, preferred/valid lifetimes, acquisition timestamp.
- In-flight migrations: (interface, old_prefix, deprecate_deadline) so a restart mid-migration resumes correctly.

Use **`rusqlite`** with the bundled SQLite. Note this pulls in a C dependency compiled from source; the original brief explicitly sanctioned sqlite, and it links statically with no external system lib — acceptable and called out here for transparency. Schema managed with simple embedded migrations. All DB access behind a `LeaseStore` trait so tests use an in-memory (`:memory:`) or mock store.

---

## 12. Configuration (EOS `daemon` agent-options)

Configured under `daemon <name>` in running-config; read via `agent_option(name)` and reacted to via `on_agent_option`. Proposed option keys:

- `upstream-interface` — e.g. `Ethernet49` (interface we solicit IA_PD on).
- `prefix-hint-length` — e.g. `56` (requested delegation size).
- `downstream` — repeatable/encoded list of `interface:prefix-offset[:host-offset]`, e.g. `Ethernet1:0:1,Ethernet2:1:beef` (host-offset is the hex host part of the switch's address in that /64; defaults to `1` i.e. `::1` when omitted). EOS agent-options are string key/values; encode the list compactly, parse into typed config, validating prefix-offsets against the delegation size and host-offsets against 64 host bits.
- `max-drain-seconds` — cap on how long a deprecated prefix lingers before withdrawal.
- Optional: `rapid-commit` (bool, default false), `status-verbosity`.

Validate all options on load and on change; publish validation errors via `status_set` so `show daemon <name>` shows misconfig. Re-reading config at runtime must safely re-plan (add new downstreams, drain removed ones) rather than requiring a restart. *[implemented: `on_agent_option` events are coalesced (500 ms settle) into a full reload — downstream changes re-plan in place, invalid config is rejected with the old config kept running, and upstream/hint/rapid-commit changes rebuild the DHCPv6 client in-process without a process restart.]*

Publish via `status_set`: current state (Bound/Renewing/…), delegated prefix, per-interface assigned /64 + lifetimes, last error, time of last renewal.

---

## 13. Rust design conventions (hard requirements)

- Idiomatic Rust, **edition 2024** (pin a Rust 1.85+ toolchain via `rust-toolchain.toml`). Model the domain with types: `enum State`, `struct Lease`, `struct DownstreamPlan`, newtypes for `Offset`, `PrefixLen`, etc. Prefer `Ipv6Net`/`Ipv6Addr` over strings.
- **No stringly-typed (or primitively-typed) values for anything finite and knowable a priori — everything gets its own type, and semantically different things never share a type.** If two values have the same representation but different meanings, wrap them in distinct newtypes so the compiler rejects mixing them: e.g. `DelegatedPrefix(Ipv6Net)` vs `DownstreamPrefix(Ipv6Net)`, `PrefixOffset(u64)` vs `HostOffset(u64)`, `UpstreamInterface(IntfId)` vs `DownstreamInterface(IntfId)`. Interface names, DUIDs, IAIDs, lifetimes (`PreferredLifetime`/`ValidLifetime`, not bare `u32` seconds) all follow the same rule. Closed sets are `enum`s, never strings matched at runtime. Conversions between these types are explicit constructor/`From` impls that carry the validation.
- **Traits at every seam:** `EosControl`, `LeaseStore`, and the DHCP transport should be traits with a real impl + a mock impl. This is both idiomatic and the mechanism for hardware-free testing.
- Use `impl` blocks; **no freestanding functions** except genuine, obviously-utility helpers that don't belong to any one type.
- **Functional iteration** (`iter`/`map`/`filter`/`fold`/`try_fold`/collect) over imperative `for` loops wherever it reads cleanly.
- Proper borrowing/lifetimes; avoid needless `clone()`; avoid `Rc<RefCell>`-style escape hatches unless justified.
- Error handling: `thiserror` for library error enums, `anyhow` acceptable only at the binary's top edge. No `unwrap()`/`expect()` in non-test code paths that can fail at runtime.
- Async with **tokio**. Structured concurrency; graceful shutdown wired to `on_agent_enabled(false)` and signals.
- Must pass `cargo fmt --check`, `cargo clippy --all-targets --all-features -D warnings`, and build clean. Treat clippy warnings as errors.
- Prefer upstream crates over reinvention (see §14). **Hard requirement:** DHCPv6 packet parsing/protocol types come from an upstream crate (`dhcproto`), not hand-rolled.
- **Zero native/`-sys` dependencies** except: (a) the Arista EOS SDK via the shim (sanctioned exception), and (b) bundled SQLite via `rusqlite` (sanctioned by the persistence requirement). Any *additional* native dependency must be raised with the user before adding.

---

## 14. Dependencies + GPLv3 license audit

All proposed dependencies are GPLv3-compatible (permissive or MIT/Apache-2.0, which flow into GPLv3):

| Crate / component | Purpose | License | GPLv3-compatible? |
|---|---|---|---|
| `dhcproto` | DHCPv6 parse/encode incl. IA_PD | MIT | Yes |
| `tokio` | async runtime, UDP, timers | MIT | Yes |
| `rusqlite` (bundled) | persistence | MIT | Yes |
| `serde` / `serde_json` | eAPI JSON-RPC (de)serialization | MIT / Apache-2.0 | Yes |
| `ipnet` | IPv6 prefix math | MIT / Apache-2.0 | Yes |
| `thiserror` / `anyhow` | error handling | MIT / Apache-2.0 | Yes |
| `tracing` (+ syslog appender) | logging | MIT | Yes |
| `cxx` | C++/Rust bridge | MIT / Apache-2.0 | Yes |
| Arista EOS SDK | native agent + interface control | BSD-3-Clause | Yes (permissive → GPLv3 OK) |
| bundled SQLite (C) | via rusqlite | Public domain | Yes |

**License nuances to keep in view (verify at implementation time with `cargo deny`):**
- Run **`cargo deny check licenses`** in CI with an allowlist; fail the build on anything copyleft-incompatible or unknown that sneaks in transitively.
- BSD-3-Clause on the SDK is one-way compatible: a GPLv3 program may link BSD-3 code. Preserve the SDK's copyright/license notice in distribution.
- The daemon links, at runtime on the switch, against **Arista's proprietary EOS platform libraries** (through the SDK). GPLv3's **System Library exception** is intended to cover exactly this (the OS/platform the program runs on). This is almost certainly fine for a binary that runs only on EOS, but note it as the one licensing point to sanity-check before any external distribution. Not a concern for private/in-house use.

---

## 15. Build & packaging

- **Compile on the switch over SSH** (user-provided access) to guarantee glibc/toolchain match with EOS's runtime. Install a Rust toolchain in the on-switch build environment (or a matching container/chroot the user can point at). Confirm the C++ shim compiles with the switch's toolchain against the installed SDK headers/libs. *[implemented: the switch has no compiler and no internet egress, so the container/chroot fallback is the real path — an AlmaLinux 9.3 container matching the switch's glibc (2.34), with EosSdk headers from the matching GitHub tag and the switch's own `libeos.so` as the link target. See `crates/miapd-eos-sys/README.md`.]*
- Package as a **SWIX** extension (RPM inside SWIX) that drops the binary and registers the daemon. Provide the `daemon` config snippet in the docs. *[implemented: `scripts/package-swix.sh` builds the RPM + SWIX in the build container (the SWIX zip layout was learned from the on-switch `/usr/bin/swix` source); the install commands and config snippet are in the README. Verified live: daemon bound running from the RPM-installed `/usr/bin/miapd`.]*
- Provide a `justfile`/`Makefile` (or cargo-xtask) for: build, clippy, test, package-swix, tail-logs.

---

## 16. Testing strategy

**Constraints (from user):** Do **not** live-test against the ISP (Comcast). Prefer mocks + unit tests. Only put anything on real hardware when confident it'll work with minimal change.

- **Unit tests (bulk of coverage, no hardware):**
  - DHCPv6 state machine driven by a **mock transport** feeding canned `Advertise`/`Reply`/`StatusCode` messages (built with `dhcproto`); assert state transitions, timer scheduling, lifetime handling, prefix-change and migration sequencing, and 0-lifetime withdrawal.
  - `PrefixPlanner`: given a delegation + offsets, assert exact /64s, addresses, and the reconcile diff (add/keep/deprecate/withdraw sets), including offset-overflow rejection.
  - `EosControl` **mock**: assert the daemon issues the expected SDK/eAPI operations in the expected order for each scenario (acquire, renew, change-with-migration, restart-reconcile).
  - `LeaseStore` against `:memory:` sqlite: persistence round-trips and restart-resume of in-flight migrations.
- **Golden packet tests:** encode our SOLICIT/REQUEST/RENEW with `dhcproto` and assert byte-level structure (IA_PD present, IA_NA absent, ORO/DUID correct).
- **Integration harness (optional, hardware-free):** a local mock DHCPv6 server (a test-only responder) exercising the real UDP path over loopback with multicast disabled — validates socket/transport wiring without a server on the wire.
- **On-switch, controlled:** the §6 de-risk pass first. Then the full daemon tested against a **lab/mock DHCPv6-PD server** (e.g. a local `kea`/`dnsmasq`/`wide-dhcpv6` instance on a directly connected port) — **never** the Comcast uplink. Verify address assignment, RA/`ipv6 nd prefix` state via `show`, and a manual prefix-change migration. *[implemented: EOS ships `kea-dhcp6` on-box, so the lab ran Kea on a scratch SVI with the client on the same interface (local multicast loop, zero cabling) — the full lifecycle including renewals, restart-resume, prefix-change migration, and expiry/recovery was observed live.]*

Every non-trivial task should end with the clippy/fmt/test gate green.

---

## 17. Implementation status

*(This section originally proposed a sequenced implementation plan; the sequencing is retired now that the work it ordered is done, and the section records status instead.)*

**Done and validated on real hardware** (Arista DCS-7050SX3-48YC12-F, EOS 4.33.0F, EosSdk 2.23.1):

- **SDK bridge de-risk:** C++ shim + `cxx`, exercised end to end on the switch — agent registration, option read, `status_set`, IPv6 address add/del via `ip_intf_mgr`, and SWIX packaging via the on-switch `swix` tool.
- **Core domain, no hardware:** types, `PrefixPlanner`, `LeaseStore` (sqlite + mock), `EosControl` trait + mock, unit + golden-packet tests.
- **DHCPv6 client:** IA_PD state machine over `dhcproto` + mock transport; RFC 8415 §15 timers, renew/rebind, StatusCode handling, multi-IAPrefix Replies (§18.2.10.1 migration shape).
- **Real `EosControl`:** SDK backend (addressing/status via the shim, with Sysdb watch-event confirmation) + eAPI backend (`ipv6 nd prefix` writes and typed readback over the local unix socket — which required HTTP/1.0 framing against the nginx-fronted endpoint).
- **Migration + reconciliation:** graceful prefix-change deprecation/withdrawal, startup reconcile, and restart-resume — all observed live against an on-box Kea lab server (§16), including server-death expiry and re-acquisition.
- **Hardening:** clippy/fmt/`cargo deny` gates green in both feature flavors.
- **Status publication (§12):** state, delegated prefix + lifetimes, per-interface /64s, last renewal, and last error published via `status_set` (with `status_del` cleanup on lease loss) — verified live through a bound→expiry→re-acquisition cycle.

- **SWIX packaging (§15):** container-built RPM + SWIX via `scripts/package-swix.sh` — daemon verified bound running from the RPM-installed `/usr/bin/miapd`.

- **Runtime re-plan (§12):** option changes reload + validate in place — downstream additions install from the current lease, removals drain via the §9 migration machinery (with the switch address captured in the migration record, since the interface has left the config by drain time), invalid config is rejected and published as `last-error`, and client-affecting options rebuild the DHCPv6 client in-process (same PID, lease resumed). Verified live for all four paths.

- **`ip_addr_merge_mode` policy (§18):** resolved, then superseded — real-interface deployment showed SDK-written addresses silently losing arbitration on any CLI-configured interface regardless of merge mode, so addresses are now written via eAPI as CLI-source config (the merge-mode machinery is removed); see §18 and the §10 table. Also fixed for real interfaces: `ip_addrs` returns IPv4 entries on dual-stack interfaces, now filtered during reconciliation reads.
- **Live against the real upstream:** deployed with a production SVI as upstream and a dual-stack production SVI as downstream — real /60 delegation acquired, first /64 + RA installed alongside the interface's existing IPv4/CLI config.

**Remaining:** nothing — all §18 decisions are resolved or explicitly deferred in place.

---

## 18. Open questions for the implementer / user

- **Rapid Commit:** send 2-message (Solicit+RC → Reply) or stick to 4-message exchange? Default: 4-message, no RC. *[status: 4-message implemented; the `rapid-commit` option is parsed but RC is not sent — enabling it would be new work.]*
- **Multiple upstreams / multiple IA_PDs:** current scope is one upstream, one IA_PD. Confirm that's sufficient. *[status: single upstream/IA_PD implemented, per scope.]*
- **T1/T2 = 0 (server lets client choose):** confirm preferred renew behaviour (default: derive sensible T1/T2 from preferred-lifetime per RFC 8415 guidance). *[status: implemented as T1 = 0.5 × preferred, T2 = 0.8 × preferred.]*
- **`ip_addr_merge_mode`:** confirm the daemon should *own* the downstream interface addresses (replace) vs. merge with any CLI-configured addresses. Default: the daemon owns addresses on configured downstreams. *[status: **RESOLVED** — the daemon owns IPv6 addressing on its downstreams. `install_plan` pins merge mode to `false` (EOS's replace-style source arbitration) explicitly before every address add, and static CLI IPv6 addresses on managed downstreams are documented as unsupported (CLI outranks agents in replace arbitration, so a static would displace the delegated address — merging isn't achievable: on-hardware testing showed merge=true making the agent's addresses silently stop applying, sticky across restarts and re-acquire cycles). The investigation also surfaced and fixed three robustness bugs: SDK C++ exceptions (e.g. `eos::address_overlap_error`) crossing the cxx boundary aborted the process into a ProcMgr crash loop — now caught in the shim and surfaced as errors; a downstream *moved* to another interface with the same offset needs withdraw-before-install (same /64 on two interfaces is an EOS address overlap) — now handled, with duplicate prefix offsets additionally rejected at config validation; and startup reconciliation failures are now non-fatal so persistent Sysdb conflicts can't wedge the daemon. Orphan cleanup: the daemon persists an applied-downstream ledger (interface → installed /64 + switch address, written *before* each install), and startup reconciliation withdraws ledger entries whose interface has left the downstream config — covering config changed while the daemon was down and re-plans that aborted mid-way. Verified live: downstream swapped while the daemon was shut down; on restart the old interface's config was withdrawn before the same /64 installed on the new one. The ledger cannot cover config that predates it (or a deleted ledger database) — recovery there is to re-add the interface as a downstream and move off it again, or reboot (agent Sysdb state does not survive reload).]*
- **Deprecation lifetimes:** exact low values advertised during migration (e.g. preferred 0, valid = min(remaining, `max-drain-seconds`)). Confirm bounds. *[status: implemented as preferred 0, valid = `max-drain-seconds` flat; the min-with-remaining refinement is not applied.]*

---

### Appendix: sources consulted
- Arista EOS SDK (GitHub, license, C++): https://github.com/aristanetworks/EosSdk
- EOS SDK modules & capabilities (ip_intf, IPv6): https://github.com/aristanetworks/EosSdk/wiki/Modules-and-Capabilities
- EOS SDK `agent` reference: https://aristanetworks.github.io/EosSdk/docs/2.22.1/ref/agent.html
- EOS SDK `ip_intf` reference: https://aristanetworks.github.io/EosSdk/docs/2.22.0/ref/ip_intf.html
- EOS IPv6 user manual (`ipv6 nd prefix`, RA): https://www.arista.com/en/um-eos/eos-ipv6
- `dhcproto` (DHCPv6, IA_PD, license): https://docs.rs/dhcproto/latest/dhcproto/ and https://crates.io/crates/dhcproto
- RFC 8415 (DHCPv6), RFC 4862 (SLAAC / address deprecation)
