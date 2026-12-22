# lazyagents

Turn a folder into an AI agent. Give it a role, memory and skills, then switch between Codex, Claude Code, OpenCode, Antigravity and Pi in the same conversation.

## Install

Install and sign in to at least one [supported CLI](#supported-harnesses). Lazyagents uses the executable on your `PATH`. Codex, Claude Code and Pi also need Node.js 22.19+ and npm.

On macOS or Linux (glibc), install Lazyagents into `~/.local/bin` and make sure that directory is on your `PATH`.

```sh
curl -fsSL https://raw.githubusercontent.com/ulughbeck/lazyagents/main/install.sh | sh
```

## Create an agent

```sh
mkdir researcher
cd researcher
lazyagents init
```

Choose a harness, name the agent and describe its job. Setup generates editable instructions in `.agents/SOUL.md` and creates a launcher named after the agent. You can link it into `~/.local/bin` to start the agent from anywhere.

**Agents have full access by default.** Lazyagents automatically approves tool requests, including in pipes. Tools run as your user and can change files outside `workspace/`. To review requests, set `"permission_mode": "ask"` in `.agents/agent.json` before starting chat.

```sh
lazyagents chat
```

Running `init` again preserves memory, skills, sessions and MCP settings. It asks before replacing the configuration, instructions or launcher.

## Chat

Run these commands from the agent folder, or pass the same options to its launcher.

```sh
lazyagents chat                            # Start a new conversation
lazyagents chat -r                         # Pick a previous conversation
lazyagents chat -r "Q4 plan"               # Resume by name or ID
lazyagents chat -r "Q4 plan" --harness pi  # Continue in Pi
```

Type `/` to see Lazyagents commands. Use the arrow keys to select, Tab to complete and Enter to run. You can still type a harness command in full.

| Command | Action |
| --- | --- |
| `/model` | Choose a model, reasoning level, speed and other available settings |
| `/sessions [query]` | Search and switch conversations |
| `/harness [id]` | Continue with another harness, such as `/harness claude` |
| `/harness <id> --fresh` | Switch harnesses and start a new conversation |
| `/new` | Start a new conversation with the current settings |
| `/status` | Check the session ID, model, permissions, adapter, ACP version and usage |
| `/quit` | Exit chat (`/exit` also works) |

### Steering and cancellation

Send a follow-up while the agent works. If the harness supports steering, it receives the message immediately. Otherwise, Lazyagents queues it for the next turn after a successful reply.

Press **Esc** or **Ctrl+C** to stop a turn. Chat keeps partial output and returns unsent text and unconfirmed follow-ups to the editor. Finish or cancel the turn before switching harnesses.

### Attachments

Try `Compare @draft.md and @"final draft.md"`. Chat looks in `workspace/` first, then the agent folder. Missing files stay as text. Files outside the agent folder, runtime files and common credential files are blocked.

- UTF-8 text up to 512 KiB per file.
- PNG, JPEG, GIF, WebP or PDF up to 5 MiB each, depending on harness support.
- Up to 10 files and 10 MiB total per prompt.

Use `\@draft.md` to keep the mention as text, including the backslash. Check pasted prompts for `@path` mentions. The provider receives the file contents. The local prompt log keeps the original text and paths, and replies or tool events may contain file contents.

### Sessions and harness switching

Each conversation has one local ID, title and history. Each harness keeps its own native session and model settings. Lazyagents saves the first title a harness supplies. Use `/sessions Q4 budget` to match both words across titles, latest message previews, IDs and harness names. Use the ID if names overlap.

Resume opens the last active harness. Use `--harness` to override it for one chat. Switching with `/harness` also changes the default for future chats. Only one terminal can write to a conversation at a time.

Codex, Claude Code and Antigravity can retain old instructions on resume. When the role, base instructions or memory change, Lazyagents starts a fresh native session under the same conversation ID and sends a limited history with your next message. Older sessions without a saved instruction fingerprint also refresh once. Reattach any files the model still needs.

**Switching can send conversation text to another provider.** Lazyagents adds selected history to your next message or attachment. Returning to a harness usually sends only what it missed. Use `/harness pi --fresh` to skip the transfer. Fresh conversations still share the agent's memory and workspace.

History can include messages, file paths and brief activity summaries, including any secrets quoted in messages. It excludes raw tool output, reasoning, approvals and attachment contents. Chat flags partial transfers when context is tight. Restate important details and reattach files as needed.

## Agent files

```text
researcher                  Launcher for an agent named Researcher
workspace/                  Where the agent is instructed to work
.agents/
  SOUL.md                   Role and instructions
  MEMORY.md                 Notes shared across conversations
  agent.json                Settings, approvals and draft
  mcps.json                 Additional MCP servers
  skills/<name>/SKILL.md    Local skills
  runtime/                  Harness-specific state
  sessions/                 Conversation logs, titles and search index
```

For backups, keep both `sessions/` and `runtime/`. Native sessions can contain more detail than the shared history. Lazyagents rebuilds `sessions/index.json` from the JSONL logs. Keep `titles.json` to preserve names.

By default, Git ignores the agent's private files and lets you track skills. If you customized `.agents/.gitignore`, check that it excludes `MEMORY.md` and any credentials.

### Memory and skills

Edit `.agents/MEMORY.md` directly or ask the agent to remember, correct or remove a fact. Chat reports saved changes with `Memory updated.` Keep the file under 16 KiB. If it grows larger, chat warns and skips loading it.

**Every provider you use with this agent can receive its memory.** Lazyagents includes it in the instructions when starting, resuming or switching harnesses. Keep secrets out of it.

The built-in `lazyagents` MCP server gives the agent these tools automatically.

| Ask the agent | Tools |
| --- | --- |
| Remember that I prefer concise summaries. | `memory_read`, `memory_add`, `memory_edit` |
| Find our Q4 plan and summarize what we decided. | `session_search`, `session_read` |
| Which skill covers weekly reports? | `skill_list`, `skill_read` |
| Create a weekly digest skill, then add a review step. | `skill_create`, `skill_edit` |

History tools can share messages from other conversations with this agent. They omit raw tool output, reasoning and attachments. New and edited skills are available during a chat, even if the harness caches its skill menu.

<details>
<summary>Connect additional MCP servers</summary>

Add servers to `.agents/mcps.json`. The name `lazyagents` is reserved. Set `"enabled": false` to disable an entry.

```json
[
  {
    "name": "local-tools",
    "transport": "stdio",
    "command": "local-tools",
    "args": ["serve"],
    "env": { "MODE": "agent" }
  },
  {
    "name": "remote-tools",
    "transport": "http",
    "url": "https://example.com/mcp",
    "headers": { "Authorization": "Bearer token" }
  }
]
```

Transport support varies by harness. Pi requires native MCP support and rejects environment or header values starting with `!` or containing `${`.

To expose this agent's built-in tools to another client over stdio, run `lazyagents mcp --agent <folder>`. Only connect trusted clients because they control approvals.

</details>

## Configuration

Chat saves model and harness choices in `.agents/agent.json`. Use `/status` to check the active settings.

| Setting | Purpose |
| --- | --- |
| `harness` | Default CLI for new chats |
| `model`, `thinking`, `model_config` | Model, reasoning level, speed and other options |
| `permission_mode` | `full_access` (default) or `ask` for requests without a saved approval |
| `idle_timeout` | Seconds of inactivity before cancelling a turn (positive integer, default `300`) |
| `color` | Agent name color in the header |

Permanent approvals are specific to the agent and harness. The harness can enforce additional restrictions.

### Supported harnesses

Lazyagents reads your existing sign-in and provider settings at launch. All harnesses inherit exported environment variables.

| Harness | ID | CLI | Preferred ACP | Adapter | Version |
| --- | --- | --- | --- | --- | --- |
| Codex | `codex` | `codex` | v2 Preview | `@agentclientprotocol/codex-acp` | 2.16.1 |
| Claude Code | `claude` | `claude` 2.1.327+ | v2 Preview | `@agentclientprotocol/claude-agent-acp` | 0.118.0 |
| OpenCode | `opencode` | `opencode` | v1 | Built in | — |
| Antigravity | `antigravity` | `agy` 1.5.15+ | v1 | Built in | — |
| Pi | `pi` | `pi` | v1 | [`pi-acp`](https://github.com/svkozak/pi-acp) | 0.0.36 |

Lazyagents shares npm adapters across agents in `~/.lazyagents/adapters/<package>/<version>/`. For OpenCode and Antigravity, update the CLI directly.

Lazyagents prefers [ACP v2 Preview](https://agentclientprotocol.com/announcements/acp-v2-preview) with verified Codex and Claude adapters. Set `LAZYAGENTS_ACP_VERSION=2` to try v2 with other harnesses. If negotiation fails, chat retries with v1 before starting the session.

## Pipes

```sh
printf '%s\n' 'Summarize @report.md' | lazyagents chat
```

Chat writes replies to stdout and diagnostics to stderr. Pipes skip drafts, input history and interactive forms. Requests that need interactive approval are cancelled. An incomplete, cancelled or timed-out final turn returns a nonzero exit code.

## Troubleshooting

- **Missing or broken adapter** — Run `lazyagents repair` in the agent folder to reinstall the selected npm adapter. Interactive chat offers to install missing adapters. For pipes, run repair first. Close chats using the same cached release before repairing it.
- **Protocol errors** — Check `/status`. Try `LAZYAGENTS_ACP_VERSION=1 lazyagents chat` to force ACP v1.

## Development

```sh
cargo run -- --help
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo build --release --locked
```

To add a harness, implement `Harness` in `src/harness/<name>.rs`, declare the module and register it in `HARNESSES` in `src/harness.rs`. Shared launch, adapter and sign-in code lives in `src/runtime/`.
