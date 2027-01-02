APP_NAME = agent-terminal
BINARY = target/release/$(APP_NAME)
APP_ID = ca.nuvek.AgentTerminal
DESKTOP_FILE = assets/$(APP_ID).desktop
ICON_FILE = assets/$(APP_ID).svg
LOCAL_BIN = $(HOME)/.local/bin
LOCAL_DESKTOP = $(HOME)/.local/share/applications/$(APP_ID).desktop
LOCAL_ICON_DIR = $(HOME)/.local/share/icons/hicolor/scalable/apps
LOCAL_ICON = $(LOCAL_ICON_DIR)/$(APP_ID).svg

.PHONY: all build start-local clean install uninstall package deps help bump-version bum-version release \
	test check coverage hooks lint test-display test-one test-stress test-qa test-deps bench test-gdb

COVERAGE_FLOOR ?= 86
TEST_HOME := $(CURDIR)/target/test-home
QA_ARTIFACTS := $(CURDIR)/target/qa-artifacts
DISPLAY_ENV = XDG_CONFIG_HOME=$(TEST_HOME)/config XDG_DATA_HOME=$(TEST_HOME)/data \
	XDG_STATE_HOME=$(TEST_HOME)/state XDG_CACHE_HOME=$(TEST_HOME)/cache \
	GSETTINGS_BACKEND=memory GTK_A11Y=test GDK_BACKEND=x11 LANG=C.UTF-8 \
	GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
	AGENT_TERMINAL_QA_ARTIFACTS=$(QA_ARTIFACTS)/screenshots \
	AGENT_TERMINAL_TEST_DISPLAY=xvfb
DISPLAY_RUN = env $(DISPLAY_ENV) xvfb-run -a dbus-run-session --
DOTENV_RUN = env $(DISPLAY_ENV) $$(if [ -f .env ]; then grep -v '^[[:space:]]*\#' .env; fi) \
	xvfb-run -a dbus-run-session --
NEXTEST_PROFILE ?= default
ARGS ?=
NEXTEST = cargo nextest run --locked --workspace --all-targets --profile $(NEXTEST_PROFILE) $(ARGS)

all: build

help:
	@echo "Usage:"
	@echo "  make deps                 - Install system dependencies (requires sudo)"
	@echo "  make build                - Build the release binary"
	@echo "  make start-local          - Build and run the app locally (debug)"
	@echo "  make install              - Install binary and desktop entry locally"
	@echo "  make uninstall            - Remove the local install; asks whether to remove configuration and data too"
	@echo "                              (UNINSTALL_ARGS=--yes or --keep-data answers it)"
	@echo "  make package              - Generate a .deb package using cargo-deb"
	@echo "  make clean                - Remove build artifacts"
	@echo "  make test                 - Run the test suite (parallel, about 35 s)"
	@echo "  make test-display [DISPLAY_PARTS=N] - Display tests in N parallel parts, each with its own XDG folders (default: half the CPUs, at most 8; build flags go in BUILD_ARGS)"
	@echo "  make test-one T=<name>    - Tests matching <name>, display tests included (.env overrides: see .env.example)"
	@echo "  make test-ci T=<name>     - Tests matching <name> in a container standing for CI's (docker or podman; CI_IMAGE=$(CI_IMAGE))"
	@echo "  make test-sandbox         - The merge queue's tests in a container where its sandbox must start (see docs/building.md)"
	@echo "  make ci-clean          - Remove test-ci's image and build volumes"
	@echo "  make test-stress T=<name> [N=30] - Tests matching <name>, run N times under a display, to prove a flaky test fixed"
	@echo "  make test-faults [N=1000] [FROM=1] - A recorded session under faults chosen from N seeds"
	@echo "  make bench T=<name>       -Benchmarks/measurements matching <name>: optimised build, output shown"
	@echo "  ARGS='<nextest flags>'    - Extra flags for test, test-display, test-one, test-stress, bench"
	@echo "  make check-changed [BASE=<ref>] - What a pull request runs: lint, the scripts' tests, test-changed"
	@echo "  make test-changed [BASE=<ref>]  - The tests of the code changed since BASE ($(BASE)), display tests included"
	@echo "  make test-guards          - The repository-wide tests, which every selection includes"
	@echo "  make check                - Everything a release runs: lint, all tests, display tests"
	@echo "  make agent-release AGENT=<claude or codex> - Check its latest release against the adapters"
	@echo "  make coverage             - Instrumented run, HTML report, fails under COVERAGE_FLOOR ($(COVERAGE_FLOOR)%)"
	@echo "  make hooks                - Opt in to the pre-commit hook (fmt and clippy)"
	@echo "  make test-deps            - Install cargo-nextest and cargo-llvm-cov"
	@echo "  make bump-version <option>- Bump SemVer version (option: patch | minor | major | X.Y.Z, default: patch)"
	@echo "  make release <option>     - Bump version, create release doc, commit and tag"

