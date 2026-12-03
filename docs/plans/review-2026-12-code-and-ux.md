# Code and UX review, December 2026

A sweep of the whole workspace (about 47,000 lines of Rust plus the hook
scripts) for accuracy, efficiency, testability, modularity, idiom and
reuse, followed by a review of what it is like to use Morph. This file
records the UX analysis and the findings that are **still open**. What
was fixed in the same change is in `CHANGELOG.md` under `[Unreleased]`.

Method: tool output first (tests, `clippy -D warnings`, a release-build
timing run), then three read-only reviewers over disjoint module sets,
then a failing test before each fix. Every finding below names a file
and a concrete failure. "Confirmed" means the code path was traced or
reproduced; nothing here is a style note.

## 1. UX analysis

### The position: Morph is a recorder beside git

The code already made this decision in v0.40: reference mode is the only
mode, `.morph/` is never in git, `morph commit` wraps `git commit`. The
product surface had not caught up. The README said "drop Git later if
you want to", the quickstart's first action was `morph commit`, and the
CLI describes itself as "Version control for transformation pipelines".

The use case to design for is: **a developer keeps using git and their
agent exactly as before, and a record appears.** Everything else
(metrics, the merge gate, remotes) is opt-in depth. Three consequences:

1. **No command in the daily loop.** If recording needs `morph commit`
   or an agent that remembers to call an MCP tool, it will be skipped.
   Capture has to hang off things that already happen: the agent's own
   lifecycle hooks and git's post-commit hook.
2. **Invisible to teammates.** Nothing tracked changes unless the team
   opts in.
3. **Git is the source of truth for the tree.** Morph should ask git
   what changed, not re-derive it.

### What this change did about it

- Capture is now a side effect. `morph capture claude-code` reads the
  transcript Claude Code already writes; `morph setup claude-code`
  installs four hook entries and nothing else. `morph init` does it
  unasked when the project already uses Claude Code.
- A plain `git commit` carries the sessions that led to it. Before, a
  hook-mirrored commit had `evidence_refs: null`, so the central promise
  ("what prompt produced this code?") held only for people who ran
  `morph commit --from-run <hash>`.
- The default install is local and excluded from git.
- Adopting Morph in an existing repository is cheap. The first commit
  after `morph init` took 5.07 s on this repository (156 commits) and
  left a 44 MB `.morph/` next to a 2.4 MB `.git/`, because it mirrored
  every old commit with a full tree snapshot. It now takes 0.28 s and
  4.3 MB. `morph status` no longer reports "147 unmirrored git commits"
  one second after `morph init`.
- README, install guide and `MORPH-AND-GIT.md` lead with the git loop.

### Open UX problems, most important first

1. **`morph status` nags a git-only user.** In a healthy repository with
   no eval setup it prints `warning: HEAD has no observed_metrics`,
   `N uncertified git-hook commits ... run morph certify`, and
   `Eval suite: 0 cases registered`. The default policy says metrics are
   optional, so these are not warnings. Recommendation: print them only
   when the policy requires metrics or an eval suite exists; otherwise
   one neutral line. Not changed here because existing specs pin the
   wording and the call is a product decision.
2. **The tagline and help text describe a different product.**
   `morph --help` opens with "Version control for transformation
   pipelines", then lists 48 commands in declaration order, plumbing
   first (`reference-sync`, `install-hooks`), each with its whole doc
   comment as one line. Recommendation: one-sentence `about` that says
   "records agent sessions and test evidence alongside git"; a blank
   line after the first sentence of every command doc so clap shows a
   short summary; hide `reference-sync`, `hash-object`, `prompt`,
   `pipeline`; order by the existing grouped overview.
3. **There is no one-step answer to "what produced this commit?"**
   The data is there (`morph show HEAD` prints `evidence_refs` hashes),
   but a user has to copy a hash into `morph inspect show`.
   Recommendation: `morph log` prints `sessions: 2 (claude-code)` per
   commit, and `morph show <commit> --sessions` (or `morph why <path>`)
   prints the prompts. Accept a git SHA wherever a Morph hash is
   accepted: the user knows git SHAs, not Morph hashes.
4. **`morph init` refuses when a git hook already exists.** A repository
   with its own `post-commit` hook gets "hook exists with foreign
   content; refusing to overwrite". With `core.hooksPath` set (husky,
   lefthook, pre-commit) the hooks install into `.git/hooks` where git
   never runs them, and nothing says so. For "alongside git" this is the
   main adoption blocker. Recommendation: resolve the hooks directory
   with `git rev-parse --git-path hooks`, and append one guarded line to
   an existing hook instead of refusing.
