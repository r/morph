# Server setup

This guide is for the person who sets up a Morph remote: a place that
machines `morph push` to and `morph fetch` from. To use an existing
one, see [MULTI-MACHINE.md](MULTI-MACHINE.md).

A Morph remote holds Morph's record (commits, sessions, metrics). It
does not replace your git host; code still goes through git.

A Morph server is an SSH-reachable host with a **bare repository** on
disk and the `morph` binary on the SSH user's `$PATH`. There is no
daemon and no port other than SSH. The wire protocol is JSON over an
SSH session, served by the hidden `morph remote-helper` subcommand.

---

## 1. Prerequisites

- Linux or macOS.
- `sshd`, reachable by the clients.
- A user account whose login shell can run `morph`.
- The `morph` binary: `brew tap r/morph && brew install morph`, or
  `cargo install --path morph-cli` from this repository. Keep the
  server at least as new as the clients.

```bash
morph --version
# morph X.Y.Z (built ...)
```

The server needs no agent integration and no `morph-mcp`.

---

## 2. Create the bare repository

```bash
ssh you@server
mkdir -p ~/repos/myproject.morph
morph init --bare ~/repos/myproject.morph
```

A bare repository has no working tree, no `.morph/` wrapper and needs
no git repository. Its files live directly at the path:

```
~/repos/myproject.morph/
├── config.json          # repo_version, agent.instance_id, "bare": true, policy
├── objects/             # content-addressed object store
├── refs/                # branch tips
├── prompts/  runs/  traces/  evals/   # per-type indexes
```

Push only to bare repositories. The `.morph` suffix is a convention.

---

## 3. Grant SSH access

`morph push` and `morph fetch` run this on the server:

```bash
ssh user@server morph remote-helper --repo-root /abs/path/to/myproject.morph
```

So push rights are a normal SSH login:

1. Add the user's public key to `~/.ssh/authorized_keys`.
2. Make sure their login finds `morph` (install it system-wide, set
   `PATH` in the shell rc, or have the client set `MORPH_REMOTE_BIN`
   to the absolute path on the server).
3. Give them write access to the bare repository directory.

To restrict a key to one repository, pin the command:

```
command="morph remote-helper --repo-root /home/morph/repos/myproject.morph",no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty ssh-ed25519 AAAA... alice@laptop
```

Whatever that key asks for, sshd runs the remote helper for that
repository instead.

Anyone with access can read every pushed session. See
[SECURITY.md](SECURITY.md).

---

## 4. Server-side policy

Policy is the `"policy"` object in the bare repository's `config.json`.
`morph init --bare` writes a strict default: `required_metrics` is
`["tests_total", "tests_passed"]`. It has no effect on pushes until you
list a branch in `push_gated_branches`.

```json
{
  "required_metrics": ["pass_rate"],
  "thresholds": {
    "pass_rate": 1.0,
    "mean_latency_ms": 500
  },
  "directions": {
    "pass_rate": "maximize",
    "mean_latency_ms": "minimize"
  },
  "merge_policy": "dominance",
  "push_gated_branches": ["main"],
  "default_eval_suite": null,
  "ci_defaults": {},
  "exempt_origins": []
}
```

Edit the object in `config.json`.

UNVERIFIED: `morph policy set policy.json`, `morph gc` and
`morph upgrade` run from inside a bare repository. The CLI looks for a
`.morph/` directory (`get_store` in `morph-cli/src/main.rs`); only
`remote-helper` resolves a bare layout. Test on your version before
you rely on them.

| Field | What it does |
|---|---|
| `required_metrics` | Names that must be present in a commit's metrics for the gate to pass |
| `thresholds` | Per-metric floor (or ceiling, by direction) |
| `directions` | `"maximize"` (default) or `"minimize"` per metric |
| `default_eval_suite` | Suite hash that certification falls back to |
| `merge_policy` | `"dominance"` (default) or `"none"`; read by `morph merge` on clients |
| `ci_defaults` | Free-form metadata stamped onto certifications |
| `push_gated_branches` | Branches whose pushed tip must pass the gate before the ref moves. Empty means no gate |
| `exempt_origins` | Commit origins the gate lets through without metrics, for example `"git-hook"` |