deps:
	@echo "Installing system dependencies..."
	sudo apt update && sudo apt install -y libvte-2.91-gtk4-dev libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev libglib2.0-dev-bin

build:
	@echo "Building $(APP_NAME) in release mode..."
	cargo build --release

build-macos:
	@echo "Building $(APP_NAME) for macOS (no default features)..."
	cargo build --no-default-features --release

check-macos:
	@echo "Checking $(APP_NAME) for macOS (no default features)..."
	cargo check --no-default-features

start-local:
	@echo "Building and running $(APP_NAME) locally..."
	cargo run

package:
	@echo "Checking for cargo-deb..."
	@command -v cargo-deb >/dev/null 2>&1 || (echo "Installing cargo-deb..." && cargo install cargo-deb)
	@echo "Generating Debian package..."
	@# Epoch 1 (cargo-deb has no epoch field, so the version is given whole); see packaging/build-deb.sh.
	cargo deb --deb-version "1:$$(sed -n 's/^version = "\(.*\)"$$/\1/p' Cargo.toml | head -n 1)-1"

install: build
	@echo "Installing binary to $(LOCAL_BIN)..."
	mkdir -p $(LOCAL_BIN)
	cp $(BINARY) $(LOCAL_BIN)/$(APP_NAME)
	@echo "Installing icon to $(LOCAL_ICON_DIR)..."
	mkdir -p $(LOCAL_ICON_DIR)
	cp $(ICON_FILE) $(LOCAL_ICON)
	@echo "Updating desktop entry..."
	mkdir -p $(HOME)/.local/share/applications
	cp $(DESKTOP_FILE) $(LOCAL_DESKTOP)
	sed -i 's|^Exec=.*|Exec=$(LOCAL_BIN)/$(APP_NAME)|' $(LOCAL_DESKTOP)
	@# Icon= stays the theme name; the icon is installed into hicolor above so
	@# lookup resolves it the same way the .deb-installed one does.
	-update-desktop-database $(HOME)/.local/share/applications 2>/dev/null || true
	-gtk4-update-icon-cache -q -t -f $(HOME)/.local/share/icons/hicolor 2>/dev/null || true
	@echo "Done! You can now launch Agent Terminal from your menu."

UNINSTALL_ARGS ?=
uninstall:
	@if [ -x "$(LOCAL_BIN)/$(APP_NAME)" ] && "$(LOCAL_BIN)/$(APP_NAME)" --uninstall --help >/dev/null 2>&1; then \
		"$(LOCAL_BIN)/$(APP_NAME)" --uninstall $(UNINSTALL_ARGS); \
	else \
		echo "Removing $(LOCAL_BIN)/$(APP_NAME), its icon and desktop entry..."; \
		rm -f "$(LOCAL_BIN)/$(APP_NAME)" "$(LOCAL_ICON)" "$(LOCAL_DESKTOP)"; \
		echo "Your configuration and data were kept: ~/.config/agent-terminal, ~/.local/state/agent-terminal, ~/.cache/agent-terminal."; \
	fi

clean:
	@echo "Cleaning project..."
	cargo clean

test-deps:
	rustup component add llvm-tools-preview
	cargo install --locked cargo-nextest cargo-llvm-cov

.PHONY: $(TEST_HOME)
$(TEST_HOME):
	rm -rf $(TEST_HOME)
	mkdir -p -m 700 $(TEST_HOME)/config $(TEST_HOME)/data $(TEST_HOME)/state $(TEST_HOME)/cache

# The suite, each test in its own process (.config/nextest.toml).
test: $(TEST_HOME)
	$(DISPLAY_RUN) $(NEXTEST)

DISPLAY_PARTS ?= 0
DISPLAY_LOGS = $(QA_ARTIFACTS)/display-parts
BUILD_ARGS ?=
BUILD_FLAGS = --features% -F% --all-features --no-default-features --cargo-profile% --release -r --target% \
	--package% -p% --exclude% --lib --bins --bin% --tests --test --test=% --examples --example% --benches --bench%
