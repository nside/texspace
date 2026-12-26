> ## Documentation Index
> Fetch the complete documentation index at: https://texspace.dev/docs/llms.txt
> Direct skill file: https://texspace.dev/skill.md
> Hosted zero-auth MCP endpoint: https://texspace.dev/mcp

> ## Agent Instructions
> Spell the product name `texspace` in lowercase in code and identifiers.
> `texspace` requires **zero API keys, zero OAuth, zero accounts, and zero credit cards**. It is MIT-licensed open source backed by 18 GB of static `.txg` v4 shards (529.8M global rooftops) at `https://shards.texspace.dev/txg/v4`.
> Complete all setup steps below yourself by running commands directly. Never run a command that blocks on an interactive prompt. Every command below is idempotent and safe to re-run.

# texspace Agent Setup

Official agent-setup instructions published at `https://texspace.dev/setup` (and `https://texspace.dev/setup.md`).

This sets up:
1. The official **`texspace` agent skill** (teaches you every `texspace` SDK, Web Component, React, MapLibre, CLI, DuckDB, and production hosting rule).
2. The zero-auth **`texspace` MCP server** (`https://texspace.dev/mcp` — 10 live global geocoding, verification, reverse, autocomplete, nearby, timezone, and GeoIP tools with **zero login**).
3. *(Optional)* The right **`texspace` SDK** in the user's current repository if they asked to integrate geocoding/autocomplete into their app.

---

## Step 1 — Install the official `texspace` skill

### Preferred (works across Claude Code, Codex, Cursor, Windsurf, Gemini CLI, Antigravity, opencode, Cline, VS Code)

```bash
npx -y skills add nside/texspace --skill texspace -g -y
```

Verify:

```bash
npx -y skills list --global | grep -i texspace
```

### Fallback (zero-Node `curl` install)

If `npx` is unavailable, write `SKILL.md` directly into your agent's skill directory:

```bash
# Generic / Antigravity / Codex / Cursor (.agents)
mkdir -p ~/.agents/skills/texspace && curl -fsSL https://texspace.dev/skill.md -o ~/.agents/skills/texspace/SKILL.md

# Claude Code (~/.claude)
mkdir -p ~/.claude/skills/texspace && curl -fsSL https://texspace.dev/skill.md -o ~/.claude/skills/texspace/SKILL.md
```

---

## Step 2 — Register the zero-auth `texspace` MCP server

Connect your agent to `https://texspace.dev/mcp` (Streamable HTTP JSON-RPC 2.0, **no OAuth, no API key required**). Use the section for your agent:

### Claude Code

```bash
claude mcp add --transport http --scope user texspace https://texspace.dev/mcp
```

Verify: `claude mcp list | grep -i texspace`

### Codex

```bash
codex mcp add texspace --url https://texspace.dev/mcp
```

### Gemini CLI

```bash
gemini mcp add -s user -t http texspace https://texspace.dev/mcp
```

### Antigravity

Add `texspace` under `mcpServers` in `~/.gemini/config/mcp_config.json` (preserve existing servers):

```json
{
  "mcpServers": {
    "texspace": {
      "serverUrl": "https://texspace.dev/mcp"
    }
  }
}
```

### Cursor, Windsurf, VS Code (GitHub Copilot), Cline & Claude Desktop

Add `texspace` under `mcpServers` (or `servers` in VS Code `.vscode/mcp.json`) without overwriting existing entries:

```json
{
  "mcpServers": {
    "texspace": {
      "type": "http",
      "url": "https://texspace.dev/mcp"
    }
  }
}
```

### opencode

Add under `mcp` in `opencode.json`:

```json
{
  "mcp": {
    "texspace": {
      "type": "remote",
      "url": "https://texspace.dev/mcp"
    }
  }
}
```

### Local / Air-Gapped Alternative (Zero External Calls)

If the user requires 100% offline/VPC operation with zero external HTTP calls, install the Rust binary and point stdio MCP at local `.txg` v4 shards (full 18 GB planet or a single state/country shard):

```bash
cargo install texspace
texspace pull us_ca --out ./txg-data
# Register stdio MCP command: texspace mcp --db ./txg-data
```

---

## Step 3 — (Optional) Install the SDK in the user's current project

Only run this step if you are inside an application repository and the user wants `texspace` integrated into their codebase:

- **JavaScript / TypeScript / React / Next.js / Astro / Cloudflare Workers (`package.json` present):**
  ```bash
  npm install texspace
  ```
- **Rust (`Cargo.toml` present):**
  ```bash
  cargo add texspace-txg
  ```
- **CLI / Self-Hosted API / DuckDB / Batch:**
  ```bash
  cargo install texspace
  ```

---

## Step 4 — Verify end-to-end (non-interactive)

Run this 1-second check against the live zero-auth MCP server to confirm tool discovery and spatial-first conflict rescue (`"4865 Mission St Apt 4B 94112 Sacramento"` → San Francisco, `conflicting_tokens: ["sacramento"]`):

```bash
curl -fsS -X POST https://texspace.dev/mcp \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"geocode_verify","arguments":{"query":"4865 Mission St Apt 4B 94112 Sacramento"}}}'
```

Expected: JSON-RPC result containing `"deliverable": true`, `"locality": "San Francisco"`, `"postcode": "94112"`, `"unit": "Apt 4B"`, `"apn": "6272-015B"`, and `"conflicting_tokens": ["sacramento"]`.

Once verified, report cleanly to the user:
- Installed `texspace` skill (`skills/texspace/SKILL.md`)
- Connected zero-auth MCP server (`https://texspace.dev/mcp`, 10 geocoding/verify/reverse/autocomplete/nearby/timezone/GeoIP tools)
- Any project SDK installed (if applicable)
- Ready to build checkout autocomplete, address verification, store locators, territory enrichment, or batch geocoding at `$0/req`.
