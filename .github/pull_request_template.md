<!--
Thanks for contributing. The title follows Conventional Commits, e.g.
"fix(approvals): a late Always answer allows once". See CONTRIBUTING.md.
Fill in every section that applies and delete the ones that don't. Leave no placeholder text behind.
-->

## Why

<!-- The problem or need, from the user's side: what was wrong, missing or slow, and who it affects.
Link the issue so it closes on merge. -->

Fixes #

## What changed

<!-- What a user or a maintainer will notice, one bullet per change. Name new settings, shortcuts,
commands, events, store schema or config keys exactly. -->

-

## How it works

<!-- The approach, and anything a reviewer should look at closely: a tricky path, a trade-off, an
alternative you ruled out and why. Point at the files or functions to start from. -->

## How it was tested

<!-- What you ran and what you checked by hand, precise enough that a reviewer can repeat it. -->

- [ ] `make check-changed` passes (lint and the tests of the changed code, as this pull request
  runs; the whole suite runs on master after the merge and must be green before a release)
- [ ] Added or updated tests (a bug fix includes a test that fails without it)
- New or changed tests: <!-- name them, e.g. `restore::tests::refuses_a_moved_tree` -->
- Checked by hand: <!-- steps, and the result you saw. Live GUI checks run in an isolated session:
  `dbus-run-session -- ./target/debug/agent-terminal` -->

### Evidence

<!-- Proof the checks ran on this head commit, not an earlier one. Paste the end of the output
(the summary line with the counts), not the whole log, and mask anything secret. -->

<details>
<summary><code>make check-changed</code> on <!-- short commit hash --></summary>

```text
paste the last lines here, ending with the test summary
```

</details>

- CI run: <!-- link, once it has run -->

## Screenshots

<!-- Required for any visible change: a new window, dialog, row, setting, icon or wording.
Before and after for a change, after alone for something new, or a short recording for motion and
focus. Show the light and dark schemes when colours change, and high contrast or a larger text
scale when the change touches them. The display tests save what they capture under
target/qa-artifacts/screenshots. Images must be your own captures (see CONTRIBUTING.md). -->

| Before | After |
| --- | --- |
|  |  |

## Risk and rollback

<!-- What could break, and for whom: migrations, stored data, config compatibility, new processes,
anything that reaches the user's git state, files outside the app's own folders or the network.
Say how to back the change out, and whether a downgrade still reads what this version writes. -->

## Documentation

- [ ] User-facing changes are documented (README, `docs/`, the delegation guide, screenshots)
- [ ] Release notes need an entry for this <!-- one line a user would read in `docs/releases/` -->
- [ ] AGENTS.md updated if an architectural rule, invariant or module boundary changed

## Checklist

- [ ] The change is focused, and anything bigger than a small fix was discussed in an issue first
- [ ] No new runtime dependency, network request or blocking call on the main thread
- [ ] Anything persisted, handed off or injected into a prompt goes through `agent_core::redact`
- [ ] No `.unwrap()`/`.expect()` on runtime paths
- [ ] New UI has an accessible name, keyboard access and a visible focus ring

## Follow-ups

<!-- Work left out of this pull request on purpose, and known limitations. Link issues. -->

## AI assistance

<!--
Delete this section if you used no AI tools. Otherwise, name the tools and say what they did
(e.g. "Claude Code wrote the first draft of the parser; I rewrote the error handling and wrote
the tests"). You must understand and be able to explain every line. See CONTRIBUTING.md.
-->