# Builds once, then runs the display tests in parallel parts that never call cargo's build.
test-display: $(TEST_HOME)
	$(if $(filter $(BUILD_FLAGS),$(ARGS)),@echo "test-display: put build flags in BUILD_ARGS='...' instead of ARGS: $(filter $(BUILD_FLAGS),$(ARGS))" >&2; exit 2)
	$(BUILD_TESTS)
	env $(DISPLAY_ENV) python3 tools/display_parts.py --parts $(DISPLAY_PARTS) --home $(TEST_HOME) --logs $(DISPLAY_LOGS) \
		-- $(RUN_BUILT) $(ARGS) --run-ignored only --test-threads 1 --no-tests=pass

define BUILD_TESTS
mkdir -p $(DISPLAY_LOGS)
cargo nextest list --locked --workspace --all-targets $(BUILD_ARGS) --list-type binaries-only --message-format json \
	> $(DISPLAY_LOGS)/binaries.json
cargo metadata --locked --format-version 1 > $(DISPLAY_LOGS)/cargo.json
endef
RUN_BUILT = cargo nextest run --binaries-metadata $(DISPLAY_LOGS)/binaries.json --cargo-metadata $(DISPLAY_LOGS)/cargo.json \
	--profile $(NEXTEST_PROFILE)
CHANGED_RUN = env $(DISPLAY_ENV) python3 tools/changed_tests.py --parts $(DISPLAY_PARTS) --home $(TEST_HOME) \
	--logs $(QA_ARTIFACTS)/changed

.PHONY: build-tests clean-own check-changed test-changed test-guards
# Builds every test without running any.
build-tests:
	$(BUILD_TESTS)

# Removes what was built from this repository's own packages and keeps the dependencies.
clean-own:
	cargo clean $(foreach package,$(APP_NAME) agent-core agent-kit,-p $(package))

BASE ?= origin/master
# The tests of the code changed since the merge base with BASE, normal and display.
test-changed: $(TEST_HOME)
	python3 tools/changed_tests.py --base '$(BASE)'
	$(BUILD_TESTS)
	$(CHANGED_RUN) --base '$(BASE)' -- $(RUN_BUILT)

# The repository-wide tests, which every selection includes.
test-guards: $(TEST_HOME)
	$(BUILD_TESTS)
	$(CHANGED_RUN) --guards -- $(RUN_BUILT)

# What a pull request runs.
check-changed: lint test-qa test-changed

test-one: $(TEST_HOME)
	@test -n "$(T)" || { echo "usage: make test-one T=<test name> [ARGS=<nextest flags>]"; exit 2; }
	$(DOTENV_RUN) $(NEXTEST) --run-ignored all --test-threads 1 -E 'test($(T))'

CI_IMAGE ?= ubuntu:24.04
NEXTEST_VERSION ?= 0.9.150
CI_TAG = localhost/agent-terminal-ci
CONTAINER ?= $(shell command -v docker 2>/dev/null || command -v podman 2>/dev/null)
CI_TARGET_VOLUME = agent-terminal-ci-target-$(shell printf %s '$(CURDIR)' | cksum | cut -d' ' -f1)
CI_CARGO_VOLUME = agent-terminal-ci-cargo
define BUILD_CI_IMAGE
$(CONTAINER) build -t $(CI_TAG) --build-arg CI_IMAGE=$(CI_IMAGE) --build-arg NEXTEST_VERSION=$(NEXTEST_VERSION) \
	- < .config/ci.Containerfile
endef

SANDBOX_BINARIES = binary_id(agent-kit) + binary_id(agent-terminal::bin/agent-terminal)
SANDBOX_TESTS = test(/(^|::)merge_queue::/) + test(/::queue_agent_tests::/)
SANDBOX_ARCHIVER ?= cargo nextest archive
SANDBOX_ARCHIVE = target/sandbox-tests.tar.zst
SANDBOX_RIGHTS = --network none --user 1000:1000 --cap-drop ALL --security-opt no-new-privileges \
	--security-opt seccomp=.config/sandbox-seccomp.json --security-opt systempaths=unconfined
ENGINE_ARGS ?=

