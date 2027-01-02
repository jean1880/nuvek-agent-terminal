# Building from source

Requirements: **Rust 1.92+** and the development packages below.

| Distribution / OS | Packages |
|---|---|
| Debian / Ubuntu | `libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev libgtksourceview-5-dev libglib2.0-dev-bin pkg-config` |
| Fedora | `gtk4-devel libadwaita-devel vte291-gtk4-devel gtksourceview5-devel glib2-devel` |
| Arch | `gtk4 libadwaita vte4 gtksourceview5 pkgconf` |
| macOS (Homebrew) | `brew install gtk4 libadwaita gtksourceview5 pkg-config` |

```bash
git clone https://github.com/jean1880/nuvek-agent-terminal.git
cd nuvek-agent-terminal
make deps          # Debian/Ubuntu: install the packages above
make start-local   # build (debug) and run
make build         # release build: target/release/agent-terminal
make install       # into ~/.local (binary, icon, desktop entry)
make package       # a .deb, via cargo-deb
```

## Building on macOS

The macOS build leaves out the Linux-specific components (`vte4` terminal tabs and systemd `journald` logging):

```bash
brew install gtk4 libadwaita gtksourceview5 pkg-config
cargo build --no-default-features --release
```

The storage, git and file code (`crates/agent-kit` and `crates/agent-core`) is known to compile and
link for Apple silicon. Nothing has been run on a Mac, and the app with its window has not been
checked there.

Three things refuse on macOS, because the protections they rely on are only written for Linux:

- the Local agent does not start;
- the Local agent's MCP servers do not start;
- a file that cannot be replaced is not written in place, and the write fails.

Development checks (CI runs the same):

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Running tests as CI does

```bash
make test-ci T=<test name>          # needs docker or podman
```

This runs the matching tests, display tests included, in a container built from
`.config/ci.Containerfile` on `CI_IMAGE` (default `ubuntu:24.04`, named only in the Makefile). It
has the git of that release and no `less`, `ssh` or `rg`. The source is mounted read-only and
copied inside the container, and the build goes to a volume, so the host's `target/` is not touched
and `.env` is not used. The target exits non-zero when a test fails (make shows nextest's status).
`make ci-clean` removes the image and this folder's volumes. To stand on another image, such as a self-hosted runner's, set `CI_IMAGE`; the
result then has whatever tools that image has.

### The merge queue's sandbox tests

```bash
make test-sandbox                   # needs docker or podman
```

The merge queue tests a branch inside a bubblewrap sandbox, and an ordinary CI container may not
start one. In the normal runs the tests that need it therefore skip and say so. `make test-sandbox`
builds the test programs as usual, then runs all of the merge queue's tests in a container of their
own that may start it. There nothing may skip: `AGENT_TERMINAL_SANDBOX_REQUIRED=1` turns a sandbox
that does not start into a failure, and the log says `merge queue sandbox tests: RUN`.

CI runs it on the forge after every full run (`coverage.yml`), never for a pull request. GitHub's
runners do not run it. The job's own container gets no new right.

That one container may do more than a CI job's in two ways:

| Right | Why | Risk |
|---|---|---|
| Five more system calls: `clone` with a new user namespace, `unshare` for a user namespace alone, `mount`, `umount2` and `pivot_root` (`.config/sandbox-seccomp.json`, otherwise Docker's default list) | bubblewrap makes the sandbox with them | A user namespace lets a program reach parts of the kernel that are otherwise closed to it. A flaw in those parts would be easier to use from this container |
| The container's `/proc` is shown whole (`systempaths=unconfined`) | The kernel lets a sandbox have a `/proc` of its own only where none of the outer one is covered | Programs in it can read more about the machine, such as kernel settings. They still cannot change them: they are not root |

In everything else it may do less than a CI job: no network, an ordinary user instead of root, no
capabilities and no way to gain any, nothing mounted from the machine. It gets a copy of the source
without `.git` and `.env`, and is removed after the run. It is never privileged.

Docker on a system with AppArmor, such as Ubuntu, adds its own profile, which refuses every `mount`,
so there the run fails with `Failed to make / slave: Permission denied`. The forge's engine has no
such profile. On your own computer you can leave it out for this one container:
`make test-sandbox ENGINE_ARGS='--security-opt apparmor=unconfined'`. Ubuntu also limits user
namespaces themselves; the profile it ships for `/usr/bin/bwrap` allows them to bubblewrap. Podman
on Fedora needs `ENGINE_ARGS='--security-opt label=disable'` for the same reason.

When Docker's default list changes, take the new one, add the same three rules at its end and update
the sum in `tests/qa/test_sandbox_profile.py`, which checks that nothing else was added.

These change together:

| What | Places |
|---|---|
| Runner system | `runs-on:` in `.github/workflows/`, and `CI_IMAGE` in the Makefile |
| Native packages | the install step of `quality-gate.yml`, `coverage.yml` and the other workflows that run tests, and `.config/ci.Containerfile` |
| cargo-nextest version | `tool:` in the workflows, and `NEXTEST_VERSION` in the Makefile |

## Project structure

- `src/main.rs`: entry point, command-line options, logging, global CSS, shortcuts.
- `src/window/imp.rs`: the window, settings, spawning, terminal pages.
- `src/window/imp/threads.rs`: the thread sidebar, thread pages, terminal drawer.
- `src/window/imp/agents_prefs.rs`, `setup.rs`: Settings → Agents, and the first-start walkthrough.
- `src/chat/`: the chat thread: `session.rs` (adapter, process, store, switching,
  hand-off) and `view/` (transcript, composer, panels, model picker).
- `src/palette.rs`, `src/theme.rs`: app-wide colours (and the system theme), terminal palettes.
- `src/config.rs`: settings, migration and validation.
- `src/agent_proc.rs`, `src/approval_server.rs`, `src/approval_hook.rs`: the agent process
  transport and agy's approval socket and hook.
- `crates/agent-core`: pure logic, with no GTK or I/O: events, the Claude/agy/Codex
  adapters, policies, redaction.
- `crates/agent-kit`: GTK-free I/O: the thread store, git checkpoints, diffs, restore,
  worktrees, hand-off briefs, session readers.

