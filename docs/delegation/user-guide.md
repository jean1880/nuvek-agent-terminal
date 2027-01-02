# Delegate work between agents

Agent Terminal includes a local delegation server in its existing executable. Open
Settings → Agents and enable **Available for delegation** for each profile you want
to use as a parent or child. Reopen an existing thread to attach its bridge. Turning
availability off revokes its delegation access and stops affected children.

Claude and Codex use a temporary bridge configuration for each process. agy needs a
managed registration: turning **Available for delegation** on for agy reviews it (the
same as **Configure / Repair** in the delegation settings). Check the selected profile,
home and files, then apply; the switch stays on only once the registration is ready.
Group- or world-writable folders and files on its path are listed with their mode
change and repaired as part of the apply. The helper preserves other servers and
permission rules. Turning the switch off offers **Remove**. The registration row shows
its state whenever the settings open, naming any path it refuses.

If an opted-in agy thread starts while its registration is unusable, it starts without
delegation (as if opted out) and its thread says why, rather than refusing to start.
**Test** distinguishes registration and headless MCP startup from an authenticated
thread binding. **Remove** removes only managed entries and rules. **Undo** restores
the previous managed change only when the current files still match its recorded
images; it refuses to overwrite later edits.

agy routes require the managed bridge and permission rules in the profile's actual
home, plus successful workspace and process checks. This release supports agy with
its bridge only. It does not fall back to an agy child without a bridge when those
checks fail; capabilities reports the withheld route and its blockers.

A parent receives eight tools: `cross_agent_capabilities`, `cross_agent_spawn`,
`cross_agent_send`, `cross_agent_read`, `cross_agent_wait`, `cross_agent_list`,
`cross_agent_cancel` and `cross_agent_close`. Start with capabilities to see available
profiles, route support, authority and delivery limitations. Reuse an idempotency key
only for an identical operation; a receipt means acceptance, and subsequent reads
report delivery and completion separately.

Capabilities also helps a parent choose. Each model can carry tags (what it is good
for), a tier and an effort per task tier, from your own tag file, a shared one and the
built-in tags, in that order (see Model tags in the configuration guide). Each model
reports `tags_source`: `user`, `file`, `built_in`, or null when it has none. Edit your tags
in Settings → Agents → Model Tags or with `agent-terminal tags`. No agent tool changes
tags (the delegation tools only read them), but the file is yours: any process with your
shell access can still run that command or edit the file.

Each profile reports its `cost`: `free` for a model server you run and marked **Free to
Run** (Ollama and LM Studio by default), `metered` for a vendor's agent or a gateway. A
free profile spends no quota, so it reports headroom `ok`, load 0 and no windows, and a
parent should pick it first whenever one of its models' tags and tier fit the task; tags
and tier still come before cost. A Local server joins delegation with its own **Available to
Other Agents** switch, once its server lists a chat model. A Local server with a **Headroom
Probe** reports what the probe read instead, free or not: headroom `low` (load 1) while the
server is busy, `ok` (load 0) otherwise, and `unknown` (load null) without a recent reading
or when its latest probe failed,
so a parent routes work to another agent while, say, a game holds the server's GPU.

The Local agent (a model on your own server) can be a sub-agent and a parent. As a parent, a
Local thread gets the same eight tools; they run without a card in every mode, and Agent
Terminal checks each call against the thread's mode, depth and limits, as it does for every
agent. As a sub-agent, it works in the task mode and workspace its parent asked for, asks Agent
Terminal before every change and command (Accept edits inside its own worktree is answered for
it; anything its parent did not allow is refused), and uses none of your Local MCP servers.
Pick a model that can call tools: a model the server says cannot is refused, and a sub-agent
whose model turns out not to fails its task rather than answering without looking. The Local
agent has no effort setting; a requested effort is ignored and the receipt says so. Its model
server receives the task and what the agent reads: a gateway such as LiteLLM may forward that
to a cloud model, so point delegated work at servers you trust with it.

