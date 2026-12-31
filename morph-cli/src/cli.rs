//! CLI command definitions (clap derive).

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "morph")]
#[command(about = "Version prompts and audit agent sessions alongside Git")]
#[command(version = long_version())]
#[command(after_help = GROUPED_OVERVIEW)]
pub struct Cli {
    #[arg(short, long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

fn long_version() -> &'static str {
    const V: &str = concat!(
        env!("CARGO_PKG_VERSION"),
        " (built ",
        env!("MORPH_BUILD_DATE"),
        ")"
    );
    V
}

/// Grouped subcommand overview rendered after clap's auto-generated
/// alphabetical list. Clap's top-level `Subcommand` derive does not
/// expose a heading mechanism, so we hand-craft the categories here.
/// New users use this to find the day-one happy path; the full
/// alphabetical list above remains the source of truth.
const GROUPED_OVERVIEW: &str = "\
COMMANDS BY GROUP:

  ESSENTIAL:        init, status, prompt, session, add, commit, log, diff, branch, checkout, merge
  REMOTES:          clone, remote, push, fetch, pull, sync
  EVALS & METRICS:  eval, certify, gate, policy, merge-plan, comparison
  SESSIONS:         session record --messages - --json, session status, session events, inspect
  AUDIT:            prompt log, prompt show HEAD, prompt diff HEAD~1, show, head, identify, refs
  ANNOTATIONS:      annotate, annotations
  ADVANCED:         pipeline, hash-object, rollup, files, config, tag, stash,
                    revert, install-hooks, reference-sync, upgrade, gc, forget, version
  INTEGRATIONS:     setup, visualize, serve

Run `morph <command> --help` for detail on any command.
";

