#pragma once

// EOS SDK shim — the only file in this crate that touches the EOS SDK's
// C++ API directly. Everything on the Rust side of the cxx bridge
// (crates/miapd-eos-sys/src/bridge.rs) sees only strings/bools/vectors;
// all SDK type mapping (intf_id_t, ip_addr_t, agent_mgr, ip_intf_mgr...)
// happens in shim.cc.
//
// *** UNVERIFIED AGAINST THE REAL SDK ***
// This environment has no access to the proprietary EosSdk install (it
// ships only on Arista hardware / their SDK installer). The class shape
// below follows the documented `agent_handler` / `ip_intf_mgr` surface
// described in docs/design.md §3 and §6 and the SDK reference links in
// its appendix. Per docs/design.md §6 and §17 Phase 0, this MUST be
// built and exercised on the target 7060SX3 (EOS 4.33.0F, EosSdk ~2.23.x)
// before anything is built on top of it — expect to have to correct
// method names/signatures here once real headers are available. See this
// crate's README for the Phase 0 checklist.

#include <cstdint>
#include <memory>
#include <string>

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
  Agent(eos::sdk * sdk, std::string const & name);

  // Enter/leave the SDK's blocking main loop. Call `run()` from a
  // dedicated thread (design brief §6) — SDK manager objects are not
  // thread-safe, so all other Agent methods must only be called from
  // that same thread.
  void run();
  void stop();

  rust::String agent_option(rust::Str name) const;
  void status_set(rust::Str key, rust::Str value);

  bool ip_addr_add(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len);
  bool ip_addr_del(rust::Str intf_name, rust::Str addr, std::uint8_t prefix_len);
  rust::Vec<rust::String> ip_addrs(rust::Str intf_name) const;

  // eos::agent_handler overrides. Forward into the Rust callbacks
  // declared in bridge.rs (`on_initialized`, `on_agent_enabled`,
  // `on_agent_option`) rather than doing any real work here — keeps all
  // decision-making on the Rust side of the bridge.
  void on_initialized() override;
  void on_agent_enabled(bool enabled) override;
  void on_agent_option(std::string const & name, std::string const & value) override;

 private:
  eos::sdk * sdk_;
  eos::agent_mgr * agent_mgr_;
  eos::ip_intf_mgr * ip_intf_mgr_;
};

std::unique_ptr<Agent> new_agent(rust::Str name);

}  // namespace miapd::shim
