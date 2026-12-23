# xsim TODO

- [ ] Add a native Rust `xsim mcp setup` wizard to register `xsim mcp` as a stdio server for Codex, Claude Code, Antigravity, and T3 Code, independently of PearCode.
  - Detect installed clients, allow individual targets and a dry run, and explain the simulator access being granted.
  - Preserve the xsim launcher path, skip matching entries, and report disabled or conflicting entries without overwriting them.
  - Use each client's supported registration interface. For T3 Code, use `t3_mcp_servers_read` and `t3_mcp_server_update` in a connected agent session and explain how to finish when that connection is unavailable.
  - Verify each registration, report any required session restart, and test repeat runs and failures with isolated profiles.
