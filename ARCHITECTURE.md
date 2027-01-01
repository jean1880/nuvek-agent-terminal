# Architecture

This document describes how Agent Terminal is put together: what it is, the parts it is made
of, how a message travels through them, and the rules that hold the design in place. It is
written for someone who is new to the code and wants to know where things live before they
change anything.

It stays at the level of structure. Function-level detail lives in the code's own doc comments,
and the full list of rules that contributors must keep is in [AGENTS.md](AGENTS.md). Where this
document and the code disagree, the code is right and this document should be fixed.

**Contents**

1. [What the product is](#1-what-the-product-is)
2. [System context](#2-system-context)
3. [Built with](#3-built-with)
4. [One binary, several processes](#4-one-binary-several-processes)
5. [The layers](#5-the-layers)
6. [Code map](#6-code-map)
7. [How content flows](#7-how-content-flows)
8. [Cross-cutting concerns](#8-cross-cutting-concerns)
9. [Architectural invariants](#9-architectural-invariants)
10. [Data on disk](#10-data-on-disk)
11. [Build, test and release](#11-build-test-and-release)
12. [Glossary](#12-glossary)

---

## 1. What the product is

Agent Terminal is a native Linux desktop app for working with AI coding agents. It does not
contain a model or talk to a model vendor's API itself. Instead it **drives the vendors' own
command-line tools** (Claude Code, Antigravity `agy`, OpenAI Codex) as child processes, and
reads their structured output. It also has its own **Local agent**, which talks to a model
server the user runs (Ollama, LM Studio, LiteLLM).

What the app adds on top of the CLIs:

- **Chat threads** with one transcript format for every agent, so a thread can move from one
  agent to another mid-conversation.
- **One approval model**: commands and edits the agent wants to make are shown as cards, and
  the user's rules apply to every agent.
- **A git safety net**: each turn is checkpointed into hidden refs, so its changes can be
  diffed and undone without touching the user's branch, index or stash.
- **Delegation**: an agent can start other agents as sub-agents, supervised by the app.
- **A terminal** (VTE) beside every thread, and terminal pages for any other CLI.

The quality goals, in the order they win when they conflict:

1. **The user's data and repositories are safe.** Secrets are redacted before anything is
   stored or handed to another agent; git operations never rewrite the user's state unasked.
2. **The user stays in control.** Nothing outward-facing happens without a visible action.
3. **The window never freezes.** Anything slow runs off the GTK main thread.
4. **Accessible and native.** GTK4/libadwaita, keyboard-reachable, screen-reader aware.
5. **Standalone.** One binary, no runtime services, no network listeners.

---

## 2. System context

The app sits between the user and a set of external programs it does not own. The diagram is
the C4 "context" level: the system as one box, and everything it talks to.

```mermaid
flowchart LR
    user([User])
    app[Agent Terminal<br/>GTK4 desktop app]

    subgraph cli[Agent CLIs, installed by the user]
        claude[claude]
        agy[agy]
        codex[codex]
    end

    servers[(Model servers<br/>Ollama / LM Studio / LiteLLM)]
    repo[(Git repositories<br/>the user's projects)]
    ssh[ssh<br/>remote machines]
    gh[GitHub<br/>update check, PR links]
    fs[(XDG folders<br/>config, state, data)]

    user <--> app
    app <-- stdin/stdout JSON --> cli
    app -- HTTP, Local agent only --> servers
    app -- git CLI --> repo
    app -- user's own ssh --> ssh
    app -. one GET, optional .-> gh
    app <--> fs
```

| Neighbour | How the app reaches it | What crosses the boundary |
|---|---|---|
| Agent CLIs | Child processes over pipes | Claude and agy: `stream-json` lines. Codex: JSON-RPC over `codex app-server`. |
| Model servers | HTTP from the Local agent runner | `/v1/models`, `/v1/chat/completions` at the address the user configured |
| Git | The `git` binary, never a library | Checkpoint refs, diffs, worktrees, user-confirmed commits and merges |
| Remote machines | The user's `ssh`, as an argv | Terminal pages and remote chat threads; forwarding disabled |
| GitHub | One HTTPS GET; browser hand-off | The latest release tag; compare URLs opened in the browser |
| File system | XDG base directories | Config (TOML), the thread store (SQLite), image blobs |

The app **exposes no ports**. Every outbound connection is listed in AGENTS.md under
"Localhost bound", and adding a new one is a design decision, not an implementation detail.

---

## 3. Built with

| Concern | Technology | Notes |
|---|---|---|
| Language | Rust 2021, MSRV 1.92 | `rust-toolchain.toml` pins the toolchain |
| UI toolkit | GTK 4.10+ (`gtk4` 0.11), libadwaita 1.5+ (`libadwaita` 0.9) | Version features in `Cargo.toml` set the minimum system libraries |
| Terminal | VTE 0.72+ (`vte4`) | Optional `terminal` feature, on by default |
| Code and composer editing | GtkSourceView 5.12+ (`sourceview5`) | |
| Markdown | `pulldown-cmark` | Assistant replies, rendered to GTK widgets |
| Storage | SQLite via `rusqlite` (bundled) | One store file, written by one writer thread; FTS5 for search |
| Serialisation | `serde`, `serde_json`, `toml` | Config is TOML; events and agent wire formats are JSON |
| MCP | `rmcp` (pinned) on `tokio` | Only in the headless helper roles, never in the GUI process |
| HTTP | `ureq` with `rustls` | Update check and model-server requests; no proxy, no redirects |
| Images | `image` (PNG, JPEG, WebP, GIF) | Decode under fixed limits, then re-encode |
| JSON Schema | `jsonschema` | Local agent's MCP tool arguments |
| Logging | `tracing`, `tracing-subscriber`, `tracing-journald` | systemd journal, identifier `agent-terminal` |
| Assets | `glib-build-tools` | Icons compiled into a GResource at build time |
| Packaging | `cargo-deb`, `cargo-generate-rpm`, `makepkg` | `.deb`, `.rpm`, Arch package |

`glib`, `gio` and `gdk4` are reached through `gtk4`'s re-exports and are deliberately not direct
dependencies.

---

## 4. One binary, several processes

The project ships **one executable**, `agent-terminal`. `src/main.rs` looks at its first
argument and decides which role to play. Most roles are short-lived helpers that the GUI starts
for itself; they skip GTK setup entirely.

```mermaid
flowchart TB
    gui["agent-terminal<br/><b>GUI process</b><br/>GTK main loop, windows,<br/>sessions, supervisor"]
    runner["agent-terminal --local-agent<br/><b>Local agent runner</b>"]
    bridge["agent-terminal --cross-agent-mcp<br/><b>Delegation MCP bridge</b>"]
    guardian["agent-terminal --local-mcp-guardian<br/><b>MCP server guardian</b>"]
    vendor["claude / agy / codex<br/><b>vendor CLI</b>"]
    mcp["user's MCP server"]
    model[(model server)]

    gui -- pipes: Command / Envelope JSON --> runner
    gui -- pipes: vendor protocol --> vendor
    vendor -- stdio MCP --> bridge
    bridge -- local socket --> gui
    runner -- delegation client, local socket --> gui
    runner -- HTTP --> model
    runner --> guardian --> mcp
```

| Role | Entry | Purpose |
|---|---|---|
| GUI (no flag) | `adw::Application` in `main.rs` | The app. Single-instance per desktop session: a second launch forwards `--resume`/`--dir` over D-Bus and exits. |
| `--local-agent` | `agent_kit::local_agent::main` | Runs a Local agent thread: model requests, tools, the approval gate. Spoken to with the same canonical JSON the app uses internally. |
| `--cross-agent-mcp` | `src/cross_agent_mcp.rs` | A stdio MCP server a vendor CLI loads, exposing the `cross_agent_*` tools. It holds no authority: it forwards each call to the GUI's supervisor over a local socket. |
| `--local-mcp-guardian` | `agent_kit::mcp_guardian` | Owns one user MCP server's process group for the Local agent and kills it when the runner dies. |
| `--approval-hook` | `src/approval_hook.rs` | agy's pre-tool hook client. Kept and tested; not used by default, since agy runs in permissive mode (see AGENTS.md). |
| `--uninstall`, `tags` | `uninstall.rs`, `tags_cli.rs` | Terminal commands; no window. |
| `--chat-demo`, `--loading-demo` | hidden | Scripted views for screenshots and review. |

---

## 5. The layers

The source is a Cargo workspace with three layers. Dependencies only point downward.

```mermaid
flowchart TB
    app["<b>agent-terminal</b> (src/)<br/>GTK app: windows, views, sessions, supervisor,<br/>process transport, config"]
    kit["<b>agent-kit</b> (crates/agent-kit)<br/>Blocking I/O without GTK: git, SQLite store,<br/>diffs, worktrees, hand-offs, Local agent runner"]
    core["<b>agent-core</b> (crates/agent-core)<br/>Pure logic: events, adapters, redaction,<br/>policies, parsers. No GTK, no I/O"]

    app --> kit --> core
    app --> core
```

| Layer | May do | May not do | Why |
|---|---|---|---|
| `agent-core` | Parse, decide, format, redact | Touch processes, files, the network or GTK | Everything here is unit-testable and fuzzable with no environment |
| `agent-kit` | Run `git`, open SQLite, read and write files, start processes with a timeout | Depend on GTK or the app's config | Real-git tests in temp repos, no display needed |
| app (`src/`) | Build widgets, own the main loop, wire everything together | Block the main thread | The window must always repaint |

A good test of where new code goes: if it needs neither GTK nor I/O, it belongs in
`agent-core`. If it needs I/O but not GTK, `agent-kit`. Only widget and lifecycle code stays in
the app. A crate never depends on the app.

---

## 6. Code map

This answers "where is the code that does X?". It names the stable modules only; each module's
own doc comment has the detail.

### `crates/agent-core`: the pure core

| Module | What it holds |
|---|---|
| `event` | **The canonical event stream.** `Event` (session started, turn started and completed, item started, content delta and snapshot, item completed, approvals, …) wrapped in an `Envelope`. Every agent's output is translated into this one vocabulary. |
| `adapter` | **The adapter contract.** A sans-I/O `Adapter` trait: build the argv, encode a `Command` into bytes to write, `feed` one stdout line and get envelopes back. Never panics on bad input. |
| `claude`, `codex`, `agy`, `local_agent` | One adapter per agent, plus each one's wire-format readers. |
| `caps` | Per-agent capability matrix (what each agent supports). |
| `redact` | Secret masking. Applied to everything stored, injected or handed off. |
| `delegation` | Sub-agent policy: authority, capabilities, scopes, wake-ups. |
| `provider`, `local_context`, `local_mcp`, `sensitive` | Model-server launch rules; the Local agent's prompt budget, MCP gate and sensitive-file list. |
| `remote` | `ssh` argv building, host validation, POSIX quoting for remote threads. |
| `spend`, `quota`, `limit_wait`, `context_meter` | Cost and usage accounting; waiting out a usage limit; the context gauge. |
| `search_query`, `thread_tag`, `saved_prompts`, `schedule` | Sidebar search grammar, tags, saved prompts, scheduled prompts. |
| `review`, `commit_message`, `git_command`, `compare`, `fork_compare`, `export` | Diff review messages, commit checks, reading git commands for cards, transcript comparison, export. |
| `a11y_announce` | What a screen reader is told about each event. |

### `crates/agent-kit`: I/O without GTK

| Module | What it holds |
|---|---|
| `store`, `store_writer` | **The SQLite thread store** and the single writer thread every write goes through. Sub-modules: search (FTS5), spending, schedules, review drafts, compare, delegation records. |
| `git`, `diff`, `restore`, `worktree`, `commit`, `merge`, `github` | Checkpoints in private refs, diff bases and parsing, undo, worktrees, user-confirmed commit and merge, PR links. |
| `filediff`, `editdiff`, `difftool`, `editor` | Per-turn file baselines, edit readers, external diff tool and editor launch specs. |
| `handoff`, `sessions`, `native` | Hand-off briefs built from disk, reading the CLIs' own session files. |
| `local_agent`, `local_tools`, `local_instructions`, `local_mcp`, `mcp_guardian`, `mcp_transport` | The Local agent runner: chat client, tool loop, tools, instruction files, MCP client. |
| `delegation_client`, `delegation_config` | The runner's side of delegation. |
| `attachments` | Image normalisation and the content-addressed blob store. |
| `provider_key`, `provider_models` | Per-process API-key files; listing a model server's models. |
| `exec`, `fsutil`, `paths`, `platform` | Child processes with timeouts and process groups; careful file helpers; the calls that differ between Linux and macOS. |
| `update`, `uninstall`, `remote` | Update check; what uninstall removes; remote probes. |

### `src/`: the GTK app

| Path | What it holds |
|---|---|
| `main.rs` | Role dispatch, logging, application setup, global CSS. |
| `window/` | The main window. `imp.rs` holds the `TabState` registry (one entry per open page). `imp/threads.rs` is the sidebar, thread pages and terminal pages. Other `imp/*` files are one feature each: settings pages, merge, commit, fork compare, schedules, spending, remote, closing, keyboard regions. `diff_panel/` is the Changes panel; `compare.rs` the compare window; `sidebar_model.rs` and `schedule_model.rs` are the pure models behind them. |
| `chat/session.rs` (+ `session/`) | **`ChatSession`**: one thread's backend. Owns the adapter, the process, the store handle, mode and model changes, switching agents, hand-offs, restarts, usage-limit waits. Implements `ChatBackend`. |
| `chat/view/` | **`ChatView`**: the GTK transcript and composer. It only knows the `ChatBackend` trait and the envelope stream, never a process. `cards.rs` builds transcript rows; `composer.rs`, `typeahead.rs`, `permission.rs`, `form_card.rs`, `images.rs`, `subagents.rs`, … are its parts. |
| `agent_proc.rs` | **The process transport**: spawns an agent with an exact environment, reads its stdout/stderr lines on the GIO main loop, writes commands, kills its process group. |
| `delegation/` | **The supervisor**: one per app, on the main thread. Admits, launches, judges, pauses and revokes sub-agents; serves the bridge socket. |
| `cross_agent_mcp.rs` (+ dir) | The `--cross-agent-mcp` bridge role. |
| `config.rs`, `theme.rs`, `palette.rs`, `style.rs` | Settings and migration; colour schemes; app-wide colour names; text scale. |
| `model_catalog.rs`, `probe.rs`, `claude_probe.rs`, `codex_probe.rs`, `account_status.rs` | Which models and accounts each agent has, read without sending a prompt. |
| `attachments.rs`, `diff_tool.rs`, `editor_tool.rs` | Image intake off the main thread; launching external tools. |
| `approval_server.rs`, `approval_hook.rs`, `hook_config.rs`, `always_allow.rs` | Approval rules and the agy hook route. |
| `utils.rs` | CLI detection, startup command for terminal pages, indicators. |

### Elsewhere

| Path | What it holds |
|---|---|
| `assets/` | Icons (bundled as a GResource), the desktop file, bundled skills. |
| `tests/` | Integration tests: icons, Local agent delegation and MCP with fixture servers, QA notes. |
| `fuzz/` | `cargo fuzz` targets for `agent-core`'s parsers and redaction (its own workspace, CI only). |
| `packaging/` | Per-distribution build scripts, the PKGBUILD, Debian maintainer scripts, install smoke test. |
| `docs/` | User documentation, release notes and screenshots only. |
| `.github/workflows/` | CI, coverage, fuzzing, mutation testing, dependency checks, release. |

---

## 7. How content flows

### 7.1 The core loop: a prompt becomes a transcript

Everything else in the app is built around this path. The key idea is that **every agent's
output is translated into one canonical event stream at the edge**, and the rest of the app
only ever sees canonical events.

```mermaid
sequenceDiagram
    autonumber
    participant U as User
    participant V as ChatView
    participant S as ChatSession
    participant A as Adapter (agent-core)
    participant P as agent_proc (GIO)
    participant C as Agent CLI
    participant W as Store writer thread

    U->>V: types a message, presses Enter
    V->>S: ChatBackend::send_prompt(text)
    S->>A: encode(Command::Prompt)
    A-->>S: bytes to write
    S->>P: write to stdin
    P->>C: JSON line
    loop each stdout line
        C-->>P: vendor JSON
        P-->>S: line (on the main loop)
        S->>A: feed(line)
        A-->>S: Vec<Envelope> (canonical events)
        S->>W: queue scrubbed event (redacted)
        S-->>V: envelope through the view's sink
        V->>V: update or add a transcript row
    end
    C-->>P: turn finished
    S->>W: TurnCompleted, then index for search
```

Points to notice:

- **The adapter is sans-I/O.** It turns bytes into events and commands into bytes. That is why
  every vendor protocol can be tested from recorded lines, and fuzzed.
- **The session owns the process; the view owns the widgets.** `ChatView` talks to the session
  only through the `ChatBackend` trait and receives results through an `EnvelopeSink`. A
  scripted backend (`--chat-demo`, tests) can stand in for a real one.
- **Nothing is written to the store unredacted.** The store scrubs every envelope on the way in.
- **Streaming then settling.** `ContentDelta` appends text as it streams; `ContentSnapshot`
  replaces it with the authoritative text, de-duplicated by item id.

### 7.2 Persistence: one writer, many readers

```mermaid
flowchart LR
    main[GTK main thread] -- queue write jobs --> q[[bounded queue]] --> writer[store_writer thread] --> db[(threads.db)]
    main -- store_job: read off the main thread --> db
```

- The main thread **never writes in place**. It queues each write on the writer through a
  `StoreHandle`. The queue is bounded, and failures are counted and shown.
- A read that must see the app's own writes waits on the writer's barrier first. If the writer
  does not answer, the read is not made: a stale read is worse than none.
- Reads on the UI path run through `store_job`, off the main thread, and come back to it.
- A thread is **replayed from the store** when it is first shown: its stored events are fed to a
  fresh `ChatView`, then its `ChatSession` starts with the view's sink.

### 7.3 Approvals

When an agent wants to run a command or edit a file, the adapter emits an approval event. The
session checks the user's session and always rules first; anything the rules don't cover becomes
an approval card in the transcript. The user's answer is encoded back to the agent in its own
protocol. One card design and one rule set serve every agent; each adapter maps them onto its
agent's native permission mechanism.

### 7.4 Checkpoints, diffs and undo

```mermaid
flowchart LR
    start[Turn starts] --> snap[Snapshot working tree<br/>private index file] --> ref[refs/agent-terminal/...]
    ref --> diff[Changes panel:<br/>diff against the snapshot]
    ref --> undo[Undo: pin current tree,<br/>then restore the snapshot]
```

Snapshots are written through a **private index file** and recorded only as refs under
`refs/agent-terminal/`. The user's index, HEAD, working tree and stash are left exactly as they
were. The only two places the app writes the user's git state are an explicit **commit** from
the diff panel and an explicit **merge** of a worktree branch, each after a dialog that shows the
exact commands.

### 7.5 Switching agents and hand-offs

A thread can move to another agent or profile mid-conversation. The new agent cannot read the
old agent's session, so the app builds a **hand-off brief** from the transcript on disk, runs it
through redaction and a size budget, and gives it to the new process as its first context. Forks
and compaction-by-hand-off use the same path. Briefs are written `0600` in a `0700` folder
outside any project.

### 7.6 Delegation (sub-agents)

```mermaid
sequenceDiagram
    participant R as Root agent CLI
    participant B as --cross-agent-mcp bridge
    participant SV as Supervisor (GUI)
    participant CH as Child agent

    R->>B: cross_agent_spawn (MCP tool call)
    B->>SV: forward over local socket, with capability token
    SV->>SV: judge: authority, task mode, declared limits, capacity
    SV->>CH: launch child (own hidden thread, own process)
    CH-->>SV: events, approvals, finished run
    SV-->>R: wake the root with a redacted notice
```

The supervisor (`src/delegation/`) is the only place authority lives. The bridge process is a
thin relay; it holds no decision. A child can never have more authority than its parent, and a
limit the parent declared is refused outright rather than asked. Closing or losing one worker
revokes only its subtree. The Local agent delegates through its own in-memory client instead of
a bridge process.

### 7.7 Terminal pages and the drawer

Terminal pages and each thread's drawer are VTE widgets running `exec <cli>` or the user's
`$SHELL`, with the user's interactive environment. Nothing is written into the terminal before
`exec`, so the CLI's own startup handshake is undisturbed. Text going from a terminal into a
thread ("Send Selection", "Send Last Output") is redacted and fenced as data, and only fills the
draft; it is never sent unasked.

---

## 8. Cross-cutting concerns

**Threading.** GTK is single-threaded. Long work goes through `gio::spawn_blocking` or
`store_job` and comes back to the main loop with the result. Process I/O is read by GIO on the
main loop, not by blocking reads. Signal handlers hold weak references (`glib::clone!` with
`#[weak]`) to avoid reference cycles. The only Tokio runtimes are inside helper roles and the
Local agent's MCP client thread.

**Redaction.** `agent_core::redact` is the one masking function. Every stored event, title,
hand-off, export, review message, saved-prompt value and terminal excerpt goes through it before
it leaves memory. A new store write or injected prompt must take the same path. Images cannot be
redacted, so one reaches an agent only when the user attached it, with its thumbnail in view.

**Process hygiene.** Agent processes get an exact environment (`spawn_with_exact_env`): the
inherited environment minus `clear_env`, plus the profile's env file and provider variables.
Children run in their own process groups, which are killed whole on stop or timeout.

**Error handling.** No `unwrap()`/`expect()` on runtime paths. Failures are shown to the user. A
crashed session keeps its tab, scrollback and error; a thread the user did not stop is restarted
after 2, 10 and 30 seconds.

**Accessibility.** Every pane has a role, a label and a place in the F6 region cycle. Every
transcript row is a named `ListItem`. Screen-reader announcements go through off-screen live
regions. Text size scales the whole app from one provider; CSS sizes are relative.

**Theming.** Colours are named (`@at_*`) in `palette.rs`. The System theme brings no colours of
its own and follows the desktop. Every bundled scheme is checked for contrast in tests.

**Configuration.** Settings apply as they are made, never on dialog close. Config files are
written atomically (temp file, `sync_all`, rename). Invalid values are refused inline.

**Observability.** `tracing` to the systemd journal (identifier `agent-terminal`) and to stderr
on a terminal; a panic hook logs crashes. Logs: `journalctl --user -t agent-terminal -b`.

---

## 9. Architectural invariants

These are true across the whole codebase. Several are *absences*, which are hard to see by
reading code, so they are written down here. AGENTS.md has the full set with the tests that
prove each one.

- `agent-core` performs no I/O and knows nothing of GTK. `agent-kit` knows nothing of GTK.
- The GTK main thread never blocks on a process, a file read that may be slow, or the store.
- Every agent's output enters the app as canonical `Event`s through an `Adapter`. No widget
  reads a vendor's JSON.
- Pages are found through the `TabState` registry, never by walking the widget tree.
- Nothing is persisted or injected unredacted.
- Checkpoints never touch the user's index, HEAD, working tree or stash. Worktrees are never
  removed by force, and branches are never deleted by the app.
- The app listens on no port. The outbound connections are the documented ones only.
- Dangerous permissive mode is never a default, never stored and never inherited by a sub-agent.
- No feature flags or code for one deployment. Site-specific checks are config `indicators`.
- All icons and assets are embedded. No runtime dependency beyond the system libraries.

---

## 10. Data on disk

| What | Where |
|---|---|
| Settings | `$XDG_CONFIG_HOME/agent-terminal/` (TOML) |
| Thread store | `$XDG_STATE_HOME/agent-terminal/threads.db` (SQLite) |
| Local agent conversations | `$XDG_STATE_HOME/agent-terminal/local/` (`0600`) |
| Image blobs | `$XDG_DATA_HOME/agent-terminal/attachments/` (content-addressed, `0600`) |
| Provider key files, temp diffs | `$XDG_RUNTIME_DIR/agent-terminal/` |
| Cache | `$XDG_CACHE_HOME/agent-terminal/` |
| Git checkpoints and fork baselines | `refs/agent-terminal/*` and `<git dir>/agent-terminal` in each repository |

`agent-terminal --uninstall` removes exactly these and nothing else. A new place the app writes
must be added to `agent_kit::uninstall`.

---

## 11. Build, test and release

```text
make deps         install build dependencies
cargo build       build the workspace
make start-local  run a local build in its own D-Bus session
make test         the suite, GTK tests on a private virtual display
make check-changed  what a pull request runs: lint and the tests of the changed code
make check        what a release runs: lint, suite, display tests
make package      a local .deb
```

- **Tests by layer.** `agent-core` has plain unit tests. `agent-kit` runs real `git` in temp
  repos with a hermetic config. GTK tests run only on the make targets' private Xvfb display;
  display tests press real keys through XTest.
- **CI** (`.github/workflows/`): fmt, clippy with `-D warnings`, the suite under Xvfb, coverage
  floor, `cargo deny`, CodeQL, fuzzing and mutation testing (CI only), and an install smoke test
  of each package.
- **Release.** A `v*` tag matching the `Cargo.toml` version, with `docs/releases/<tag>.md`,
  builds the `.deb`, `.rpm` and Arch package in clean containers, and publishes them with
  `SHA256SUMS` and a signed provenance attestation. Packages carry epoch 1. Runtime library
  dependencies are derived from the built binary, never listed by hand.

---

## 12. Glossary

| Term | Meaning |
|---|---|
| **Thread** | A chat conversation, stored in the thread store, shown in the sidebar. |
| **Page** | An open tab in the window's hidden `adw::TabView`: a thread or a terminal. |
| **Session** | A `ChatSession`: a thread's live backend and its agent process. |
| **Native session** | The CLI's own conversation id, used to resume it. |
| **Adapter** | The pure translator between one agent's wire protocol and canonical events. |
| **Envelope / Event** | The canonical, agent-neutral unit of the transcript. |
| **Profile** | A configured way to launch an agent: CLI path, env file, model server, defaults. |
| **Driver** | Which agent family a profile runs: Claude, agy, Codex or Local. |
| **Hand-off** | A redacted brief of the conversation, given to a new agent or a fork. |
| **Checkpoint** | A snapshot of the working tree at a turn's start, kept as a hidden ref. |
| **Supervisor** | The app's one delegation runtime, which owns every sub-agent's authority. |
| **Bridge** | The `--cross-agent-mcp` process a CLI loads to call delegation tools. |
| **Worker / child** | A sub-agent started through delegation. |
| **Mode** | Permission mode: Plan, Ask, Accept edits, or the confirmed, session-only dangerous permissive mode. |

---

## Further reading

- [AGENTS.md](AGENTS.md): every rule a change must keep, with the tests that prove them.
- [CONTRIBUTING.md](CONTRIBUTING.md): setting up, testing and opening a pull request.
- [docs/features.md](docs/features.md) and [docs/reference.md](docs/reference.md): the product
  from the user's side.
- [docs/delegation/user-guide.md](docs/delegation/user-guide.md): delegation from the user's side.
- [SECURITY.md](SECURITY.md): reporting vulnerabilities.

This document follows the shape suggested by Aleksey Kladov's
[ARCHITECTURE.md](https://matklad.github.io/2021/02/06/ARCHITECTURE.md.html) (bird's-eye view,
code map, invariants, cross-cutting concerns), with the context, building-block and runtime
views of [arc42](https://arc42.org/overview) and the [C4 model](https://c4model.com). Review it
a few times a year; keep it to things that change rarely.
