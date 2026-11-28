<!-- box:begin -->
## box (iOS builds on a real Mac)

This project builds and tests on a real Mac through `box`, from any machine. Use it instead of a local Xcode.

- `box build`, `box test`, `box screenshot out.png`, `box run` (keeps the app open), `box exec -- <cmd>`,
  `box debug --break File.swift:42 --print count` (LLDB: stack and variables at the breakpoint),
  `box ui describe|tap|type|swipe|button|screen`, `box cancel`, `box purge --yes`, `box feedback "<text>"`
- Exit codes: 0 ok, 1 the build or tests failed (fix the code and run again), 2 bad usage or a local problem,
  3 box's side or the account (the message says which; do not retry 3 in a loop, tell the user).
- MCP: `claude mcp add box -- box mcp`, `codex mcp add box -- box mcp`.
- Setup and details: https://xenoci.com/setup
<!-- box:end -->