.PHONY: test-sandbox
# Runs the merge queue's tests in a container where its sandbox must start; fails when it does not.
test-sandbox:
	@test -n "$(CONTAINER)" || { echo "test-sandbox needs a container engine: install docker or podman"; exit 2; }
	$(BUILD_CI_IMAGE)
	$(SANDBOX_ARCHIVER) --locked --workspace --all-targets -E '$(SANDBOX_BINARIES)' --archive-file $(SANDBOX_ARCHIVE)
	box=$$($(CONTAINER) create --init $(SANDBOX_RIGHTS) $(ENGINE_ARGS) -w '$(CURDIR)' \
		-e AGENT_TERMINAL_SANDBOX_REQUIRED=1 -e LLVM_PROFILE_FILE=/dev/null \
		-e GIT_CONFIG_NOSYSTEM=1 -e GIT_CONFIG_GLOBAL=/dev/null $(CI_TAG) \
		cargo-nextest nextest run --archive-file /tests.tar.zst --no-fail-fast --hide-progress-bar \
			-E '$(SANDBOX_TESTS)') || exit; \
	trap '$(CONTAINER) rm -f '$$box' >/dev/null; rm -f $(SANDBOX_ARCHIVE)' EXIT; \
	tar -C / --exclude='$(CURDIR:/%=%)/target' --exclude='$(CURDIR:/%=%)/fuzz/target' --exclude='$(CURDIR:/%=%)/.git' \
		--exclude='$(CURDIR:/%=%)/.env' -cf - '$(CURDIR:/%=%)' | $(CONTAINER) cp - $$box:/ \
		&& $(CONTAINER) cp $(SANDBOX_ARCHIVE) $$box:/tests.tar.zst \
		&& $(CONTAINER) start -a $$box

.PHONY: test-ci ci-clean
# Runs the tests matching T in a container that stands for CI's, on a copy of the read-only source.
test-ci:
	@test -n "$(T)" || { echo "usage: make test-ci T=<test name> [CI_IMAGE=<image>] [ARGS=<nextest flags>]"; exit 2; }
	@test -n "$(CONTAINER)" || { echo "test-ci needs a container engine: install docker or podman"; exit 2; }
	$(BUILD_CI_IMAGE)
	$(CONTAINER) run --rm --init --security-opt label=disable \
		-v "$(CURDIR):/src:ro" -v $(CI_TARGET_VOLUME):/target -v $(CI_CARGO_VOLUME):/usr/local/cargo/registry \
		-e CARGO_TARGET_DIR=/target -e T -e ARGS $(CI_TAG) \
		sh -c 'tar -C /src --exclude=./target --exclude=./fuzz/target --exclude=./.git --exclude=./.env -cf - . \
			| tar --no-same-owner -xf - && { make test-one NEXTEST_PROFILE=ci || exit $$?; } \
			&& { grep -qs "<testcase" target/nextest/ci/junit.xml || { echo "test-ci: no test matched T=$$T" >&2; exit 4; }; }'

# Removes the image and the volumes test-ci made for this folder.
ci-clean:
	@test -n "$(CONTAINER)" || { echo "ci-clean needs a container engine: install docker or podman"; exit 2; }
	-$(CONTAINER) volume rm $(CI_TARGET_VOLUME) $(CI_CARGO_VOLUME)
	-$(CONTAINER) image rm $(CI_TAG)

test-gdb: $(TEST_HOME)
	@test -n "$(T)" || { echo "usage: make test-gdb T=<test name>"; exit 2; }
	env GSK_DEBUG=renderer $(DISPLAY_RUN) $(NEXTEST) --run-ignored all -E 'test($(T))' \
		--debugger "gdb -batch -return-child-result -ex 'handle SIGPIPE nostop noprint' -ex run \
		-ex bt -ex 'x/4i \$$pc' -ex 'info symbol \$$pc' -ex 'info sharedlibrary' --args"

BENCH_PROFILE ?= measure
bench: $(TEST_HOME)
	@test -n "$(T)" || { echo "usage: make bench T=<test name> [BENCH_PROFILE=dev]"; exit 2; }
	$(DOTENV_RUN) $(NEXTEST) --cargo-profile $(BENCH_PROFILE) --no-capture --ignore-default-filter \
		--run-ignored all -E 'test($(T))'

STRESS_COUNT ?= 30
test-stress: $(TEST_HOME)
	@test -n "$(T)" || { echo "usage: make test-stress T=<test name> [N=<runs>]"; exit 2; }
	$(DISPLAY_RUN) $(NEXTEST) --retries 0 --no-fail-fast --stress-count $(or $(N),$(STRESS_COUNT)) \
		--hide-progress-bar --status-level fail --final-status-level fail -E 'test($(T))'

