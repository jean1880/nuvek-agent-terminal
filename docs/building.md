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
own that may start it (`tools/sandbox_tests.py`). `AGENT_TERMINAL_SANDBOX_REQUIRED=1` turns a
missing sandbox, git, home folder or Rust toolchain there into a failure, and the log says
`merge queue sandbox tests: RUN`. One test still skips, and says so, where git is older than 2.54:
that git runs no hook from its settings, so there is nothing to test.

CI runs it on the forge after every full run (`coverage.yml`), never for a pull request. The job's
own container may not start a sandbox and gets no new right: it starts this second container on the
same engine, from the same image. GitHub's runners do not run it, so there the tests skip.

That one container may do more than a CI job's in two ways:

| Right | Why | Risk |
|---|---|---|
| Five more system calls: `clone` with a new user namespace, `unshare` for a user namespace alone, `mount`, `umount2` and `pivot_root` (`.config/sandbox-seccomp.json`, otherwise Docker's default list) | bubblewrap makes the sandbox with them | A user namespace lets a program reach parts of the kernel that are otherwise closed to it. A flaw in those parts would be easier to use from this container |
| The engine covers no system path (`systempaths=unconfined`). This lifts two protections: the paths it hides (such as `/proc/kcore`, `/proc/keys`, `/proc/timer_list` and `/sys/firmware`) and the ones it makes read-only (`/proc/sys`, `/proc/sysrq-trigger`, `/proc/irq`, `/proc/bus` and `/proc/fs`) | The kernel lets a sandbox have a `/proc` of its own only where none of the outer one is covered | Only the kernel's own permission checks are left on these files. They refuse an ordinary user most of them, but what any user may read there can be read, and what any user may write can be written. A mistake in those checks is no longer caught by a second barrier |

Capabilities: the container starts with none, and `no-new-privileges` keeps a set-user-ID program
from giving any. But a program that makes a user namespace has every capability inside it. That is
how bubblewrap may mount. Those capabilities count only for what belongs to that namespace, such as
its own mounts, and not for the container or the machine. They do reach the kernel code in the first
row of the table.

In everything else the container may do less than a CI job: no network, an ordinary user instead of
root, nothing mounted from the machine. It is never privileged.

It gets a copy of the files that git tracks, as they are in the working tree. An untracked file is not
in the copy, whether git ignores it or not: `git add` a new file that the tests need. The target
therefore needs git and a checkout.

It is held to 2 GiB of memory with no swap, 256 processes and 20 minutes. A run needs about 210 MiB
beside the file cache, which the kernel takes back when it must, and 70 processes, with the 8 tests at
a time that the target allows. The container checks the first two limits before it runs anything, and
fails when the engine does not enforce them, as a rootless engine may not. Disk use has no limit of its
own, as in the CI jobs: only the 20 minutes bound it.

`SANDBOX_LIMITS=wanted` lets the run go on without those two limits, and the log says so. Use it only
where something around the engine holds memory and processes, because nothing else does then. CI on the
forge sets it: that engine is rootless and cannot limit one container, and runs under limits of its own
that all jobs share.

**Where it does not work.** The target fails, and is meant to, on a machine whose own security
module refuses the sandbox its mounts:

- Docker on a system with AppArmor, such as Ubuntu and Debian: its profile for containers refuses
  every `mount`, and the run says `Failed to make / slave: Permission denied`.
- Docker or podman with SELinux separating the containers, such as podman on Fedora.

The forge's engine has no AppArmor. On a machine the target refuses, run the tests outside a container, with
`make test-one T=merge_queue::` on a system where bubblewrap starts.

**What a run leaves.** Each run has its own image, container and folder in `target/`, all with one
name, and removes them when it ends, fails or is stopped with INT, TERM or HUP. A stop during the
clean-up lets it finish, and the run still fails. A clean-up that fails makes the run fail. Killing only
`make` outright does not stop the run: it goes on without `make` and cleans up at its end. A run that is
itself killed outright, as when a CI job's container is removed, cannot clean up after itself. Then:

- The container ends by itself and the engine removes it: at once while it still waits for its files,
  otherwise after the 20 minutes at most. Only one that was made but not yet started stays, and nothing
  removes it for you:
  `docker ps -a --filter status=created --filter label=ca.nuvek.agent-terminal.sandbox-run` lists it.
- The image stays, and so does the folder if `target/` does.
  `docker images --filter label=ca.nuvek.agent-terminal.sandbox-run` lists such images.
- The engine's build cache and the base image stay after every run.

When Docker's default list changes, take the new one, add the same three rules at its end and update
the sum in `tests/qa/test_sandbox_profile.py`, which checks that nothing else was added.

These change together:

| What | Places |
|---|---|
| Runner system | `runs-on:` in `.github/workflows/`, and `CI_IMAGE` in the Makefile |
| Native packages | `CI_BUILD_PACKAGES`, `CI_LINT_PACKAGES` and `CI_TEST_PACKAGES` in the Makefile, and `.config/ci.Containerfile`. `make ci-packages` installs only what the CI machine lacks, so an image that has them all never calls `apt-get` |
| Build settings on CI | `env:` in `coverage.yml`, `quality-gate.yml`, `build-cache.yml` and `cross-platform.yml`: no incremental files, and only line tables as debug information. `quality-gate.yml` uses what `build-cache.yml` built, so the two must be the same |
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

