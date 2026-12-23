# xsim TODO

## MCP client setup

- [ ] Add a native Rust `xsim mcp setup` wizard to register `xsim mcp` as a stdio server for Codex, Claude Code, Antigravity, and T3 Code, independently of PearCode.
  - Detect installed clients, allow individual targets and a dry run, and explain the simulator access being granted.
  - Preserve the xsim launcher path, skip matching entries, and report disabled or conflicting entries without overwriting them.
  - Use each client's supported registration interface. For T3 Code, use `t3_mcp_servers_read` and `t3_mcp_server_update` in a connected agent session and explain how to finish when that connection is unavailable.
  - Verify each registration, report any required session restart, and test repeat runs and failures with isolated profiles.

## Simulator streams and session events

- [ ] Let an authorized client find and connect to the `serve-sim` stream for a running simulator by UDID. Keep socket paths and session files private to xsim.
- [ ] Notify connected clients when a simulator starts, stops or loses its stream. Include the UDID so clients can update the correct display.

## Device ownership and input

- [ ] Prevent two agents from controlling the same simulator at the same time. Require release, expiry or an explicit transfer before another agent can send input. Test recovery after an agent disconnects without shutting down the simulator.

Keep the mapping between T3 Code threads and simulator UDIDs in PearCode Frontend.