Each `push_gated_branches` entry is a branch-name pattern without the
`refs/heads/` prefix:

- `*` matches zero or more characters other than `/`. `release/*`
  matches `release/v1.0` but not `release/v1/hotfix`.
- `?` matches one character other than `/`.
- Anything else is literal.

```json
"push_gated_branches": ["main", "release/*", "hotfix/*"]
```

On `morph push origin main` the helper:

1. Checks that every object reachable from the new tip is present.
2. If the branch is gated, checks the new tip against the policy.
3. Writes the ref only if both pass.

A failure reaches the client as a `morph push` error with the reasons.

A commit mirrored from a plain `git commit` has no metrics. With the
policy above it is rejected on a gated branch until someone certifies
it (`morph certify`) or commits with `morph commit` and a test command.

---

## 5. Protocol handshake

Every connection starts with:

```
client → {"op": "Hello"}
server → {"version": "X.Y.Z", "protocol_version": 1, "repo_version": "0.5"}
```

- `protocol_version` is `MORPH_PROTOCOL_VERSION` in
  `morph_core::ssh_proto`. A client with a different value stops with
  `IncompatibleRemote`.
- `repo_version` is the on-disk store version.
- `version` is the server binary's version. It is informational.

To inspect the server side by hand:

```bash
echo '{"op":"Hello"}' | morph remote-helper --repo-root /abs/path/to/bare
```

---

## 6. Several repositories on one host

Each bare repository is independent and has its own policy:

```
~/repos/
  alpha.morph/
  beta.morph/
```

```bash
morph remote add alpha you@server:repos/alpha.morph
morph remote add beta  you@server:repos/beta.morph
```

---

## 7. Backup

A bare repository is a directory of files. Copy it:

- `rsync -a ~/repos/myproject.morph/ backup-host:/.../`
- `tar czf myproject-$(date +%F).morph.tgz ~/repos/myproject.morph`
- A filesystem snapshot (ZFS, Btrfs).

To restore, put the directory back. A client that has fetched also
holds every object reachable from the branches it tracks.

---

## 8. Upgrades

Upgrade the server before the clients. If a release changes
`MORPH_PROTOCOL_VERSION`, older clients get `IncompatibleRemote` until
they upgrade.

```bash
ssh you@server morph --version
ssh you@server grep repo_version repos/myproject.morph/config.json
```

---

## 9. Troubleshooting

**Clients see "failed to spawn ssh"**
A client-side error: their `ssh` (or `MORPH_SSH`) could not reach the
host.

**Clients see "Incompatible remote: remote protocol_version=N, local protocol_version=M"**
Client and server speak different protocol versions. Upgrade the older
side.

**`push gate failed for branch 'main'`**
The gate rejected the commit. The message says which check failed. The
client certifies the commit (`morph certify --metrics-file ...`) and
pushes again, or pushes to a branch that is not gated.

**Disk usage**
Traces are the largest objects. Garbage collection never removes
recorded sessions (runs, traces, prompts, annotations); it removes
only commits, trees, file blobs, pipelines and artifacts that no ref
reaches. To remove a session, use `morph forget`
([SECURITY.md](SECURITY.md)).

**Who pushed what**
Every commit has `author` (person) and `morph_instance` (machine).
`morph show <hash>` on a client prints both.

---

## 10. Code references

- SSH session handler: `morph remote-helper --repo-root <path>`
  (`morph-cli/src/remote_helper.rs`)
- Wire protocol: `morph-core/src/ssh_proto.rs`
- Closure check: `morph-core/src/sync.rs::verify_closure`
- Push gate: `morph-core/src/policy.rs::enforce_push_gate`
- Bare repository helpers: `morph-core/src/repo.rs::resolve_morph_dir`, `is_bare`