#[derive(clap::Subcommand)]
pub enum Command {
    /// Set up Morph in a git repository.
    ///
    /// Initialize a Morph repository alongside a Git repository.
    /// `morph init` always sets up reference mode (Morph wraps Git;
    /// `.morph/` is excluded from Git via `.git/info/exclude`; the
    /// post-commit hook mirrors every `git commit` into a Morph
    /// commit). When `path` isn't a Git working tree, the command
    /// asks interactively whether to run `git init` for you;
    /// `--git-init` and `--no-git-init` make that decision explicit
    /// for scripts and CI.
    Init {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Create a bare repository at `path` (no working tree, no
        /// `.morph/` wrapper, no Git requirement). Use this on a
        /// server you intend to `morph push` to via SSH. Mutually
        /// exclusive with the working-tree flags.
        #[arg(long, conflicts_with_all = ["solo", "git_init", "no_git_init"])]
        bare: bool,
        /// Skip writing the default policy for test fixtures.
        #[arg(long, hide = true)]
        no_default_policy: bool,
        /// Enable Solo hooks to check incoming scores on plain Git merges.
        /// Fast-forwards skip Git's merge-commit hooks.
        #[arg(long)]
        solo: bool,
        /// Run `git init` first when `path` is not a Git working
        /// tree. Skips the interactive prompt — useful for scripts
        /// and CI that need a non-interactive `morph init` to
        /// succeed in a fresh directory. Mutually exclusive with
        /// `--no-git-init`.
        #[arg(long, conflicts_with = "no_git_init")]
        git_init: bool,
        /// Refuse to run `git init` even when `path` is not a Git
        /// working tree. Errors immediately with the recipe instead
        /// of prompting. Mutually exclusive with `--git-init`.
        #[arg(long, conflicts_with = "git_init")]
        no_git_init: bool,
        /// Do not set up agent session capture. By default `morph
        /// init` installs the Claude Code capture hooks (local scope,
        /// invisible to git) when the project already has a `.claude/`
        /// directory or a `CLAUDE.md`.
        #[arg(long)]
        no_agent_capture: bool,
    },
    /// Mirror git commits Morph has not seen (the post-commit hook runs this).
    ///
    /// Mirror the current Git HEAD into a Morph commit. Invoked by
    /// the installed post-commit hook after every `git commit`; you
    /// can also run it manually to recover from a missed sync.
    /// Errors when there's no Git working tree alongside the morph
    /// repo. The created Morph commit has `morph_origin =
    /// "git-hook"` and empty inline metrics — late certification
    /// (`morph certify`) attaches evidence afterwards.
    #[command(name = "reference-sync")]
    ReferenceSync {
        /// Walk git log from `init_at_git_sha` (inclusive) to HEAD and
        /// mirror every git commit not yet represented in morph. Used
        /// by repos where the post-commit hook is missing or was
        /// disabled while git history grew.
        #[arg(long)]
        backfill: bool,
        /// Recover selected pending runs for an unmirrored Git HEAD after a missed hook.
        #[arg(
            long = "session",
            value_name = "RUN",
            value_delimiter = ',',
            conflicts_with = "backfill"
        )]
        sessions: Vec<String>,
        /// Bind consecutive Git commits through HEAD to ordered runs. Read a JSON array
        /// of {git_sha,sessions} from a file or "-" for stdin, oldest commit first.
        #[arg(long,value_name="FILE",conflicts_with_all=["sessions","backfill"])]
        bindings: Option<PathBuf>,
        /// Print the mirror hash, Git SHA, counts and any confirmed bindings.
        #[arg(long)]
        json: bool,
    },
    /// Install or refresh the git hooks.
    ///
    /// Idempotently (re-)install reference-mode git hooks. Skips
    /// hooks that already match the canonical script; refuses to
    /// clobber a hook with foreign content. The `--solo` /
    /// `--stowaway` flags also flip the repo's submode (PR 10):
    /// Stowaway (the default) installs four passive observers, Solo
    /// adds the active `pre-merge-commit` gate. Errors when this
    /// morph repo isn't sitting next to a `.git/` (reference mode is
    /// the only mode in v0.40+; bare repos don't host a working tree
    /// and don't need hooks).
    #[command(name = "install-hooks")]
    InstallHooks {
        /// Switch to Solo submode and install the `pre-merge-commit`
        /// hook so plain `git merge` is gated against dominance.
        /// Mutually exclusive with `--stowaway`.
        #[arg(long, conflicts_with = "stowaway")]
        solo: bool,
        /// Switch back to Stowaway submode (the default) and remove
        /// the `pre-merge-commit` hook so plain `git merge` is no
        /// longer gated. Mutually exclusive with `--solo`.
        #[arg(long, conflicts_with = "solo")]
        stowaway: bool,
    },
    /// Internal: dispatch a git hook event into the corresponding
    /// morph handler. Installed hook stubs in `.git/hooks/` exec
    /// `morph hook <event>` so the per-event logic lives in the
    /// binary, not in shell scripts. Hidden from `--help`; users
    /// shouldn't call it directly.
    ///
    /// Events:
    ///   - `post-commit`: mirror HEAD to morph (PR 2 behavior).
    ///   - `post-checkout`: advance morph HEAD when git switches
    ///     branch. Args: `<prev> <new> <flag>`.
    ///   - `post-rewrite`: re-mirror after `amend`/`rebase` and
    ///     flag old commits as rewritten. Args: `<command>`
    ///     (`rebase`|`amend`); reads stdin pairs.
    #[command(name = "hook", hide = true)]
    Hook {
        /// Hook event name (e.g. `post-commit`). Anything not on the
        /// supported list returns a non-zero exit so misbehaving
        /// stubs are caught instead of silently swallowed.
        event: String,
        /// Positional args git passes to the hook. Forwarded
        /// verbatim to the per-event handler.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Record an agent session from the agent's own lifecycle hook.
    /// Reads the hook's JSON payload on stdin and stores the part of
    /// the session transcript Morph has not seen yet. `morph setup
    /// claude-code` installs the hook; you do not call this by hand.
    ///
    /// Silent, and always exits 0 so it can never break the agent: a
    /// failure goes to `.morph/hooks/logs/capture.log`. Outside a Morph
    /// repository it does nothing. Hidden from `--help`: it is plumbing
    /// for hooks, like `morph hook`.
    #[command(hide = true)]
    Capture {
        /// The agent whose hook is calling.
        #[arg(value_enum)]
        agent: CaptureAgent,
        /// Report failures on stderr with a non-zero exit, and print
        /// the recorded run hash. For debugging and tests.
        #[arg(long)]
        strict: bool,
    },
    /// Print the version and build date.
    ///
    /// Print version + build metadata. Like `--version` but also
    /// supports `--json` for scripts and CI smoke tests.
    Version {
        /// Emit a JSON object with `version`, `build_date`,
        /// `protocol_version`, and the supported repo schema
        /// versions. Useful for release pipelines that need to
        /// confirm the binary's identity programmatically.
        #[arg(long)]
        json: bool,
    },
    /// Clone a Morph repository from a local path or SSH URL.
    ///
    /// Initializes a fresh repo at `destination`, configures the
    /// source as `origin`, fetches every branch, and checks out
    /// the default branch. Equivalent to `morph init` +
    /// `morph remote add origin <url>` + `morph fetch origin` +
    /// `morph branch --set-upstream origin/<branch>` +
    /// `morph checkout <branch>` in one step.
    Clone {
        /// Source URL or path: `ssh://user@host/path`,
        /// `user@host:path`, or a local filesystem path.
        url: String,
        /// Destination directory. Defaults to the basename of `url`
        /// with any trailing `.morph` stripped.
        destination: Option<PathBuf>,
        /// Branch to check out. Defaults to the remote's HEAD when
        /// readable (filesystem remotes) or `main` otherwise.
        #[arg(long)]
        branch: Option<String>,
        /// Create a bare clone (no working tree, no `.morph/`
        /// wrapper). Useful for setting up a new server from an
        /// existing repo.
        #[arg(long)]
        bare: bool,
    },
    /// Show, compare and recover the prompts that produced a change
    Prompt {
        #[command(subcommand)]
        sub: PromptCmd,
    },
    /// Pipeline operations
    Pipeline {
        #[command(subcommand)]
        sub: PipelineCmd,
    },
    /// Show sessions waiting for the next commit, drift from git, and evidence gaps
    Status {
        /// Emit a structured JSON envelope instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// List all tracked and new files in the working directory
    Files {
        /// Emit a JSON array of `{path, status, hash}` entries.
        #[arg(long)]
        json: bool,
    },
    /// Stage files (runs `git add`; plain git works too)
    Add {
        #[arg(default_value = ".")]
        paths: Vec<PathBuf>,
    },
    /// Commit and attach selected runs. Stages the whole tree unless --staged is set.
    Commit {
        /// Measurement protocol, fixtures, environment and units as JSON. Use - for stdin.
        #[arg(long, value_name = "FILE")]
        measurement: Option<PathBuf>,
        #[arg(short, long)]
        message: String,
        #[arg(long)]
        pipeline: Option<String>,
        #[arg(long)]
        eval_suite: Option<String>,
        #[arg(long)]
        metrics: Option<String>,
        #[arg(long)]
        author: Option<String>,
        /// Hash of a `Run` to attach as evidence. The commit
        /// inherits the run's `observed_metrics`, provenance,
        /// `evidence_refs`, `env_constraints`, and contributors.
        /// Pairs with `morph eval run` (which prints the hash on
        /// stdout) for the spec-first eval-driven workflow.
        /// `--metrics` (when also passed) wins over the run's
        /// metrics map.
        #[arg(long)]
        from_run: Option<String>,
        /// Attach only these pending runs in order. Repeat or comma-separate hashes.
        #[arg(
            long = "session",
            value_name = "RUN",
            value_delimiter = ',',
            conflicts_with = "no_sessions"
        )]
        sessions: Vec<String>,
        /// Skip automatic attachment. An explicit --from-run still contributes its run.
        #[arg(long)]
        no_sessions: bool,
        /// Commit the current Git index without auto-staging the entire worktree.
        #[arg(long)]
        staged: bool,
        /// Allow a commit even when policy-required metrics are missing.
        #[arg(long)]
        allow_empty_metrics: bool,
        /// Comma-separated acceptance-case ids this commit
        /// introduces. Stored as an `introduces_cases`
        /// annotation; surfaced by merge plans for case
        /// provenance. Pass `""` to suppress auto-detection
        /// (which otherwise diffs the new suite against HEAD's).
        #[arg(long)]
        new_cases: Option<String>,
        /// Skip the configured test and automatic reuse of a recent evaluation run.
        #[arg(long)]
        no_auto_run: bool,
        /// Skip the configured test. A fresh saved result can still be used.
        #[arg(long)]
        no_test: bool,
        /// Force the configured `commit.test_command` to re-run even
        /// when the most recent `morph eval run` breadcrumb is still
        /// fresh. Useful when an external state change (env var,
        /// fixture refresh) means the cached metrics no longer
        /// reflect reality but the commit's HEAD + index haven't
        /// moved.
        #[arg(long)]
        rerun: bool,
        /// Output structured JSON instead of human-readable summary
        #[arg(long)]
        json: bool,
        /// Compatibility option. Prompt-only commits already allow an unchanged Git tree.
        #[arg(long)]
        allow_empty_commit: bool,
    },
    /// Print a commit, session or other object as JSON.
    ///
    /// Show a stored Morph object (commit, run, trace, etc.) as pretty JSON.
    /// Accepts a full hash, hash prefix (≥4 hex chars), `HEAD`, a branch
    /// name, or a tag name.
    Show { hash: String },
    /// Show commit history.
    ///
    /// Show commit history. Accepts `HEAD`, branches, tags, or hashes.
    /// Defaults to short hashes so output stays scannable; pass
    /// `--full-hash` to restore the long form.
    Log {
        #[arg(default_value = "HEAD")]
        ref_name: String,
        /// Limit the number of commits shown (newest first).
        #[arg(short = 'n', long, value_name = "N")]
        max_count: Option<usize>,
        /// One commit per line: `<short>  <message subject>`.
        #[arg(long)]
        oneline: bool,
        /// Print full 64-char hashes instead of the 8-char short form.
        #[arg(long)]
        full_hash: bool,
        /// Emit a JSON array of commit objects.
        #[arg(long)]
        json: bool,
    },
    /// Show the current HEAD commit (branch, hash, message, author, timestamp).
    Head {
        /// Emit a JSON envelope instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// Resolve a ref or hash prefix to a full hash and object type.
    ///
    /// Resolve any revision (ref / hash / prefix) to the full hash and
    /// the type of object it points at. Useful for scripts that need
    /// to know "what does HEAD mean right now?".
    Identify {
        /// Revision to resolve. Accepts the same forms as `morph show`.
        revision: String,
        /// Emit a JSON envelope instead of just the hash.
        #[arg(long)]
        json: bool,
    },
    /// Create or list branches
    Branch {
        name: Option<String>,
        /// Configure the branch's upstream tracking ref, e.g.
        /// `--set-upstream origin/main`. Used by `morph sync`.
        #[arg(long, value_name = "REMOTE/BRANCH")]
        set_upstream: Option<String>,
        /// Emit a JSON envelope listing every branch and the current one.
        #[arg(long)]
        json: bool,
    },
    /// Switch branch or detach to a commit
    Checkout { ref_name: String },
    /// List, show, record and export agent sessions.
    ///
    /// Record and inspect agent sessions (Phase 4.1, v0.46+:
    /// user-facing namespace for what's stored internally as a Run
    /// pointing at a Trace). Folds in `list`, `show`, `record`,
    /// `import`, and `export` operations. Phase 4.3 (v0.48+) removed
    /// the old `morph run` namespace; the JSON-ingest path that used
    /// to be `morph run record <run.json>` lives on as
    /// `morph session import`.
    Session {
        #[command(subcommand)]
        sub: SessionCmd,
    },
    /// Run tests through Morph and manage the eval suite
    Eval {
        #[command(subcommand)]
        sub: EvalCmd,
    },
    /// Preview merge requirements
    MergePlan {
        branch: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        retire: Option<String>,
    },
    /// Merge a branch through git and check its test metrics.
    ///
    /// Flow:
    ///   morph merge <branch>             # start a merge
    ///   morph merge --continue           # finalize after resolving conflicts
    ///   morph merge --abort              # discard an in-progress merge
    ///   morph merge resolve-node <id> --pick ours|theirs|base
    ///                                    # pick a side for one pipeline-node conflict
    ///
    /// Resolve named prompt conflicts with --pipeline before merging.
    /// Supply --metrics and --measurement to check the merged result.
    /// Without result scores Morph checks the incoming branch.
    Merge {
        /// Measurement protocol, fixtures, environment and units as JSON. Use - for stdin.
        #[arg(long, value_name = "FILE")]
        measurement: Option<PathBuf>,
        /// Branch to merge into HEAD. Omit when using `--continue`
        /// or `--abort`.
        branch: Option<String>,

        /// Finalize an in-progress merge. Reads `MERGE_HEAD`,
        /// `MERGE_MSG`, and the staging index, then creates the
        /// merge commit. Errors out if any unmerged paths or
        /// pipeline-node conflicts remain.
        #[arg(long = "continue", conflicts_with_all = ["abort", "branch"])]
        cont: bool,

        /// Discard an in-progress merge. Restores the working tree
        /// to `ORIG_HEAD` and clears `MERGE_*` state. Errors when
        /// no merge is in progress.
        #[arg(long, conflicts_with_all = ["cont", "branch", "message", "pipeline", "metrics", "eval_suite", "retire", "retire_reason"])]
        abort: bool,

        /// Override the merge commit message. Requests a merge commit for a fast-forward.
        #[arg(short, long)]
        message: Option<String>,
        /// Override the selected pipeline or supply a resolved named prompt snapshot.
        #[arg(long)]
        pipeline: Option<String>,
        /// Eval suite hash override. Optional in every form.
        #[arg(long)]
        eval_suite: Option<String>,
        /// Observed metrics for the merged result, as a JSON object.
        /// Checks the supplied result against surviving scores on both parents.
        #[arg(long)]
        metrics: Option<String>,
        /// Override the commit author for this merge.
        #[arg(long)]
        author: Option<String>,
        /// Comma-separated list of metric names to retire from the
        /// dominance check. Useful when the pipeline's contract
        /// genuinely changed.
        #[arg(long)]
        retire: Option<String>,
        /// Record a reason with the retired metrics and merge author.
        #[arg(long)]
        retire_reason: Option<String>,

        /// Subcommand-style operations on an in-progress merge.
        #[command(subcommand)]
        sub: Option<MergeCmd>,
    },
    /// Rollup (squash) commits: one new commit from base to tip
    Rollup {
        base_ref: String,
        tip_ref: String,
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Manage named remotes
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
    /// Push a branch to a remote repository
    Push { remote: String, branch: String },
    /// Fetch branches from a remote into remote-tracking refs
    Fetch { remote: String },
    /// Pull: fetch from remote + fast-forward local branch
    Pull {
        remote: String,
        branch: String,
        /// On divergence, start a merge instead of erroring out.
        /// Mirrors `git pull --no-ff` ergonomics — you'll resolve any
        /// conflicts and run `morph merge --continue`.
        #[arg(long)]
        merge: bool,
        /// Use this pipeline for a divergent merge after resolving prompt conflicts.
        #[arg(long, requires = "merge", value_name = "HASH")]
        pipeline: Option<String>,
    },
    /// Bring the current branch up to date with its Morph upstream.
    ///
    /// Fetch + pull --merge (or fast-forward) the current branch's
    /// configured upstream. Configure the upstream once with
    /// `morph branch --set-upstream origin/main`, then run
    /// `morph sync` from any session to bring the branch up to date.
    Sync {
        /// Optional branch name. Defaults to the current branch.
        branch: Option<String>,
        /// Use this pipeline for a divergent merge after resolving prompt conflicts.
        #[arg(long, value_name = "HASH")]
        pipeline: Option<String>,
    },
    /// Read or write a configuration value in `.morph/config.json`.
    ///
    /// Supported keys: `user.name`, `user.email`, `commit.test_command`.
    ///
    /// Forms:
    ///   morph config <key> <value>     # set
    ///   morph config <key>             # get (prints value, empty + exit 1 if unset)
    ///   morph config --get <key>       # explicit get (same as positional get)
    Config {
        /// Dotted key, e.g. `user.name`.
        key: String,
        /// New value. If absent, prints the current value.
        value: Option<String>,
        /// Explicit "get" form for parity with `git config --get`.
        #[arg(long)]
        get: bool,
    },
    /// List all refs (local branches and remote-tracking refs)
    Refs {
        /// Emit a JSON envelope instead of `<hash>\t<name>` lines.
        #[arg(long)]
        json: bool,
    },
    /// Certify a commit using externally produced metrics.
    ///
    /// Provide metrics via `--metrics-file <path>` (JSON file) or
    /// `--metrics '<json>'` (inline JSON object). Exactly one of
    /// the two is required; specifying both is an error.
    Certify {
        /// Measurement protocol, fixtures, environment and units as JSON. Use - for stdin.
        #[arg(long, value_name = "FILE")]
        measurement: Option<PathBuf>,
        /// Inline JSON object of metric name → number, e.g.
        /// `--metrics '{"acc":0.95,"tests_passed":42}'`.
        #[arg(long, conflicts_with = "metrics_file")]
        metrics: Option<String>,
        /// Path to a JSON file containing a metric name → number map.
        #[arg(long)]
        metrics_file: Option<PathBuf>,
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        eval_suite: Option<String>,
        #[arg(long)]
        runner: Option<String>,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Audit observed scores, their sources and the fixed comparison for a merge.
    Comparison {
        #[arg(default_value = "HEAD")]
        revision: String,
        /// Emit the complete evidence record.
        #[arg(long)]
        json: bool,
    },
    /// Check whether a commit satisfies the project's behavioral policy
    Gate {
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage repository behavioral policy
    Policy {
        #[command(subcommand)]
        sub: PolicyCmd,
    },
    /// Attach an annotation to an object
    Annotate {
        target_hash: String,
        #[arg(short, long)]
        kind: String,
        #[arg(short, long)]
        data: String,
        #[arg(long)]
        sub: Option<String>,
        #[arg(long)]
        author: Option<String>,
    },
    /// List annotations on an object.
    ///
    /// List annotations on an object. The target accepts `HEAD`, branches,
    /// tags, full hashes, or hash prefixes.
    Annotations {
        target_hash: String,
        #[arg(long)]
        sub: Option<String>,
        /// Emit a JSON envelope listing every annotation.
        #[arg(long)]
        json: bool,
    },
    /// Read a Morph object from JSON, store it, print its content hash
    HashObject { path: PathBuf },
    /// Set up session recording for an agent (claude-code, cursor, opencode, aoe)
    #[cfg(feature = "cursor-setup")]
    Setup {
        #[command(subcommand)]
        sub: SetupCmd,
    },
    /// Compare two commits and show file-level changes
    Diff {
        old_ref: String,
        #[arg(default_value = "HEAD")]
        new_ref: String,
        /// Emit a JSON envelope: `{from, to, changes: [{status, path}]}`.
        #[arg(long)]
        json: bool,
    },
    /// Create, list, or delete tags
    Tag {
        name: Option<String>,
        #[arg(short, long)]
        delete: bool,
        /// When listing, emit a JSON envelope instead of `<name> <hash>` lines.
        #[arg(long)]
        json: bool,
    },
    /// Stash staged changes
    Stash {
        #[command(subcommand)]
        sub: StashCmd,
    },
    /// Create a new commit that undoes a previous commit's changes
    Revert {
        commit: String,
        #[arg(long)]
        author: Option<String>,
    },
    /// Upgrade the repo store to the latest version
    Upgrade,
    /// Permanently remove a recorded session, trace or prompt.
    ///
    /// Permanently retire a `Run`, `Trace`, or prompt `Blob` from
    /// the local store and (optionally) propagate the retirement
    /// to a configured morph remote. Refuses to forget commits,
    /// trees, blobs (other than prompts), pipelines, eval suites,
    /// artifacts, trace rollups, or annotations — those carry
    /// structural meaning the version-control DAG depends on.
    ///
    /// The deletion writes an immutable `Tombstone` object so the
    /// act of forgetting remains auditable even though the
    /// original bytes are gone. The merge gate treats any
    /// `evidence_ref` that resolves to a tombstone as "no claim"
    /// rather than a hard error.
    ///
    /// **What forget does NOT cover:**
    /// - **Already-fetched copies on other laptops.** A teammate
    ///   who pulled the trace before the `morph forget --remote`
    ///   push still has it. Their next `morph fetch` from the
    ///   remote will apply the tombstone, but data on disk before
    ///   the fetch is theirs to delete.
    /// - **Partial redaction.** Forget is whole-object only; you
    ///   cannot edit out a single secret while keeping the rest
    ///   of the trace.
    /// - **Forgetting commits.** Tearing a commit out of the DAG
    ///   would silently break parent chains; refused.
    Forget {
        /// Hash (or 4-char prefix) of the run / trace / prompt
        /// blob to retire.
        hash: String,
        /// Free-text reason recorded with the tombstone. Best
        /// practice: short and audit-friendly — "leaked db
        /// password; rotated", "PII captured by accident".
        #[arg(long)]
        reason: Option<String>,
        /// Forget even when the named hash appears in some
        /// commit's `evidence_refs`. Without this flag, forget
        /// refuses and lists the referencing commits so the
        /// operator can audit the impact first. Forced forgets
        /// leave the merge gate to read those references as
        /// "no claim" and emit a one-line warning.
        #[arg(long)]
        force: bool,
        /// Morph remote to propagate the deletion to. The
        /// tombstone object lands locally first, then the next
        /// `morph push <remote>` ships it. The remote applies
        /// the tombstone on receipt, and any teammate who
        /// subsequently runs `morph fetch <remote>` will pull
        /// the tombstone and scrub their own copy.
        #[arg(long)]
        remote: Option<String>,
        /// Print what would be forgotten without mutating the
        /// store. Useful for previewing the impact (referencing
        /// commits, tombstone reason) before committing to it.
        #[arg(long)]
        dry_run: bool,
        /// Skip the interactive `type 'forget' to confirm`
        /// prompt. Required for non-TTY callers (scripts, CI).
        #[arg(long)]
        yes: bool,
    },
    /// Hidden JSON-RPC server for SSH-driven sync. Spawned by
    /// `SshStore` over `ssh user@host morph remote-helper
    /// --repo-root <path>`. Reads one JSON request per line from
    /// stdin, writes one JSON response per line to stdout. Exits 0
    /// on EOF.
    #[command(name = "remote-helper", hide = true)]
    RemoteHelper {
        #[arg(long)]
        repo_root: PathBuf,
    },
    /// Remove orphaned snapshot data (never recorded sessions)
    Gc,
    /// Read recorded agent sessions.
    ///
    /// Inspect recorded sessions (Run + Trace pairs). Phase 3
    /// (v0.45+) consolidated the older `morph trace`, `morph tap`,
    /// and `morph traces` namespaces into this single one;
    /// Phase 4.2 (v0.47+) removed the old commands.
    Inspect {
        #[command(subcommand)]
        sub: InspectCmd,
    },
    /// Browse this repository in a browser
    #[cfg(feature = "visualize")]
    #[command(name = "visualize")]
    Visualize {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value = "8765")]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        interface: String,
    },
    /// Serve one or more repositories as a JSON API and browser UI
    #[cfg(feature = "visualize")]
    Serve {
        #[arg(long = "repo", value_name = "NAME=PATH")]
        repos: Vec<String>,
        #[arg(long, default_value = "8765")]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        interface: String,
        #[arg(long)]
        org_policy: Option<PathBuf>,
    },
}

/// Agents whose lifecycle hooks `morph capture` understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum CaptureAgent {
    ClaudeCode,
}

