#pragma once

// EOS SDK shim — the only file in this crate that touches the EOS SDK's
// C++ API directly. Everything on the Rust side of the cxx bridge
// (crates/miapd-eos-sys/src/bridge.rs) sees only strings/bools/vectors;
// all SDK type mapping (intf_id_t, ip_addr_t, agent_mgr, ip_intf_mgr...)
// happens in shim.cc.
//
// Verified against the real EosSdk v2.23.1 headers (github.com/
// aristanetworks/EosSdk, tag v2.23.1 — the exact version installed on the
// target switch, confirmed via `show version detail`) during Phase 0
// (docs/design.md §6, §17), built in an AlmaLinux 9.3 container matching
// the switch's glibc (2.34) and linked against the switch's own
// /usr/lib64/libeos.so.2.23.1, then run on the real 7060SX3-family switch
// over SSH.
//
// Key findings from Phase 0 that shaped this file:
//   - `eos::sdk`'s explicit-name constructor (`sdk(std::string const &
//     name)`) is what ties this process to the `daemon <name>` config —
//     not a constructor parameter on `Agent`/`agent_handler` itself.
//   - `agent_handler` already provides `get_agent_mgr()` — no need to
//     stash a separate pointer for it.
//   - `main_loop` lives on `eos::sdk`, not on the handler: `sdk_->
//     main_loop(argc, argv)`.
//   - `eos::sdk_scoped_lock` is the SDK's own documented mechanism for
//     safely calling into manager objects from a thread other than the
//     one running `main_loop` (see eos/sdk.h) — this resolves the
//     cross-thread dispatch question the pre-Phase-0 draft of this file
//     flagged as unresolved.

#include <cstdint>
#include <memory>
#include <string>
#include <vector>

#include "rust/cxx.h"

#include <eos/agent.h>
#include <eos/ip_intf.h>
#include <eos/sdk.h>

namespace miapd::shim {

class Agent : public eos::agent_handler {
 public:
  // Takes `sdk` as a plain pointer (owned by the process-lifetime static
  // in shim.cc, not by Agent) specifically so `sdk->get_agent_mgr()` can
  // be passed to the `agent_handler` base-class constructor: base classes
  // initialize before any of Agent's own members, so this can't instead
  // be a `sdk_` member used in Agent's own mem-initializer-list.
  explicit Agent(eos::sdk * sdk);

  // Enter the SDK's blocking main loop; call this from a dedicated
  // thread (design brief §6). Every other method below takes an
  // `eos::sdk_scoped_lock` so it's safe to call from a different thread
  // while `run()` is in progress on this one (see eos/sdk.h). `args`
  // must be non-empty (this process's own argv) — `main_loop` asserts
  // internally on an empty/null argv.
  void run(rust::Vec<rust::String> args);
  // Requests the main loop to exit after its current pass (eos::agent_mgr::exit()).
  void stop();

  rust::String agent_option(rust::Str name) const;
  void status_set(rust::Str key, rust::Str value);

  bool ip_addr_add(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len);
  bool ip_addr_del(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len);
  rust::Vec<rust::String> ip_addrs(rust::Str intf_name) const;

  // eos::agent_handler overrides. Forward into the Rust callbacks
  // declared in bridge.rs (`on_initialized`, `on_agent_enabled`,
  // `on_agent_option`) rather than doing any real work here — keeps all
  // decision-making on the Rust side of the bridge. These always run on
  // the SDK's own thread (inside `run()`), so they don't need their own
  // `sdk_scoped_lock` (the SDK already holds it while dispatching
  // callbacks — see eos/sdk.h).
  void on_initialized() override;
  void on_agent_enabled(bool enabled) override;
  void on_agent_option(std::string const & name, std::string const & value) override;

 private:
  eos::sdk * sdk_;
  eos::ip_intf_mgr * ip_intf_mgr_;
};

std::unique_ptr<Agent> new_agent(rust::Str name);

}  // namespace miapd::shim