Each profile reports its plan usage: the
fullest window's share (`load`) and a headroom of ok, low, exhausted or unknown, so a
parent can spread work across agents with room rather than default to its own. Pass
`refresh: true` to read usage again first; each agent is read at most once a minute,
and a signed-out agy never. The same usage, without any account details, is kept in
`usage.json` in agent-terminal's cache folder for tools outside the app. Its `local` object
lists each enabled Local server with a headroom probe by profile id: `headroom`, `load`, the
last `value` read, `low_below`, `read_at` and `probe_failed` (never the probe's command).

A sub-agent's messages wait in its parent's inbox. When a run finishes, the parent gets its
final reply (its last message), not the commentary along the way, which stays
in the sub-agent's own transcript. A run that fails, a process that dies and a usage limit each
leave one failure message saying why, and a sub-agent can send a question, a progress report or
a notice that it is blocked. Every tool reply tells the parent how many messages it has not read,
questions first. The parent can read only its messages, unread or newest first, and mark what it
was shown as read, or sleep until a new message arrives.

A message can also wake its parent: Agent Terminal starts a turn in it, shown in the thread as a
notice, which says what waits and who sent it. The parent decides this for each sub-agent it
starts, and can change it later:

| `wake` | What starts a turn in the parent |
|---|---|
| `needs_me` (default) | A question, a blocked notice, a failure, a dead process or a usage limit |
| `all` | Those, and every finished run |
| `none` | Nothing: the parent collects the results itself |

Each wake is a turn that rereads the parent's context, so it costs tokens. A progress report never
wakes anyone, nor does a sub-agent waiting for you to approve something: that card is yours. A
busy parent is woken after its turn ends, once for everything still unread, and not at all if it
has read those messages by then. A thread you stopped is not woken until you write to it again,
one stopped by its usage limit is woken once the limit has reset or you write to it, and a thread that is not open is
not opened: it is woken when you next open it.

Children appear beside native workers in the activity panel. Select one to inspect its
activity, transcript, messages, approvals and file changes. Its provider, requested
model and reported model are distinguished. Effort is shown with its evidence;
missing provider metadata stays unknown. An approval belongs to the displayed
worker and process generation. A stale card cannot answer a newer request.

Plan children cannot receive more authority than their parent. Writing tasks require
an isolated git worktree, starting at a selected commit; uncommitted parent changes
are absent. Session and Always grants remain confined to the child's workspace and
parent authority. The app does not merge child edits automatically. Keep the worktree
to inspect or integrate them; removal requires a clean worktree and never forces it.

A message to a sub-agent whose process has ended starts it again, even if it switched its worktree
to another branch: it goes on from there. It is not started on another sub-agent's branch, on one
that another worktree has checked out too, or in a folder that no longer leads to its own worktree.
Only its own `agent-terminal/…` branch can be merged from the app, and a worktree that is on
another branch is never removed. If a message cannot be delivered, whoever sent it gets one failure
message that says why.

A Claude or Codex sub-agent with a worktree of its own, allowed to change files and run
commands, runs its commands without asking: they run in the agent's own sandbox, which keeps
writes to its worktree and allows network access only if its parent allowed it. A command that
would leave the sandbox still shows a card. A Codex sub-agent also changes files inside its
worktree without asking. A plan sub-agent runs any command without asking too (such as
`git log`, `git diff` or `rg`), in a sandbox where every file is read-only, so a command that
writes (a commit, a build) fails there; one that would leave the sandbox is refused. If Claude's sandbox cannot run on your system, the parent thread says
so once, Claude sub-agents' commands ask again and Claude plan sub-agents' commands are
refused. A Claude sub-agent runs commands unasked only
when its profile adds no settings or options beyond display and model choices (`--model`,
`--fallback-model`, `--effort`, `--append-system-prompt`, `--verbose`, and inline `--settings`
keys such as `model`, `theme` or `outputStyle`). A profile that adds anything else, such as
hooks, plugins, permission rules or extra folders, could let a command leave the sandbox
unasked, so its sub-agents ask for every command; your settings are left as they are. The
same goes for environment variables that load plugins or another settings folder, or turn
permission checks off (such as `CLAUDE_CODE_PLUGIN_DIRS` or `CLAUDE_CONFIG_DIR`), whether set
in the profile's environment file or inherited by the app. A
model server set on the profile does not count. A Codex sub-agent whose profile adds writable
folders asks for every command, as does one allowed to run commands but not to change files. Turn this off in Settings → Agents → Cross-agent delegation ("Run worker
commands without asking inside their sandbox"): running sub-agents ask for every command again
from their next command or turn, and plan sub-agents' commands are refused. Turning it back on applies to sub-agents started afterwards.

**Stop** cancels the current root work and its supervised descendants. Closing the
root page stops its children. Moving a page to another window stops its descendants
and restarts the root with fresh credentials. The app waits for observed process
exits before reusing process capacity. A completed child turn can receive another
message; **Close** ends that worker. Busy delivery differs by provider and is reported
as strict, best effort or unsupported rather than silently falling back.

After an app restart, unfinished work is uncertain. History remains available, but
the app does not replay edits or signal recorded process IDs. Explicitly resume work
when offered. Persisted and injected text passes through redaction and size limits.

Every agent can use every other as a sub-agent, Codex included. Codex 0.161.0 as a
**sub-agent** comes with a caveat: it still starts its own built-in sub-agents despite
its disable settings, and those run outside Agent Terminal's depth, mode and worktree
limits (the activity panel shows them). The capabilities response reports it as
`route_caveats: ["codex_native_workers_unsupervised"]`, and the settings say so where
you turn delegation on. Recorded provider proofs, labelled by provider and evidence type,
live under `tests/fixtures/real/delegation/`.

To turn the feature off, disable delegation on profiles, close their threads and
remove the managed agy entry. The standalone `cross-agent` command is separate
and is not affected.