/// Which Claude Code settings file receives the capture hooks. The
/// names are Claude Code's own scope names.
#[cfg(feature = "cursor-setup")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ClaudeScope {
    /// `.claude/settings.local.json`: you, in this project. Kept out
    /// of git, so teammates see nothing.
    #[default]
    Local,
    /// `.claude/settings.json`: everyone who clones the project.
    Project,
    /// `~/.claude/settings.json`: you, in every project. Capture runs
    /// only where a `.morph/` exists.
    User,
}

#[derive(clap::Subcommand)]
pub enum MergeCmd {
    /// Pick a side for a single pipeline-node conflict surfaced by
    /// `morph merge <branch>`. `--pick` accepts `ours`, `theirs`,
    /// or `base`. The chosen node is written into
    /// `.morph/MERGE_PIPELINE.json`; once every conflict is
    /// resolved, finalize with `morph merge --continue`.
    ResolveNode {
        /// Pipeline-node id (matches `pipeline.graph.nodes[*].id`).
        node: String,
        /// Side to pick: `ours`, `theirs`, or `base`.
        #[arg(long)]
        pick: String,
    },
}

/// The single `morph inspect` namespace for browsing recorded
/// sessions (Run + Trace pairs) and exporting them as evaluation
/// cases. Introduced in Phase 3 (v0.45) and the only spelling since
/// Phase 4.2 (v0.47); the predecessors `morph trace`, `morph tap`,
/// and `morph traces` were removed in v0.47.
#[derive(clap::Subcommand)]
pub enum InspectCmd {
    /// Repo-wide aggregate: total runs / traces / events, event-kind
    /// counts, model and agent histograms, recording issues.
    Summary {
        /// Emit a JSON envelope with the summary fields.
        #[arg(long)]
        json: bool,
    },
    /// Browse recent traces with structured summaries (newest first).
    Recent {
        /// Maximum number of traces to show.
        #[arg(long, default_value = "20")]
        limit: usize,
        /// Output JSON instead of human-readable.
        #[arg(long)]
        json: bool,
    },
    /// Show every recorded event, including tool inputs, results and errors.
    /// A run includes model, agent and trace ID. Use `recent` for summaries.
    Show {
        /// Run hash, trace hash, or `all`.
        hash: String,
    },
    /// Diagnose recording quality: surfaces missing prompts,
    /// truncated responses, malformed agent metadata. Defaults to
    /// every run when no hash is given.
    Diagnose {
        /// Run hash to diagnose. Default: `all`.
        #[arg(default_value = "all")]
        run_hash: String,
    },
    /// Export traces as evaluation cases (JSON).
    Export {
        /// Export mode: prompt-only, with-context, agentic.
        #[arg(long, default_value = "with-context")]
        mode: String,
        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
        /// Filter by model name (substring match).
        #[arg(long)]
        model: Option<String>,
        /// Filter by agent id (substring match).
        #[arg(long)]
        agent: Option<String>,
        /// Only include runs with at least N steps.
        #[arg(long)]
        min_steps: Option<usize>,
    },
    /// Detailed statistics for a single trace (event kinds,
    /// payload-key histogram, prompt / response length stats).
    Stats {
        /// Trace hash.
        trace_hash: String,
    },
    /// Preview how a run would be exported (labeled sections).
    Preview {
        /// Run hash.
        run_hash: String,
        /// Export mode to preview: prompt-only, with-context, agentic.
        #[arg(long, default_value = "agentic")]
        mode: String,
    },
    /// Show the task structure JSON: phase, scope, target
    /// files / symbols, task_goal, verification_actions.
    Task {
        /// Run hash (or trace hash).
        hash: String,
    },
    /// Show the target file/function context for replay or eval
    /// generation.
    Target {
        /// Run hash (or trace hash).
        hash: String,
    },
    /// Show the final artifact produced by the agent (function /
    /// file / patch summary).
    Artifact {
        /// Run hash (or trace hash).
        hash: String,
    },
    /// Show changed / preserved / restored semantic summaries.
    Semantics {
        /// Run hash (or trace hash).
        hash: String,
    },
    /// Show verification commands / tests / demo steps recorded for
    /// the run.
    Verification {
        /// Run hash (or trace hash).
        hash: String,
    },
}

