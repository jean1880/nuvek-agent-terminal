# Configuration and options

## Command-line options

```text
agent-terminal [OPTIONS]
```

| Option | Meaning |
|---|---|
| `-r`, `--resume SESSION_ID` | Open a thread resuming that Claude or agy session, in the folder it was recorded in. |
| `-d`, `--dir DIR` | With `--resume`: resume in `DIR` instead of looking the folder up. |
| `-h`, `--help` | Show the options (`--help-all` adds GTK's own). |
| `--uninstall [--yes \| --keep-data]` | Remove Agent Terminal, asking whether to remove your configuration and data too. Must come first; see [Uninstalling](install.md#uninstalling). |
| `--chat-demo` | Open a window showing a scripted chat, with no agent running. |

To see the whole window with demo threads instead of yours (for screenshots), set
`AGENT_TERMINAL_DEMO_THREADS=1`. It keeps the threads in memory, starts no agent, and leaves
your real thread store alone.

Agent Terminal runs as a single instance. A second launch hands its request to the
window that is already open and exits, so `agent-terminal --resume <id>` opens the
thread in your existing window. A bad ID or folder is reported on the terminal you
ran it from, with exit status 2.

```bash
agent-terminal --resume 215bf7f7-88e4-4070-b41b-332500303534
agent-terminal --resume <id> --dir ~/git/some-project
```

### Environment variables

| Variable | Effect |
|---|---|
| `RUST_LOG` | Log level and filters (default `info`), e.g. `debug` or `agent_terminal::window=debug`. |
| `XDG_CONFIG_HOME` | Where `agent-terminal/config.json` lives (default `~/.config`). Point it at a scratch folder to run an isolated copy. |
| `XDG_STATE_HOME` | Where the thread store, hand-off briefs and approval rules live (default `~/.local/state`). |
| `XDG_CACHE_HOME` | Where the model catalogue is cached (default `~/.cache`). |
| `XDG_RUNTIME_DIR` | Private runtime files: diff temp files and the delegation socket. Set by your login session; without it delegation is unavailable. |
| `AGENT_TERMINAL_DEMO_THREADS` | Set to `1` for demo threads in place of yours (in memory, no agents run). |
| `AGENT_TERMINAL_DEMO_SCENE` | Opens a demo on one scene. With `--chat-demo`: `diff`, `workers`, `usage`, `queue`, `requests` or `requests-risky`. With `AGENT_TERMINAL_DEMO_THREADS=1`: `closing` (the closing screen). |
| `AGENT_TERMINAL_DEMO_CODEX_WORKERS` | With `--chat-demo`, `1` plays the Codex sub-agent script. |
| `AGENT_TERMINAL_DEMO_STRESS` | With `--chat-demo`, preloads that many transcript items (a long-thread stress test). |

The app sets these itself for the agent processes it starts. Never set them yourself:
the `AGENT_TERMINAL_DELEGATION_*` variables. The legacy
`AGENT_TERMINAL_APPROVAL_SOCKET` trigger is always removed from inherited environments.

The test runs have their own variables; see [`tests/qa/README.md`](../tests/qa/README.md#environment-variables)
and [`.env.example`](../.env.example).

## Keyboard shortcuts

| Keys | Action |
|---|---|
| `Ctrl+Shift+T` | New thread |
| `Ctrl+Shift+G` | New thread in a new worktree |
| `Ctrl+Shift+W` | Close the thread |
| `Ctrl+Shift+R` | Restart the thread's agent on the same conversation (☰ → Restart Agent) |
| `Ctrl+Shift+O` | New thread in a chosen folder |
| `Ctrl+Shift+E` | Resume an existing session |
| `Ctrl+Shift+S` | Take a checkpoint now |
| `Ctrl+Shift+L` | Schedule a prompt |
| `F9`, `Ctrl+Shift+B` | Show or hide the sidebar |
| `` Ctrl+` ``, `Ctrl+J` | Show or hide the terminal drawer |
| `Ctrl+Shift+D` | Show or hide the diff panel |
| `Ctrl+Alt+M` | In a diff panel file's diff, or a file change's diff in the thread: comment on the selected lines, or the caret's line |
| `Ctrl+Shift+F` | Search a terminal's scrollback |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | Copy / paste |
| `Ctrl+,` | Open Settings |
| `Ctrl+?` | Show keyboard shortcuts |
| `Ctrl+Tab`, `Ctrl+Page Down` | Next thread |
| `Ctrl+Shift+Tab`, `Ctrl+Page Up` | Previous thread |
| `Alt+1`…`Alt+8`, `Alt+9` | Go to thread N, or the last one |
| `Ctrl+Alt+1`…`Ctrl+Alt+9` | New terminal thread with the Nth profile, in the current folder |
| `Ctrl+Plus` / `Ctrl+Minus` / `Ctrl+0` | Chat and terminal text zoom in / out / reset (saved); `Ctrl+=` also zooms in |
| `Ctrl+click` | Open a link in a terminal |
| `Ctrl+Shift+A` | Open or close every sub-agent card in the thread |

These are caught before a terminal sees them, so a CLI never receives them.

While an approval is waiting in the focused thread:

| Keys | Answer |
|---|---|
| `Ctrl+Enter` | Allow |
| `Ctrl+Shift+Enter` | Allow for session |
| `Ctrl+Alt+Enter` | Always allow |
| `Ctrl+Backspace` | Deny (Stop turn where the card has no Deny) |
| `Ctrl+.` | Stop turn |

A key the card does not offer does its usual job, and a Codex permission request is never
allowed from the keyboard.

## Configuration

Everything in Settings is saved to `~/.config/agent-terminal/config.json`. A few things
can only be set there: profiles, status indicators and the cleared environment.

| File | What |
|---|---|
| `~/.config/agent-terminal/config.json` | Settings, profiles, indicators. Written atomically, `0600`. |
| `~/.local/state/agent-terminal/threads.db` | The thread store (SQLite). Every stored event is redacted. |
| `~/.local/state/agent-terminal/handoffs/` | Hand-off briefs: `0700` folder, `0600` files, pruned after 7 days. |
| `~/.local/state/agent-terminal/approval-rules.json` | Approval rules (session and always) for every agent. Written `0600`. |

A settings file that can't be parsed is copied aside (`config.json.invalid-…`) and
reported before defaults replace it. An edit that doesn't parse yet suspends saving
until it is fixed.

### Settings reference

| Key | Default | Meaning |
|---|---|---|
| `theme` | `"agent-terminal"` | `system`, `automatic`, `agent-terminal`, `dracula`, `nord`, `gruvbox-dark`, `solarized-dark`, `one-dark`, `monokai`, `agent-terminal-light`, `solarized-light`, `gruvbox-light`, `one-light` or `github-light`. See [Theme](reference.md#theme) |
| `theme_light` | `"agent-terminal-light"` | The light scheme `automatic` uses while the desktop prefers light |
| `theme_dark` | `"agent-terminal"` | The dark scheme `automatic` uses while the desktop prefers dark |
| `starting_directory` | `""` | Where new threads open (blank: your home folder) |
| `default_agent` | none | `claude`, `agy` or `codex` for new threads (none: the first one installed) |
| `profiles` | Claude, Agy, Codex | The CLIs on offer. See [Profiles](#profiles) |
| `default_profile` | none | The profile terminal threads run (none: the first one installed) |
| `checkpoints` | `true` | Snapshot each turn in a git repository |
| `worktree_root` | `""` | Where worktrees go (blank: a hidden folder beside the repository) |
| `default_merge_method` | `"merge"` | Starting method in the merge dialog: `merge`, `squash` or `rebase` |
| `schedules_enabled` | `true` | Run due scheduled and repeating prompts automatically |
| `notify_scheduled` | `true` | Show a notification when a scheduled prompt runs |
| `diff_tool` | none | The external diff tool for **Open in…** |
| `editor` | none | The editor for **Open in ‹editor›**: a name and an argv with `{file}` (required), `{line}`, `{column}` and `{dir}` (none: the system's default app) |
| `diffs_expanded` | `false` | Open a file-change card's diff as soon as the edit lands |
| `notify_on_bell` | `false` | Notify when a background thread finishes |
| `notify_on_quota` | `true` | Notify, with a hand-off button, when an agent runs out of quota |
| `announce_events` | `true` | Tell a screen reader when a turn finishes or fails, a thread asks for approval or a question, or an error arrives. See [Accessibility](reference.md#accessibility) |
| `reopen_last_thread` | `false` | Start with the threads open at the last close |
| `restore_session` | `false` | Reopen the last terminal threads, as fresh sessions |
| `skip_load_animation` | `false` | Show the window as soon as it is ready |
| `pattern_auto_approval` | `true` | Answer requests that match a saved approval rule without asking |
| `confirm_rule_modification` | `true` | Confirm, or loosen, a rule's pattern when choosing Always allow |
| `agent_lock` | `false` | Linux, experimental: start Claude threads in a system lock (needs bubblewrap). See [The system lock](features.md#the-system-lock) |
| `permission_sources` | `[]` | Extra `permissions.toml`-style files that import reads and export writes (absolute or `~/`) |
| `suggest_quick_replies` | `true` | Offer quick replies under a Codex or Antigravity reply that ends with a question |
| `check_updates_on_startup` | `true` | Ask GitHub for the latest release once, a few seconds after startup |
| `context_warning` | `75` | Percent of a thread's context used at which it offers to compact or continue in a new thread, once per crossing, and the gauge turns amber: `60`, `75` or `90`, or `0` for never. Any other value loads as `75` (the rest of the file is kept). See [The context gauge](reference.md#the-context-gauge) |
| `spend_warn_enabled` | `false` | Warn when real money spent nears or passes the amounts below. See [Spending warning](reference.md#spending-warning) |
| `spend_warn_daily` | none | Today's warning amount in US dollars (a positive number; anything else warns of nothing) |
| `spend_warn_monthly` | none | This month's warning amount in US dollars (metered turns only; Claude's extra usage is never counted) |
| `font`, `font_scale` | JetBrains Mono 11, `1.0` | Terminal font; the text scale of the whole app (threads, sidebar, Settings, dialogs and terminals), from `0.5` to `3.0` |
| `cursor_shape`, `cursor_blink` | `block`, `true` | Terminal cursor |
| `scrollback_lines` | `10000` | Terminal scrollback |
| `indicators` | `[]` | Header status lights. See [Status indicators](reference.md#status-indicators) |
| `turn_command` | none | A command run when a turn ends (`{id}`, `{dir}` are filled in) |
| `clear_env` | session markers | Variables removed from a spawned agent's environment (`*` matches a prefix) |
| `remote_hosts` | `[]` | Machines New Terminal Thread on Another Machine can open a terminal on, and New Thread on Another Machine can run Claude or Codex on (a thread on a machine no longer listed refuses to start), each `{"alias": "…", "label": "…"}`: the alias is what your own `ssh` is given (a `Host` from `~/.ssh/config`, a host name or `user@host`; letters, digits and `. _ @ : -`, not starting with `-`, at most 255 characters), the label is optional. An invalid or repeated entry is ignored. See [Remote machines](reference.md#remote-machines) |
| `saved_prompts` | `[]` (not written while empty) | Prompts listed after `/` in the composer, each `{"name": "…", "body": "…"}` with an optional `"folder"` (absolute or `~/`) that limits it to threads in that folder, and an optional `"id"`. An entry that breaks a rule is kept but not listed. Edited in Settings → General → Saved Prompts. See [Saved prompts](reference.md#saved-prompts) |
| `local_defaults` | see below | The Local agent's instruction files, request budget and MCP server definitions. See [Local instructions and tools](#local-instructions-and-tools) |

### Profiles

Profiles define how each CLI is run: the chat agents (Settings → Agents edits these)
and anything you want as a terminal thread. Adding a CLI is a config edit, not a
rebuild:

```jsonc
{
  "profiles": [
    { "name": "Claude",  "command": "claude" },
    { "name": "Codex",   "command": "codex", "args": ["--full-auto"] },
    // Root a profile in a specific project, with its own environment.
    { "name": "Infra",   "command": "claude",
      "dir": "~/git/infra",
      "env_file": "~/.config/agent-terminal/infra.env" }
  ],
  "default_profile": "Claude"   // omit, or null, to use the first one installed
}
```

`env_file` is sourced in a subshell and its *exported environment* merged into the
session. Nothing it prints reaches the terminal, because output before `exec` breaks the
CLI's terminal handshake. Settings → Agents also sets each agent's extra arguments,
environment file, default model, mode and effort, and whether it is enabled.
`available_for_delegation` defaults to `false`; the corresponding Settings switch
opts a profile in as a parent and child target. Route support remains a separate check.

By default, delegated Claude workers inherit the root's stdio, HTTP and SSE MCP servers from
`~/.claude.json` (or `$CLAUDE_CONFIG_DIR/.claude.json` when the profile's environment file sets
`CLAUDE_CONFIG_DIR`) — both top-level `mcpServers` and the per-project entry for the repository
root or worker folder — and user-approved servers from `.mcp.json` at the repository root.
Servers in `.mcp.json` are included only when approved for that project in `~/.claude.json`
(`enabledMcpjsonServers` or `enableAllProjectMcpServers: true`) and not listed in
`disabledMcpjsonServers`; a `.mcp.json` inside a worker's own worktree is never read. Server
names must use ASCII letters, digits, `-` or `_` (no `__`), any server named `agent_terminal`
is skipped, and the delegation bridge token goes only to `agent_terminal`.
Writing workers treat inherited MCP servers like operator-trusted grants. A plan worker gets
them only when its parent declared `network`, and always asks before running their tools; a
parent that declares `capabilities` without `network` withholds them from any worker. Turn **Share my MCP servers with delegated workers** off in Settings →
Agents → Claude Code (`"share_mcp_with_workers": false`) to give delegated Claude workers only
`agent_terminal` (plus any explicit `child_mcp_servers`).

An inherited server, Claude's or Codex's, never starts in the worker's own worktree: one that
names no working folder (or a relative one) starts in the conversation's folder.

A delegated Claude worker waits at most five seconds for each MCP server to connect, then starts
without it; a notice in the worker's thread names the servers it started without. Set
`MCP_TIMEOUT` (milliseconds) in the profile's environment file to change that wait. A worker that
is not ready after 60 seconds is stopped.

Delegated Codex workers load no project `.codex/` configuration (no project model, effort, MCP
servers, hooks, exec rules or sandbox settings), even in a repository you trust. They are still
told the repository's `AGENTS.md` files (and your `project_doc_fallback_filenames`) as they are
in the conversation's folder, not the worker's worktree, unless your own Codex configuration
marks the project untrusted.

Delegated Codex workers inherit too, by default, from your own Codex configuration: the
`[mcp_servers]` of `$CODEX_HOME/config.toml` (`~/.codex/config.toml`). A project's
`.codex/config.toml` adds nothing, and a server of yours that the worker's folder also
configures there is left out, with a notice, because Codex would merge the two. The same name
rules apply, and `codex_apps` stays off. Every inherited tool call reaches the worker's gate,
even a tool your file pre-approves (`approval_mode = "approve"`): a writing worker's calls can
be matched by your rules, and a plan worker's always ask you. A worker gets inherited servers
only with network access: not when its parent declared `capabilities` without `network`, and a
plan worker only when `network` was declared. One limit: Codex lists and
reads an MCP server's *resources* without asking, so writing workers, and plan workers with
`network` declared, can read them unasked. Turn the same switch off under Settings → Agents → Codex
(`"share_mcp_with_workers": false` on the Codex profile) to give delegated Codex workers only
`agent_terminal`.

A Claude profile may also carry an optional `child_mcp_servers` list to grant delegated
Claude children access to explicit stdio MCP servers and an exact allowlist of tool names
(default empty):

```jsonc
"child_mcp_servers": [
  {
    "name": "discussion",
    "command": "/usr/local/bin/example-mcp",
    "args": ["--stdio"],
    "tools": ["list_topics", "post_message"]
  }
]
```

Each entry is validated before launch (`agent_terminal` is reserved; duplicate server or
tool names, wildcards, empty tool lists and out-of-bounds definitions are refused). Tools
listed here are operator-trusted and may have external side effects even in plan mode; when
a parent restricts a child's `capabilities`, calling them requires `network`. Host
authority enforces the exact tool allowlist on every call, regardless of what the server
advertises, and never grants shell, file edit, delegation or unrelated MCP access. This
setting affects delegated Claude children only (never roots, Codex, Antigravity or Local).

Use an absolute executable path. The server starts in the conversation's folder, never in the
worker's worktree. Arguments are trusted launch configuration: use absolute
paths for scripts and configuration files, outside any workspace the child can edit.
Servers inherit the child's ordinary environment; there is no per-server `env` field,
and the delegation bridge token is supplied only to `agent_terminal`. A server requiring
additional authentication should load it through its existing trusted launcher or config.
Changes take effect when a new child process generation starts; existing processes retain
their validated snapshot.

### Local model servers (the Local agent)

The **Local** agent runs a model on your own server, with no vendor CLI involved: Agent
Terminal runs the agent itself. In Settings → Agents → **Local Model Servers**, press **+**
to add a server; add as many as you like. Each server has:

- a **Name**, shown under New Thread With (one entry per server that answers);
- a **Server Type**: Ollama, LM Studio, vLLM, llama.cpp server, SGLang, LocalAI, Jan,
  text-generation-webui, LiteLLM, or Other (OpenAI-compatible). The type only sets the
  default address; every server is reached through its OpenAI-compatible API;
- a **Server URL** (blank: the type's default on this machine, such as
  `http://localhost:11434` for Ollama or `http://localhost:8000` for vLLM; Other needs one);
- an optional **API Key Variable** and **Environment File**, as for the other agents;
- **Models on the Server**, what the server listed at its last scan, with **Scan Now**.
  Embedding models are left out: they cannot hold a conversation;
- a **Default Model** from that list, and a **Default Mode**;
- **Free to Run** (`free_to_run` in the profile): the model costs nothing per token, so
  other agents should prefer it when it fits a task. Unset, it follows the type: on for
  Ollama, LM Studio and the other servers you run yourself, off for LiteLLM (a gateway
  may reach a paid model) and Other. A profile of a vendor's own agent is always metered.
  Delegation reports it as the profile's `cost`, with usage `ok` and load 0 (unless the
  server has a headroom probe, below);
- an optional **Headroom Probe** and **Low Below** (`headroom_probe` in the profile): a
  command that prints one number, such as the free memory of the GPU the server runs on,
  and the reading under which the server counts as busy. While the probe reads under
  **Low Below**, delegation reports the server's headroom as `low` (load 1), so other agents
  hand work elsewhere; at or over it, `ok` (load 0). A probe that is missing, fails, runs past
  its time limit, prints anything but one number, or was last read over 20 minutes ago reports
  `unknown`, never `ok`. The probe runs when the app reads the agents' usage (at most every
  10 minutes, after a settings change, and when a parent asks for capabilities with
  `refresh`), off the main thread. It is run directly, never through a shell: the command's
  words are split on spaces (put a command whose arguments hold spaces in a small script), and
  it gets only `PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`, `TMPDIR` and `XDG_RUNTIME_DIR` from
  the app's environment. `SSH_AUTH_SOCK` is not passed, so a probe that needs an SSH agent
  (say, one reading another machine over `ssh`) gets no reading and reports `unknown`; use a
  key it can read without an agent. It runs in a process group of its own: at its time limit
  (`timeout_s` in the profile, 5 seconds by default, 1 to 30), and once it exits, the whole
  group is ended, so nothing it starts outlives it. Output past 4 KiB ends it with no reading.
  Both fields are needed: until both are valid, nothing is saved. For example:

  ```json
  "headroom_probe": {
    "argv": ["/usr/local/bin/free-gpu-mib"],
    "low_below": 4096,
    "timeout_s": 5
  }
  ```
- **Available to Other Agents** (`available_for_delegation` on the server's own profile,
  off for a new server): the opt-in for this server alone, as **Available for delegation**
  is for Claude, Codex and Antigravity. The master switch under Cross-agent delegation
  counts each server on its own.

A server is ready when it lists at least one chat model. Its threads pick from its own
models, and keep the server they were opened on. The agent works in the thread's folder with
six tools (read a file, list a folder, search, write a file, edit a file, run a command).
Writes and commands follow the mode: Plan only reads, Ask asks before each, Accept edits
asks before commands, before writing outside the folder and before writing a sensitive file
(the same list as for reads, below). A mode picked while the agent works applies to its next
step. A file is written whole or not at all, keeping its permissions. Reads run unasked inside the
folder; in every mode, Plan included, the agent asks before reading outside it, reading a
sensitive file (git, hook, editor and agent configuration, instruction files, a file with a
second hard link and, when the folder is your home or above it, your home's dotfiles) or
searching all of your home. A search never reads those files, even once approved, and says
how many it left out: the agent has to name one to read it, and that asks. Its conversation is kept under
`~/.local/state/agent-terminal/local`, so a thread resumes where it was.

Use a model that supports tool calling (Qwen 3 and later, Llama 3.1 and later, Mistral, and
others). Some servers only call tools when started for it: vLLM needs
`--enable-auto-tool-choice --tool-call-parser <parser>`, SGLang `--tool-call-parser <parser>`,
and llama.cpp its Jinja templates (`--jinja`). A model that cannot use tools still answers,
without reading or changing anything, and the thread says so.

The Local agent cannot take part in cross-agent delegation.

### Local instructions and tools

Settings → Agents → **Local Instructions and Tools** gives the Local agent your instruction
files and MCP tools. Every setting applies when committed; widening applies at the next
turn, while disabling or restricting stops the affected Local sessions and expires their
approvals. The settings are app-wide (`local_defaults`); each Local server profile selects
its MCP servers and may override the instruction settings or the budget (`local`):

```jsonc
{
  "local_defaults": {
    "instructions": {
      "global_files": ["~/.codex/AGENTS.md"],   // after the native file, before project files
      "discover_ancestors": true,
      "claude_fallback": false,
      "max_file_bytes": 32768,
      "max_total_bytes": 131072
    },
    "budget": {
      "context_tokens": 32768,                  // estimates: the model's tokenizer is unknown
      "response_tokens": 4096,
      "safety_tokens": 4096,
      "static_context_bytes": 49152
    },
    "mcp_servers": [
      {
        "id": "files", "label": "Files", "enabled": true, "required": false,
        "command": "/path/to/mcp-server-filesystem", "args": ["."],  // passed exactly
        "cwd": "$WORKSPACE",                                           // the thread's folder
        "env": { "SERVICE_TOKEN": { "from_env": "SERVICE_TOKEN" }, "MODE": "quiet" },
        "tools": [
          { "name": "read_text_file", "read_only": true,  "approval": "inherit" },
          { "name": "write_file",     "read_only": false, "approval": "ask" }
        ],
        "approval": "allow",
        "startup_timeout_secs": 15, "call_timeout_secs": 60
      }
    ]
  },
  "profiles": [
    { "name": "Workstation", "driver": "local", "command": "agent-terminal",
      "local": { "mcp_server_ids": ["files"] } }
  ]
}
```

**Instructions.** Each turn reads, in order: `$XDG_CONFIG_HOME/agent-terminal/AGENTS.md`
(`~/.config/agent-terminal/AGENTS.md`) when present; the **Additional Global Files** in their
order (absolute, `~/` or `$XDG_CONFIG_HOME/` paths, with quick-add buttons for
`~/.codex/AGENTS.md` and `~/.claude/CLAUDE.md`); then, with **Discover Ancestor
Instructions** on, every folder from `/` down to the thread's folder, taking
`AGENTS.override.md`, otherwise `AGENTS.md`, otherwise `CLAUDE.md` when **Use CLAUDE.md as a
Fallback** is on. Folders below the thread's are not discovered. A missing standard file is
normal; a configured file that is missing, unreadable, not UTF-8 or over the **Instruction
File Cap** blocks the turn and says so, as does a total over the **Total Instruction Cap** or
the **Static Context Cap**: nothing is cut short. Instructions shape the agent's work; none
can change the mode gate, the approvals, the environment or the server definitions.
**Instruction Preview** lists what a folder would load (paths, order and estimated cost,
never the text).

**Budget.** Every request is planned as a whole: the policy and instructions, the tool
schemas, the newest whole exchanges that fit, and the response reserve. **Context Tokens**
less the **Response Reserve** and **Safety Margin** is the input allowance; the **Static
Context Cap** bounds the instructions and schemas in bytes. Built-in tools fit first, then
MCP tools in their priority order (the profile's server order, then each server's tool
order); a whole tool that does not fit is left out, and the thread says which. A request whose current
exchange alone does not fit stops before it is sent; a batch of tool calls runs only when
there is room for every result. The thread header's context gauge measures each request
against **Context Tokens**, as an estimate ("~N% left"), so a Local thread is offered a
compaction before it runs out of budget too.

**MCP servers.** A definition is an executable with an argument list (run directly, no shell
expansion, and no `$WORKSPACE` substitution: a relative path is resolved by the server in
its working folder), a working folder (`$WORKSPACE`, `$WORKSPACE/sub`, a relative path
under the thread's folder, or an absolute one), environment variables
(a literal, or `{ "from_env": "NAME" }` to copy a variable from the profile's environment;
credentials are references, never values, and the app shows names only), timeouts (startup
1–300 s, calls 1–600 s), an exact **Allowed Tools** list in priority order and an approval
policy. Each server is a local child process on pipes, started at a turn for the profiles
that select it, never by opening Settings. **Discover tools** is the one Settings action
that starts a server: it lists the tool names the server advertises, for a profile's
environment and a folder, and stops it again; discovery allowlists and approves nothing.
Every allowed tool has two separate declarations you make: **Declared Read-only** makes it
eligible in Plan, and its **Approval Policy** (`inherit`, `ask`, `allow`, `deny`) narrows the
server's (`ask`, `allow`, `deny`); `deny` always wins, and a tool can never be more
permissive than its server. The server's own annotations grant neither. **Enabled** is the
ceiling for a thread's MCP panel toggle: a definition disabled here cannot be enabled for a
session. **Required for Turns** blocks a turn when that server fails to start; otherwise a
failed server is reported and the rest keep working.

In a Local thread the mode decides first: Plan runs only read-only tools, Ask and Accept
edits ask for any tool unless its policy is `allow`, and dangerous permissive mode skips the
prompt (a disabled, unselected, unlisted or unadvertised tool, or invalid arguments, is
refused in every mode). An approval card shows the server, the tool's real name and exactly
the arguments that will run, with secret values masked. **Allow for session** and **Always
allow** cover that tool's arguments for the server's definition and the tool's schema as they
are now; a changed definition or schema asks again. The thread's MCP panel shows each
server's state, the tools left out of the budget and the effective budget, and offers
Reconnect and a session-only toggle. Stop ends every server of the session; the next prompt
starts them fresh.

**Codex import.** **Codex Configuration to Import** reads a `config.toml` you choose
(`~/.codex/config.toml` by default, read once, never rereading it at launch): **Preview
import** lists each stdio `mcp_servers` entry with its executable name, exact tools
(`enabled_tools` less `disabled_tools`) and environment variable names, then **Import
selected** adds the definitions you tick. An entry with no `cwd` runs in the thread's folder
(`$WORKSPACE`), as Codex runs it in its session's. Timeouts are read as Codex reads them
(`startup_timeout_sec` and `tool_timeout_sec` in whole or fractional seconds, or
`startup_timeout_ms` in milliseconds when `startup_timeout_sec` is absent) and rounded up to
whole seconds. An entry without an explicit allowlist arrives
disabled and unreviewed; none arrives read-only or approved. Entries with another transport,
interpolation, shell or package-runner indirection (`sh -c`, `npx --call`), source files,
literal credentials or `agent-terminal` itself are reported, not imported; a credential
must be mapped to a variable name before its entry can be imported.

### Model tags

Delegation tells a parent what each model is good for: a tier (`fast`, `standard` or
`deep`), tags from a vocabulary, and a one-line best-for note. They come from three layers,
the first that matches a model winning:

1. **Your own file**, `model-tags.user.json` beside `config.json` (`user_model_tags_path`
   in the config moves it). Only Agent Terminal writes it, through Settings → Agents →
   **Model Tags** or `agent-terminal tags`, so a tool that regenerates the shared file never
   loses your changes. Its entries name one model exactly, and may be for one profile only
   (`"profile": "<profile id>"`), so the same model on a large and a small card is tagged
   per server; an entry for a profile beats one for every profile.
2. **The shared file**, `model-tags.json` (`model_tags_path`), written by you or another
   tool and only read here.
3. **The built-in tags** for each vendor's model families. No local model is tagged built in.

Both files use the same v1 format: `{"version": 1, "vocabulary": {...}, "models": [{"match":
"<id or pattern>", "driver": "local", "profile": "<id>", "tier": "fast", "tags": ["code"],
"best_for": "..."}]}`. `driver` is `claude`, `agy`, `codex` or `local`; omit it to match any.
A tag must be in the vocabulary, which your file may extend. Unknown fields are ignored.

```text
agent-terminal tags list [--json]
agent-terminal tags show  <model> [--driver D] [--profile P] [--json]
agent-terminal tags set   <model> [--driver D] [--profile P] [--tier T] [--tags a,b] [--best-for TEXT]
agent-terminal tags unset <model> [--driver D] [--profile P]
```

`--profile` takes a profile id or name and implies its driver. `set` changes only the
fields given (a new entry starts from the tags the model has now) and prints the result;
it exits non-zero with a message on an unknown tag or tier. `unset` removes your entry.
Only your file is written. No agent tool changes tags, but any process with your shell
access can run this command or edit the file.

### Claude and Codex on a model server

Claude and Codex can run on a model server instead of their vendor's: Ollama (0.14 or
later), LM Studio (0.4.1 or later) or a LiteLLM gateway. In Settings → Agents, pick the
server under **Model Provider**, give its **Server URL** (blank: the server's default on
this machine, `http://localhost:11434`, `:1234` or `:4000`), then pick a **Default Model**
from the server's list. A profile can also set it in `config.json`, so one agent can have a
cloud profile and a local one:

```jsonc
{ "name": "Claude (Ollama)", "command": "claude", "driver": "claude",
  "default_model": "qwen3-coder",
  "provider": { "kind": "ollama", "base_url": "http://192.168.1.20:11434" } }
```

`kind` is `ollama`, `lm_studio` or `litellm`. A server that needs a key gets it from an
environment variable: set `api_key_env` (Settings: **API Key Variable**) to the variable's
name, defined in the profile's environment file or your session. The key itself is never
written to the settings. If the address is invalid, or the key variable is not set, the
thread refuses to start: it never falls back to the vendor's models.

A terminal tab of such a profile runs on the server too. Its shell reads your shell's startup
files (`.zshrc`, `.bashrc`) before the CLI starts, so the vendor's variables they export are
removed again just before the CLI starts, and the server's set. That takes a POSIX shell as
`$SHELL` (sh, bash, zsh, dash, ksh): with fish or csh the tab refuses to start, and a chat
thread still runs on the server. Such a tab also refuses to start when the profile's
environment file cannot be read, rather than start without it.

The model list is the one request the app makes to the server itself (`GET <url>/v1/models`).
Claude reaches the server's Anthropic-compatible API at the URL's root; Codex reaches its
OpenAI-compatible Responses API at `<url>/v1`. Antigravity only runs Google's models.

Each profile's threads pick from its own server's list: a cloud profile and a local one of
the same agent each show their own models, and so do two profiles on one server whose
environment files hold different keys, and a model is only ever called retired against
the list of the server it runs on. A profile with no **Default Model** starts on the first
model its server lists that is not an embedding model; it never takes the CLI's own default
(such as `opus` in `~/.claude/settings.json`), which the server would not have.

Claude Code also picks models on its own: its `opus`, `sonnet`, `haiku` and `fable`
aliases (background tasks use `haiku`), its subagents and auto mode. On a model server all
of these name the thread's model (`ANTHROPIC_DEFAULT_*_MODEL`, `CLAUDE_CODE_SUBAGENT_MODEL`
and the rest are set for it, and follow a model change), so nothing is sent for a model the
server does not have. Values for them in your own environment are replaced, and so are
those of an `env` block in Claude's own settings files, which Claude Code applies over its
environment: it is started with a `--settings` overlay that sets the server's address and
these models, and blanks every other credential and routing variable Claude Code reads
(`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_CUSTOM_HEADERS`, `ANTHROPIC_PROFILE`,
the federation variables, `CLAUDE_CODE_OAUTH_TOKEN` and the token file descriptors, and the
Bedrock, Vertex, Foundry and gateway switches). The credential Claude sends is always the
profile's key, or the server's placeholder without one, and an `apiKeyHelper` or token of
your own settings files is not used on a server. The key is never in Claude's environment,
which everything Claude starts (its shell commands, hooks, MCP servers) would inherit: each
agent process, and each terminal tab, gets a key file of its own, readable only by you, in
`$XDG_RUNTIME_DIR/agent-terminal/provider-keys`, which the overlay's `apiKeyHelper` reads.
The file is removed when that process exits, and any left by a crash at the next start;
without a runtime directory (`XDG_RUNTIME_DIR` unset) such a profile does not start. The
variable you named for the key is not passed on to Claude either. This keeps the key out of
environment listings and away from other users; Claude's own tools run as you and can still
read the file. The overlay also blanks
`BASH_ENV` and `ENV`, so a settings file cannot run code in the shell the helper runs in
(nor in Claude's own shell commands). Claude Code reads only the last `--settings`, so one in
the profile's own arguments is merged into the overlay: its keys stay, its `env` variables
too, and the overlay's win where both set one (its own credential and helper included). It
must be inline JSON (`--settings '{"theme":"dark"}'`): a file path, or a value that is not a
JSON object, refuses the start with the reason. A managed settings file still
sits above the overlay. Changing the
model of a thread on a server restarts Claude on the new model, resuming the same
conversation (Claude Code cannot switch to a model id it does not know in place). Ollama
answers Claude's token-count requests with 404 (it has no `/v1/messages/count_tokens`);
Claude carries on without them.

Claude Code assumes a 200K-token context window for a model id it does not know, and
compacts only near that. Give the server a context window a coding agent can work in (64K
or more: `OLLAMA_CONTEXT_LENGTH` for Ollama, the model's context length in LM Studio), and,
if it is under 200K, set `CLAUDE_CODE_AUTO_COMPACT_WINDOW` to it in the profile's
environment file (100K at least) so Claude compacts before the server cuts it off.

## Antigravity runs in dangerous permissive mode only

Headless agy has no working way to ask you before it acts, so Agent Terminal always runs
it with `--dangerously-skip-permissions`: it runs commands and edits files without
asking. Its threads say so, and the mode picker is locked on **Dangerous permissive
(forced)**; the mode you pick is kept, but does not change what agy may do. Delegated agy
sub-agents run the same way, and their declared limits are not enforced. No approval
hook needs installing.