5. **Worktrees.** `.git` as a file is accepted by
   `is_git_working_tree`, then `.git/info`, `.git/hooks` and
   `MERGE_HEAD` are addressed as directories under it and fail. Agents
   increasingly work in worktrees. Same fix: ask git for the paths.
6. **Cursor and OpenCode still use the old capture path.** Their hooks
   re-read the whole transcript every turn (each Run repeats the session
   so far), stamp every event with the hook's run time, and need Python
   or an MCP call. The OpenCode plugin passes the whole conversation as
   one argv string and fails past the OS argument limit. They should
   move onto `morph_core::capture` the way Claude Code did:
   `morph capture cursor`, `morph capture opencode`.
7. **`morph status` is not `git status`.** It walks the tree itself
   with its own ignore rules. This change made it honour
   `.git/info/exclude`; it still ignores nested `.gitignore` files and
   the global excludes file, and it hashes every file. Recommendation:
   use `git status --porcelain=v1 -z` in reference mode, always.
8. **Two vocabularies.** The CLI says "session", the store and half the
   output say "run" and "trace" (`Morph activity: 1 run, 1 trace`,
   `=== Tap Repository Summary ===`). `morph session list` prints bare
   64-character hashes with no date, agent or prompt.
9. **Recorded prompts include whatever the agent saw.** Tool output is
   capped at 16 KiB per event but not scanned. A secret printed by a
   command is stored. `morph forget` handles it after the fact; a
   redaction pass at capture (for example on known token shapes) would
   handle it before. `docs/SECURITY.md` covers the model.

## 2. Open code findings

Ranked. Each was confirmed by reading the code and its callers unless
marked "plausible".

### Accuracy: the merge gate

1. `objmerge.rs:147` `merge_base` returns the first common ancestor an
   alternating BFS meets, not the lowest. On criss-cross history it can
   pick an older base: a change one side deliberately reverted is
   re-applied, or a fast-forward is reported as diverged.
2. `merge_flow.rs:611` `continue_merge` writes best-of-both-parents as
   the merge commit's `observed_metrics` without a run on the merged
   tree, then checks dominance against those same parents. The gate
   cannot fail, and the invented value becomes the bar for later merges.
3. **Fixed in 0.50.1.** `merge.rs:387` `check_parent_dominance` skipped every parent metric
   that is not in the union suite, and the default suite is empty. With
   both parents at `pass_rate=1.0`, `--metrics '{"pass_rate":0.1}'`
   passes. `continue_merge` uses a different rule, so the two gates
   disagree.
4. `merge_flow.rs:560` `--continue` blocks only on textual conflicts. A
   modify/delete conflict or a pipeline-node conflict is reported and
   then not enforced.
5. `merge_flow.rs:162` `start_merge` rewrites the working tree before it
   validates input or writes merge state. A bad `--retire` name leaves a
   merge in progress with no `MERGE_SUITE`; an I/O error leaves a
   half-written tree that `--abort` does not recognise.
6. `treemerge.rs:112` has no file-versus-directory detection: ours adds
   file `docs`, theirs adds `docs/readme.md`, and the tree gets two
   entries named `docs`.
7. `commit.rs:329,471,772,859`, `merge.rs:734`, `merge_flow.rs:721`: on
   a detached Morph HEAD these fall back to `heads/main`. (The git-hook
   path was fixed; these `morph`-driven paths were not.)
8. **Fixed in 0.50.1.** `reference.rs:1170` the Solo pre-merge gate
   compared each parent against the other, so merging the better branch
   was blocked.
9. `policy.rs:195,407` a threshold is checked only when the metric is
   present: `certify --metrics '{}'` passes a `pass_rate >= 0.9` policy.
10. `policy.rs:387` the server-side push gate exempts a commit by its
    own `morph_origin` field, which the pusher writes.

10a. **Fixed in 0.50.1, except the last item** (a conflicted
    `morph pull --merge`). Found during the documentation sweep, all on the git path that
    `morph merge` takes in a real repository (`run_reference_merge`):
    dominance is checked only when `--metrics` is passed
    (`main.rs:1363`); `morph eval add` builds suites with no metrics, so
    `check_parent_dominance` then skips every metric (parents at
    `pass_rate` 1.0 and 0.75 merged with `--metrics '{"pass_rate":0.25}'`
    and exit 0); `merge --continue` runs no dominance check;
    `merge_policy: "none"` is never read; and a conflicted
    `morph pull --merge` writes store-level merge state that
    `morph merge --continue` does not look for. In practice the merge
    gate does not gate today.

