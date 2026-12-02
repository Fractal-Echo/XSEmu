# Contributing to XSEmu

Thanks for helping. XSEmu gets far more pull requests than one maintainer can read carefully, so
these rules exist to make every PR **cheap to review and safe to merge**. A PR that ignores them
may be closed without a review, however good the code is.

AI tools are welcome (see [AI-assisted contributions](#ai-assisted-contributions)). The rules are
the same for code written by hand and by an agent.

## What a PR needs to be merged

XSEmu gets more pull requests than anyone can test by hand, most of them written with AI tools. So a
PR is merged only when it shows that it was tested and that it breaks nothing. These are checked
before anything else; a PR that does not meet them waits (or is closed after a week).

1. **The required check is green:** `Launcher` (build and tests on Windows and Linux).
2. **The suite ran**, with the counts in **Tested**: the launcher's `ctest --output-on-failure` and,
   when a script changed, `python3 -m unittest discover -s scripts -p 'test_*.py'`.
3. **No game data.** No file of a game package (archives, executables, video, audio banks, textures,
   `MicrosoftGame.config`, dumps) and no binary outside `tests/data/` or over 1 MB; `.gitignore` keeps
   the usual ones out.
4. **Up to date and reviewable:** it merges into `main` without conflicts, and keeps to the size and
   scope rules below. A PR that duplicates one already merged is closed.
5. **The map stays true:** a PR that adds, moves or removes a path updates the nearest `AGENTS.md`
   in the same PR: a Core crate's own (`core/crates/<crate>/AGENTS.md`) for a path inside it, the
   root [`AGENTS.md`](AGENTS.md) for any other.

The new XSEmu Core (`core/`, being rebuilt from scratch) adds its own merge rules here when it lands.

A test result that was not produced by a real run on the hardware named gets the PR closed.

## Before you start

1. **Search open PRs and issues first.** Several PRs have solved the same problem at once and all
   but one were closed. If someone is already on it, review or test their PR instead.
2. **Say what you are doing.** For anything bigger than a small fix, comment on the issue (or open
   one) with the plan in two or three lines before writing it. That avoids duplicate work and wasted
   effort on a direction the maintainer would not take.
3. **One problem per PR.** If you find a second bug while working, it gets its own PR.

## Pull requests: small and single-purpose

The smaller the PR, the faster it gets reviewed and merged.

- **One logical change per PR.** A fix, a feature, a refactor and a test-only change are four PRs,
  not one. "While I was here" changes go into a separate PR.
- **Size target: under ~400 changed lines**, not counting generated files and test data. Over ~800
  lines, the description must say why it cannot be split. Most large PRs can be split.
- **How to split** a large piece of work, in roughly this order:
  1. preparation that changes no behaviour (moving code, a new helper, a renamed type),
  2. new code behind a check or not yet called, with its tests,
  3. turning it on,
  4. diagnostics, logging and env-var switches, each on its own.
- **Stacked PRs** are fine when one change depends on another. Open each PR against `main`, say
  `Stacked on #N` at the top of the description, and make it clear which commits belong to this PR.
  Each PR in the stack must make sense when reviewed on its own.
- **No drive-by reformatting.** Format only the lines you change. Reformatting buries the real diff.
- **No unrelated churn:** no renames, reordering, comment rewrites or dependency bumps the change
  does not need.
- Keep the PR up to date by rebasing onto `main`, not by merging `main` into it.
- Open the PR as a **draft** until it builds, its tests pass and you have checked it yourself.

### PR description

Use this outline:

```markdown
<What changes and why, in a few sentences. Link the issue: "Fixes #N" / "Part of #N".>
<If it is stacked: "Stacked on #N; only the top commit belongs here.">

**What is in it**
- one bullet per commit or part, with the file it lives in

**Tested**
- hardware (GPU + driver, CPU), OS, debug/release
- commands run and their results, e.g. `ctest --output-on-failure`: 24 passed, 0 failed
- game and runner checked (if any), and what got better, with numbers if you have them

**Not tested**
- what you could not check, e.g. AMD / NVIDIA, the retail title, wave32-only GPUs

**AI use**
- none / which tool and model (e.g. Claude Code with Claude Opus 5.5), and for what (see below)
```

"Not tested" is required. An honest "not tested on AMD" is fine. A test you did not run listed as
passing is not, and gets the PR closed.

## Commits

History is merged with merge commits, so every commit on a PR ends up in `main`.

- **Scope prefix + outcome**, as in the existing history:
  ```
  Launcher: install Darner in VIctory-NVIDIA's place
  Scripts: fetch the pinned release over HTTPS only
  Release: publish the launcher only
  ```
  The prefix is the subsystem: `Launcher`, `Runners`, `Saves`, `Release`, `Scripts`, `CI`, `Tests`,
  `README`, `Docs`, `Issue templates`, and `Core` for the new XSEmu Core. Use one that exists already
  when it fits.
  No `fix:` / `feat(...)` style prefixes; this repo does not use Conventional Commits.
- Subject line of about 72 characters or less, saying what the change does, not "update file.rs" or
  "fix bug".
- The body (optional for small changes) says **why**, and anything a reviewer could not see from the
  diff: the root cause, what was measured, what was ruled out.
- **One logical change per commit.** Each commit builds and passes the tests on its own, so `git bisect`
  works.
- **No fixup commits in the final PR**: squash "fix review", "wip", "fmt", "oops" commits into the
  commit they fix before asking for review (`git rebase -i`, then force-push).
- Reference issues as `(#123)` in the subject or `Fixes #123` in the body.

## Tests

Add or change a test when the change touches logic: a bug fix gets a test that fails before the fix
and passes after it, and new behaviour gets a test that shows it working. Docs, comments, logging
and pure renames need no test.

- **Launcher tests** are Qt Test programs in `launcher/tests/` (`tst_*.cpp`), registered in
  `launcher/tests/CMakeLists.txt`. Tests that need a stand-in program use `fake-xsemu`
  (`launcher/tools/fake-xsemu`), or `fake-cargo` and the custom-runner tools beside the tests.
- **Script tests** are `scripts/test_*.py` (unittest).
- **Never commit game data**, console SDK headers or binaries, or output dumped from a game.
- Run the whole suite before opening the PR:
  ```sh
  cmake -S launcher -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug
  cmake --build build
  cd build && QT_QPA_PLATFORM=offscreen ctest --output-on-failure
  ```
  The launcher ships for Windows; CI builds and tests it on Windows and Linux. If you could not run
  the Windows half, say so in **Not tested**.

## Licence and provenance

XSEmu is **GPL-3.0-or-later**.

- Dependencies must be GPL-3.0-compatible (no GPL-2.0-only, no proprietary licences); the list
  is in `THIRD_PARTY.md`. New dependencies need a
  reason in the PR description; avoid them for a few lines of code.
- Code ported or adapted from another project needs a provenance note in the file (project, URL,
  licence) and an entry in `THIRD_PARTY.md` when it is new.
- Nothing from the console SDK: no headers, no binaries, no copied documentation.
- Generated files come with the script in `scripts/` that generates them, and the PR says how they
  were generated. Do not edit them by hand.
- Port behaviour from other emulators, not code. Code that is copied keeps its licence and
  provenance and gets a `THIRD_PARTY.md` entry.
- Nothing for decrypting or getting around DRM.

## Docs

- `README.md` tells users what works. Update it when your change makes something work (or stop
  working) for them.
- `AGENTS.md` is the map of the repository: every top-level folder, what it is for, where its tests
  live; each Core crate has its own beside its code. Keep the nearest one true in the same PR that
  changes a path.
- `HANDOFF.md` is the maintainer's status note. Do not rewrite it in a feature PR; if your change makes
  a statement in it wrong, point that out in the PR description.
- Everything in the repository (code, comments, commit messages, docs) is in English.

## Reviews and test reports

- Testing someone else's PR helps the most when it follows the **Tested / Not tested** outline above
  and names the exact commit tested. Post one comment and edit it when you rerun the tests; do not
  post a new comment for every run.
- **AI-written test reports are welcome** when they come from a real run: the exact commit, the
  hardware, the commands and their results. Say which tool and model wrote the report.
- **AI reviews:** check each point yourself, post only what you confirmed, and say that a tool helped.
- Reply to review comments in the thread, push the fix (squashed into the right commit), and mark the
  thread resolved only once it is addressed.

## AI-assisted contributions

You can use AI tools. In return:

- **You are the author and you are responsible.** You have read every line of the diff, you
  understand it, and you can answer questions about it without asking the tool again. "The AI wrote it"
  is not an answer in a review.
- **Disclose it** in the PR's **AI use** section: the tool, the model, and what it did (wrote the
  code, wrote the tests, wrote the description, only reviewed). A trailer in the commit naming the
  model, such as `Co-Authored-By: <model>` or `Assisted-by: <tool> (<model>)`, is welcome too.
- **The tests were run, not just written.** Results in the PR come from a run you did, on hardware
  you name.
- **A person opens the PR.** No PRs or issues opened by an unattended agent.
- **Keep the description short and true.** Leave out generated filler, marketing tone and claims
  nobody measured. A reviewer should be able to read the description in one minute.
- The same size and scope rules apply. An agent can write 2000 lines in an hour, and nobody can
  review that in an hour. Split it.

Agents working in this repository read [`AGENTS.md`](AGENTS.md), the map of the repository and the
rules above as instructions.
