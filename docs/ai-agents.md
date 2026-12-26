# AI agents (MCP)

`portkeep mcp` is an MCP server on stdio with five tools: `status`, `start`,
`stop`, `restart`, `logs`. It needs PortKeep running: the app, or
[`portkeep serve`](cli.md#without-the-app).

```bash
claude mcp add --scope user portkeep -- /path/to/portkeep mcp
```

`--scope user` connects it in all your projects. Without it, Claude Code connects it only in the
project you run the command from.

- Replies are plain text; `start` blocks until ready, so agents never poll.
- `logs` returns 20 lines by default (at most 200, lines cut at 300 characters).
- Only configured services can be controlled; there is no exec tool. Agents
  cannot add, change, remove or group services, change settings, or start or stop
  several at once: the MCP server has no way to ask for that (see [API](api.md)).
- Services with `ai = false` are invisible to agents. Starting a visible service
  still starts the hidden services it needs, without naming them. This keeps a
  service out of an agent's way; it is not a security boundary (an agent with a
  shell can use the CLI, which shows everything).
- Speaks MCP 2026-07-28 (per-request version, `server/discover`) and the older
  `initialize` handshake (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05).