10b. The Solo hook can be stepped around in two ways that git itself
    offers: after a blocked merge, `git commit` completes it (git runs
    `pre-commit`, not `pre-merge-commit`), and a fast-forward runs no
    hook at all. A `pre-commit` check for an in-progress merge, and a
    `reference-transaction` hook for fast-forwards, would close them.
    `morph merge` is not affected.

### Accuracy: evidence

11. `record.rs:338`, `eval_parsers.rs:60` metrics come from whatever
    summary lines exist; the exit status is ignored. Three test binaries
    pass and the fourth fails to compile: `pass_rate=1.0`.
12. `eval_parsers.rs` an all-failing vitest or jest run yields an empty
    map; `go test` without `-v` yields empty or 0; `pytest -q` yields
    empty; ignored tests count against `pass_rate`. Prefer the runners'
    JSON output (`go test -json`, `jest --json`).
13. `revert.rs:32` the revert commit's tree is the reverted commit's
    parent tree, so reverting B in A→B→C also drops C.

### Accuracy: git and CLI

14. `morph-mcp/src/main.rs:450,551,573,1107,94` the MCP write tools
    never call git. `morph_commit` creates a Morph commit with no git
    commit behind it; `morph_checkout` rewrites the tree under git;
    `morph_init` installs no hooks. The CLI does all of this in
    `main.rs`. This is the largest structural defect: see section 3.
15. `main.rs:826` `morph commit` runs `git commit` before it validates
    `--eval-suite` and `--from-run`. A typo leaves a git commit with a
    bare mirror; a retry adds a second empty git commit. Same shape in
    `merge --continue` (`main.rs:1483`).
16. `reference.rs:623,693` mirroring walks first parents only and drops
    a git parent that has no mirror, so a non-fast-forward pull yields a
    one-parent merge that is never repaired.
17. `sync.rs:169,464` objects are transferred tip first while the walk
    treats "destination has X" as "destination has X's closure". An
    interrupted push makes every retry skip everything.
18. `store.rs` objects, refs, `index.json` and `config.json` are written
    with plain `fs::write`, and `fs_put` skips a path that exists. A
    crash mid-write leaves a truncated object that is never repaired.
    `tempfile::NamedTempFile::persist` is already a dependency.
19. `index.rs:87`, `repo.rs:327` read-modify-write with no lock. A git
    hook and an agent hook can run together; one update is lost. Ref
    writes have no compare-and-swap, on the server too.
20. `forget.rs:195` tombstone replay deletes `original_hash` with no
    kind check: a remote can make a fetch delete a commit or a tree.
21. `ssh_store.rs:254` the remote path reaches the remote shell
    unquoted. (The option-injection half was fixed.)
22. `morph-serve/src/handlers.rs:253` `POST /api/org/policy` has no
    authentication. (The CORS half was fixed.)
23. `working.rs:294` `working_status_against_git` returns an empty list
    when git fails, so a failed `git status` reads as a clean tree and a
    merge proceeds over local edits.
24. `setup.rs:464` `morph setup aoe` replaces a user's inline TOML table
    (`hooks = { ... }`) with an empty one.
25. `migrate.rs:160` objects are rewritten in `read_dir` order, not
    topologically; a `feature/x` branch aborts the migration midway.
26. `tap.rs:341` tool and file events before the first prompt are
    dropped; non-string tool input becomes `None`.

26a. Found during the documentation sweep:
    - `morph clone <remote> <dir>` (not bare) creates a working
      directory with `.morph/` and files but no `.git/`, the one place a
      standalone repository can still appear.
    - Each machine's mirror of the same git commit hashes differently
      (`morph_instance` and `morph_version` are in the commit), so
      `git pull` followed by `morph pull` reports `Diverged`.
    - `morph forget <run>` leaves the run's trace, and so the text, in
      the store. Forget the trace.
    - A `commit.test_command` run that exits non-zero leaves a
      breadcrumb that the next `morph commit` may reuse as fresh
      (seen once, not isolated).
    - `write_agents_md` skips an `AGENTS.md` that already has a Morph
      section, so a project set up before 0.50 keeps the old agent
      instructions.

### Efficiency

27. `reference.rs:554` every post-commit reads and parses every commit
    object to build the git-SHA→Morph-hash map, then re-reads every blob
    in the git tree. Measured steady state on this repository: 0.07 s
    per commit against 0.01 s without the hook. It grows with history
    and tree size. A persistent map plus `git diff-tree` for the changed
    blobs makes it O(change).
28. `.morph/` stores every blob as uncompressed JSON, per commit. After
    the history bound it is 4.3 MB here, and it grows by one tree
    snapshot per commit. In reference mode git already holds the tree:
    the mirror could store the git tree id instead of a second copy.