#[derive(clap::Subcommand)]
pub enum StashCmd {
    Save {
        #[arg(short, long)]
        message: Option<String>,
    },
    Pop,
    List,
}

#[cfg(feature = "cursor-setup")]
#[derive(clap::Subcommand)]
pub enum SetupCmd {
    /// Install Cursor hooks, MCP config, and rules
    Cursor {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Install OpenCode MCP config, AGENTS.md, and recording plugin
    Opencode {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Record every Claude Code session in this project. Installs
    /// lifecycle hooks that call `morph capture claude-code`; no MCP
    /// server and no agent instructions are needed.
    #[command(name = "claude-code")]
    ClaudeCode {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Settings file to write the hooks into.
        #[arg(long, value_enum, default_value_t)]
        scope: ClaudeScope,
        /// Also register the `morph-mcp` server in `.mcp.json`, so the
        /// agent can query and commit through Morph tools.
        #[arg(long)]
        mcp: bool,
    },
    /// Install Agent of Empires (`aoe`) integration: per-repo
    /// `.agent-of-empires/config.toml` with morph lifecycle hooks +
    /// sandbox env/volume entries, a baked-image Dockerfile reference,
    /// AGENTS.md guidance, and (by default) per-agent recording for any
    /// of cursor/opencode/claude-code that AoE may launch.
    Aoe {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Per-agent integrations to install. Repeatable. One of:
        /// cursor, opencode, claude-code. If unspecified, all three are
        /// installed (so morph recording works no matter which agent
        /// AoE launches via `aoe add`).
        #[arg(long = "agent")]
        agent: Vec<String>,
        /// Skip per-agent delegation entirely. Only the AoE-glue layer
        /// is written.
        #[arg(long)]
        skip_agents: bool,
        /// Don't seed `[sandbox].extra_volumes` with bind-mount entries
        /// for the host morph binaries. Use this when you've baked
        /// morph + morph-mcp into a custom sandbox image (see the
        /// `Dockerfile.morph-aoe` template).
        #[arg(long)]
        no_bind_mount: bool,
        /// Don't write `.agent-of-empires/Dockerfile.morph-aoe`.
        #[arg(long)]
        no_dockerfile: bool,
    },
}

/// User-facing wrapper around what the storage
/// layer calls a Run+Trace pair. Subsumes the most common
/// `morph run` and `morph inspect export` operations under a single
/// `morph session` namespace.
#[derive(clap::Subcommand)]
pub enum SessionCmd {
    /// List pending turns or find which commits carry a specific receipt.
    Status {
        #[arg(value_name = "RUN")]
        run: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List recorded sessions (was `morph run list`).
    List {
        /// Emit a JSON envelope listing every session hash.
        #[arg(long)]
        json: bool,
    },
    /// Show one session's metadata (was `morph run show`). Pass
    /// `--with-trace` to also print the recorded prompt/response
    /// events.
    Show {
        hash: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        with_trace: bool,
    },
    /// Stream events in recorded order, one JSON object per line.
    Events {
        #[arg(value_name = "RUN")]
        run: String,
        /// First event position, starting at zero.
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Stop after this many events. Omit to read to the end.
        #[arg(long)]
        limit: Option<std::num::NonZeroUsize>,
        /// Emit one document with events and a nullable next_offset.
        #[arg(long)]
        json: bool,
    },
    /// Record a session. Pipe JSON to --messages - for arbitrary-length turns.
    /// Use --json for a receipt or read the run hash from stdout by default.
    Record {
        #[arg(long, required_unless_present = "messages")]
        prompt: Option<String>,
        #[arg(long, required_unless_present = "messages")]
        response: Option<String>,
        /// JSON array of {role, content, metadata?, timestamp?} messages or
        /// an object with messages and parameters. Use - to read JSON from stdin.
        #[arg(long, conflicts_with_all = ["prompt", "response"])]
        messages: Option<String>,
        #[arg(long)]
        model_name: Option<String>,
        #[arg(long)]
        agent_id: Option<String>,
        /// Join the recorded turn to a harness session.
        #[arg(long)]
        session_id: Option<String>,
        /// Stable ID in this agent session. Retrying the same delivery returns its original receipt.
        #[arg(long)]
        turn_id: Option<String>,
        /// Append a delta to the same turn. Revisions start at zero.
        #[arg(long)]
        revision: Option<u64>,
        /// Print a JSON receipt with the stored hashes.
        #[arg(long)]
        json: bool,
    },
    /// Import a pre-built Run JSON file, session stream or Suite export.
    /// Streams and folders are historical and leave the commit queue alone.
    Import {
        /// Path to a Run JSON file, a Suite morph folder, a .jsonl stream or - for stdin.
        run_file: PathBuf,
        /// Read a Morph session stream regardless of extension.
        #[arg(long, conflicts_with_all = ["artifact", "trace"])]
        jsonl: bool,
        /// Read a native Suite trace export with all indexed records including subagents.
        #[arg(long, conflicts_with_all = ["jsonl", "artifact", "trace"])]
        suite_native: bool,
        /// Optional Trace JSON file referenced by the Run.
        #[arg(long)]
        trace: Option<PathBuf>,
        /// Zero or more output artifacts to ingest as blobs.
        #[arg(long)]
        artifact: Vec<PathBuf>,
        /// Print a JSON receipt, or a list of receipts for an export folder.
        #[arg(long)]
        json: bool,
    },
    /// Export recorded sessions as portable JSONL or evaluation cases.
    Export {
        /// Export mode: jsonl, prompt-only, with-context, agentic
        #[arg(long, default_value = "with-context")]
        mode: String,
        /// Select a run for JSONL, repeat in transfer order.
        #[arg(long, value_name = "RUN", conflicts_with = "all")]
        run: Vec<String>,
        /// Explicitly export all local runs in JSONL.
        #[arg(long)]
        all: bool,
        /// Transfer sizes and common roles only, with no original IDs or text.
        #[arg(long)]
        metadata_only: bool,
        /// Output file (default: stdout)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
        /// Filter by model name (substring match)
        #[arg(long)]
        model: Option<String>,
        /// Filter by agent id (substring match)
        #[arg(long)]
        agent: Option<String>,
        /// Minimum number of steps required
        #[arg(long, default_value_t = 0)]
        min_steps: usize,
    },
}

#[derive(clap::Subcommand)]
pub enum EvalCmd {
    /// Record a metrics JSON file as an eval-result blob plus a Run.
    Record { file: PathBuf },
    /// Parse a captured stdout file from a test runner and emit the
    /// resulting metrics map. Composes with `morph eval record`,
    /// `morph commit --metrics`, and `morph_commit` MCP.
    FromOutput {
        /// Which runner produced the file. Defaults to `auto`,
        /// which sniffs based on content. Pass an explicit value
        /// when the output is ambiguous (e.g. mixed runners in CI).
        #[arg(long, default_value = "auto")]
        runner: String,
        /// Path to a file containing the runner's stdout (and
        /// optionally stderr). `-` reads from standard input.
        file: PathBuf,
        /// Also create a Run object pointing at HEAD with these
        /// metrics. The hash is printed on stdout so it composes
        /// with `morph commit --from-run <hash>`.
        #[arg(long)]
        record: bool,
    },
    /// Execute a test command, capture its output, parse metrics, and
    /// store a Run object linked to HEAD. Prints the run hash so the
    /// caller can `morph commit --from-run <hash>`.
    Run {
        /// Include process success, exit code, metrics, run and trace IDs as JSON.
        #[arg(long)]
        json: bool,
        /// Runner family to use for parsing. `auto` (default) sniffs
        /// from the command and output.
        #[arg(long, default_value = "auto")]
        runner: String,
        /// Working directory for the test command. Defaults to the
        /// repository root.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// The test command and its arguments. Use `--` to separate
        /// from `morph eval run`'s own flags, e.g.
        /// `morph eval run -- cargo test --workspace`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Ingest one or more YAML specs / cucumber
    /// `.feature` files as acceptance cases. Updates the repo's
    /// default suite (or `--suite <hash>`) by appending and deduping
    /// by case id.
    ///
    /// Replaces the older `morph eval add-case`. Prints the new suite
    /// hash on stdout so callers can pipe into
    /// `morph commit --eval-suite <hash>` if they don't want to use
    /// the policy default.
    Add {
        /// Files or directories to ingest. Directories are walked
        /// one level deep.
        paths: Vec<PathBuf>,
        /// Existing suite to extend. Defaults to
        /// `policy.default_eval_suite`. Pass `--no-default` to
        /// build a fresh suite.
        #[arg(long)]
        suite: Option<String>,
        /// Build a fresh suite even if the policy already has a
        /// default. Useful when starting over after a refactor.
        #[arg(long)]
        no_default: bool,
        /// Skip updating `policy.default_eval_suite`. By default
        /// the new suite hash is recorded so subsequent commits
        /// pick it up automatically.
        #[arg(long)]
        no_set_default: bool,
    },
    /// Print the contents of the default suite (or `--suite <hash>`)
    /// in human-readable form. Phase 4.1 (v0.46+) replaces the older
    /// `morph eval suite-show`.
    Show {
        /// Suite hash to inspect. Defaults to
        /// `policy.default_eval_suite`.
        #[arg(long)]
        suite: Option<String>,
        /// Emit JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// Walk the supplied directories, ingest every
    /// `*.yaml`/`*.yml`/`*.feature`, and replace the default suite
    /// with the result. Phase 4.1 (v0.46+) replaces the older
    /// `morph eval suite-from-specs`.
    Rebuild {
        /// One or more directories (or files) to ingest.
        paths: Vec<PathBuf>,
        /// Skip updating `policy.default_eval_suite`.
        #[arg(long)]
        no_set_default: bool,
    },
    /// Report behavioral evidence gaps in this repo, in
    /// the same form as the `morph_eval_gaps` MCP tool. Use this in
    /// stop-hooks to short-circuit a session that is about to
    /// commit without evidence.
    Gaps {
        /// Emit JSON for downstream tooling.
        #[arg(long)]
        json: bool,
        /// Exit non-zero when at least one gap is reported. Useful
        /// in CI / git hooks.
        #[arg(long)]
        fail_on_gap: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum PromptCmd {
    /// Store an ordered JSON array of {name, text} as an editable prompt pipeline.
    Write {
        /// Manifest file or - for stdin.
        #[arg(default_value = "-")]
        file: PathBuf,
        /// Include the ordered name and hash references.
        #[arg(long)]
        json: bool,
    },
    /// Three-way merge named prompt snapshots. Accepts pipeline or commit IDs.
    Merge {
        base: String,
        ours: String,
        theirs: String,
        /// Include exact text, order and unresolved conflicts.
        #[arg(long)]
        json: bool,
    },
    /// List commits with prompts on the first-parent history.
    Log {
        #[arg(default_value = "HEAD")]
        revision: String,
        #[arg(short = 'n', long)]
        max_count: Option<usize>,
        /// Include complete text and references for each prompt.
        #[arg(long)]
        json: bool,
    },
    /// Compare prompts by stable name when available, otherwise by position.
    Diff {
        #[arg(default_value = "HEAD~1")]
        from: String,
        #[arg(default_value = "HEAD")]
        to: String,
        /// Compare the original executions even for named snapshots.
        #[arg(long)]
        recorded: bool,
        #[arg(long)]
        json: bool,
    },
    Create {
        path: PathBuf,
    },
    Materialize {
        hash: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Show prompts from a commit (HEAD), pipeline, session, trace or prompt blob.
    /// For sessions, latest and latest~N, plain output defaults to the last prompt.
    Show {
        #[arg(default_value = "latest")]
        run_ref: String,
        #[arg(long)]
        run_upgrade: bool,
        /// Emit a named manifest that prompt write accepts.
        #[arg(long, conflicts_with_all = ["recorded", "json"])]
        manifest: bool,
        /// Read the original recorded prompts even for an authored snapshot.
        #[arg(long)]
        recorded: bool,
        /// Print every prompt in order, including repeats.
        #[arg(long)]
        all: bool,
        /// Emit every prompt with its source hash and available trace references.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum RemoteCmd {
    Add {
        name: String,
        path: PathBuf,
    },
    List {
        /// Emit a JSON envelope with every configured remote.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum PolicyCmd {
    /// Set up a policy with required test counts. Use --force to replace the relaxed policy.
    Init {
        /// Overwrite an existing policy. Without this flag, `init`
        /// is a no-op when a policy is already configured.
        #[arg(long)]
        force: bool,
    },
    Show,
    Set {
        file: PathBuf,
    },
    SetDefaultEval {
        hash: String,
    },
    /// Replace `policy.required_metrics` with the supplied list.
    /// Pass an empty list to disable the gate; existing thresholds
    /// and default-suite reference are preserved.
    RequireMetrics {
        metrics: Vec<String>,
    },
}

#[derive(clap::Subcommand)]
pub enum PipelineCmd {
    Create {
        path: PathBuf,
    },
    Show {
        hash: String,
    },
    IdentityHash,
    /// Store the ordered prompts in a recorded trace and print their pipeline hash.
    FromTrace {
        trace: String,
    },
    Extract {
        #[arg(long)]
        from_run: String,
    },
}