# A recorded session under faults chosen from N seeds, from seed FROM on; prints each failing seed.
.PHONY: test-faults
test-faults: $(TEST_HOME)
	FAULT_SEEDS=$(or $(N),1000) FAULT_FROM=$(or $(FROM),1) $(DISPLAY_RUN) $(NEXTEST) --no-capture \
		-E 'test(session_keeps_every_rule_under_the_faults_of_each_seed)'

# The QA scripts' own unit tests (package smoke, live-smoke checks): no network, no quota.
test-qa:
	python3 -m unittest discover -s tests/qa -p 'test_*.py'

# Checks the latest release of AGENT (claude or codex) against the app's adapters.
.PHONY: agent-release
agent-release:
	python3 tests/qa/agent_release.py $(AGENT)

.PHONY: delegation-proof
DELEGATION_PROOF_ARGS ?= $(PROOF_ARGS)
delegation-proof:
	python3 tests/qa/delegation_proof.py $(DELEGATION_PROOF_ARGS)

.PHONY: delegation-smoke
DELEGATION_BINARY ?= target/debug/agent-terminal
delegation-smoke:
	python3 tests/qa/delegation_smoke.py $(DELEGATION_BINARY)

.PHONY: lint-docs
lint-docs:
	@! git ls-files --cached --others docs plans | grep -v -E '^docs/(releases/v[0-9]+\.[0-9]+\.[0-9]+\.md|screenshots/[^/]+\.(png|jpe?g|webp|svg)|delegation/user-guide\.md|multi-agent-environment-review\.md|(antigravity|building|configuration|features|install|reference|troubleshooting|walkthrough)\.md)$$' | grep . | sed 's/^/not allowed in the repository: /' | grep . >&2 || { echo "plans, reports and reviews never go in this repo; docs/ holds only releases, screenshots and user guides"; exit 1; }

.PHONY: lint-comments
lint-comments:
	python3 tools/comment_rule.py

lint: lint-docs lint-comments
	cargo fmt --all -- --check
	cargo clippy --locked --workspace --all-targets -- -D warnings
	cargo check --locked --no-default-features

# The whole suite, as a release runs it.
check: lint test test-display test-qa

# The same two runs instrumented. COVERAGE_FLOOR only ever goes up.
coverage: $(TEST_HOME)
	cargo llvm-cov clean --workspace
	$(DISPLAY_RUN) cargo llvm-cov nextest --no-report --locked --workspace --all-targets --profile $(NEXTEST_PROFILE)
	$(DISPLAY_RUN) cargo llvm-cov nextest --no-report --locked --workspace --all-targets --profile $(NEXTEST_PROFILE) \
		--run-ignored only --test-threads 1
	cargo llvm-cov report --workspace --html --output-dir $(QA_ARTIFACTS)/coverage
	cargo llvm-cov report --workspace --lcov --output-path $(QA_ARTIFACTS)/coverage/lcov.info
	cargo llvm-cov report --workspace --summary-only --fail-under-lines $(COVERAGE_FLOOR)

hooks:
	git config core.hooksPath .githooks
	@echo "Pre-commit hook on: fmt and clippy run before each commit."

ifeq ($(filter bump-version bum-version release,$(firstword $(MAKECMDGOALS))),$(firstword $(MAKECMDGOALS)))
  BUMP_ARGS := $(wordlist 2,$(words $(MAKECMDGOALS)),$(MAKECMDGOALS))
  $(eval $(BUMP_ARGS):;@:)
endif

BUMP_OPTION ?= $(or $(BUMP_ARGS),patch)

bump-version bum-version:
	@python3 packaging/bump-version.py "$(BUMP_OPTION)"

release: bump-version
	@python3 -c '\
import re, pathlib, subprocess; \
v = re.search(r"^version\s*=\s*\"([^\"]+)\"", pathlib.Path("Cargo.toml").read_text(), re.M).group(1); \
print(f"\nCutting release v{v}..."); \
subprocess.run(["git", "add", "Cargo.toml", "Cargo.lock", f"docs/releases/v{v}.md"], check=True); \
subprocess.run(["git", "commit", "-m", f"chore(release): cut {v}"], check=True); \
subprocess.run(["git", "tag", "-a", f"v{v}", "-m", f"Release v{v}"], check=True); \
print(f"\nSuccessfully cut release v{v}!"); \
print("To publish to CI and repository:"); \
print(f"  git push origin master && git push origin v{v}"); \
'