29. `annotate.rs:126` `list_annotations` decodes every annotation in the
    store per call, and is called once per commit by `log --json`,
    `gate_check`, `prepare_merge` and `pending_certifications`.
30. `ssh_store.rs:394` one round trip per `has`, `get` and `put`: a
    first push of 10,000 objects is about 20,000 round trips.
31. `morph-mcp`, `morph-serve`: every handler runs filesystem and
    subprocess work on an async worker; `spawn_blocking` is used
    nowhere. `morph_eval_run` blocks a runtime thread for the length of
    the test suite.
32. `morph-cli/build.rs:680` `rerun-if-changed=_always_rebuild` rebuilds
    the CLI on every cargo invocation, and a malformed spec YAML breaks
    `cargo build` of the binary, not just the tests.

### Reuse and idiom

33. Stringly typed fields: hashes (`Commit.parents`, `TreeEntry.hash`)
    and closed vocabularies (`direction`, `morph_origin`, `entry_type`,
    `merge_policy`, CLI `--mode`, `--pick`, `--runner`) are `String`.
    `"Minimize"` silently means maximize. `Hash` already serializes as
    hex, so typing the fields changes no bytes on disk; the CLI ones are
    `clap::ValueEnum`.
34. `MorphError::Serialization(String)` is the catch-all for a rejected
    push, a dirty tree, a missing git and a dominance failure, and
    `sync.rs` branches on `msg.contains("unsupported")`.
35. Hand-rolled where a declared dependency does it: three `walkdir`
    loops that `ignore::WalkBuilder` replaces (and which would fix
    nested `.gitignore`); `text3way.rs` shells out to `git merge-file`
    with three temp files per path where the `diffy` crate would remove
    the subprocess; `--metrics` JSON parsed in six places and `--retire`
    split in five where a clap `value_parser` does it once.
36. Duplication: about 30 read-modify-write helpers for `config.json`;
    22 raw `Command::new("git")` sites; four dominance comparisons with
    three different semantics; `cursor/*.sh` is a byte copy of
    `morph-cli/assets/cursor/hooks/*.sh`, kept in step by hand.
37. Dead code: `create_merge_commit`, `_full`, `_with_retirement` have
    no callers outside tests and carry the weakest of the three gates;
    `GixStore`.

### Testability

38. The wall clock, the environment and git are reached directly inside
    logic (`now_rfc3339_utc()` in every constructor, 22 git spawns), so
    commit hashes differ per run and the detached-HEAD, worktree,
    non-English-locale and git-failure branches cannot be unit tested.
39. `std::process::exit` sits inside `run_hook`, `run_merge` and about
    ten match arms, so that logic is reachable only through a spawned
    binary.
40. The generated spec harness sets `GIT_AUTHOR_*` but not
    `GIT_CONFIG_GLOBAL` or `HOME`: a developer's global
    `commit.gpgsign` or `core.hooksPath` changes the suite (plausible).

## 3. The one structural recommendation

`morph-cli/src/main.rs` is 4,700 lines, and its `main()` is a single
match of about 2,700. The commit, merge, branch, checkout and init
sequences that keep git and Morph in step live there, so the MCP server
re-implements each operation without the git half (finding 14), and the
two drift apart field by field.

Put one `morph_core::ops` layer under both front ends. Each operation
takes a request struct and returns a typed outcome with warnings and a
serializable view. Inside an operation, resolve and validate every input
before the first git subprocess (findings 5 and 15). The CLI and the MCP
server then parse input and render output, and nothing else. Three small
seams make the rest follow:

- a `Git` handle that owns the git directory, runs every command with
  `LC_ALL=C` and `-z`, and can be faked in tests (findings 16, 23, 38,
  and UX items 4 and 5);
- a `RepoConfig` loaded once and saved atomically under a repo lock
  (findings 18 and 19, and 30 duplicated helpers);
- one `MergeGate` with one dominance rule and typed `Direction`
  (findings 2, 3, 8, 9).

Suggested split of `main.rs` once the operations have moved:
`cmd/repo.rs` (init, clone, upgrade, gc, forget, config),
`cmd/reference.rs` (reference-sync, install-hooks, hook),
`cmd/commit.rs` (commit, add, status, revert, stash),
`cmd/history.rs` (log, show, head, identify, diff, refs, tag),
`cmd/branch.rs`, `cmd/merge.rs`, `cmd/remote.rs`, `cmd/eval.rs`
(eval, certify, gate, policy), `cmd/session.rs`, `cmd/serve.rs`.
