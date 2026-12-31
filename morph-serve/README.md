# morph-serve

Library and HTTP service for browser-based Morph repo inspection. Powers both `morph serve` (multi-repo hosted service) and `morph visualize` (single-repo quick look).

## Usage

```bash
morph serve                                       # serve current repo at http://127.0.0.1:8765
morph serve --repo team=/path/to/repo             # named multi-repo mode
morph serve --org-policy org-policy.json          # apply org-level policy
morph serve --port 0                            # let the OS choose a free port

morph visualize                                   # alias: single-repo quick view
morph visualize /path/to/repo --port 3000         # explicit path + port
```

Open the printed URL in a browser. Keep the listener on loopback. The
inspector exposes prompt and tool data to anyone who can reach it.
See [security and privacy](../docs/SECURITY.md).

## What you see

- **History** lets you switch branches and follow parents, Git IDs and measurement evidence.
- **Prompts** show authored snapshots, recorded instructions and comparisons with each parent.
- **Runs** show turn IDs, pending work, capture gaps and links to commits in this history.
- **Traces** support local search inside tool payloads, event type filters and a full JSON download.
- **Browse object** accepts an object ID for raw inspection.

## API

All repo-scoped endpoints live under `/api/repos/{name}/...`.

| Endpoint | Method | Returns |
|----------|--------|---------|
| `/api/repos` | GET | List of configured repos with summary stats |
| `/api/repos/{repo}/summary` | GET | Repo summary: head, branches, commit/run counts |
| `/api/repos/{repo}/branches` | GET | Branch listing with current branch |
| `/api/repos/{repo}/commits` | GET | First-parent history with evidence links. Pass `?branch=NAME` for another local branch. |
| `/api/repos/{repo}/commits/{hash}` | GET | Full commit detail with behavioral status |
| `/api/repos/{repo}/prompts/{hash}` | GET | Ordered prompt list. Use `?recorded=true` for conversations. |
| `/api/repos/{repo}/prompt-diff/{from}/{to}` | GET | Ordered prompt changes, optionally with `?recorded=true` |
| `/api/repos/{repo}/runs` | GET | Run listing with session, turn, revision and local queue state |
| `/api/repos/{repo}/runs/{hash}` | GET | Run detail with agent, environment, metrics |
| `/api/repos/{repo}/traces/{hash}` | GET | Trace events |
| `/api/repos/{repo}/pipelines/{hash}` | GET | Pipeline graph, provenance, attribution |
| `/api/repos/{repo}/objects/{hash}` | GET | Raw object JSON |
| `/api/repos/{repo}/annotations/{hash}` | GET | Annotations on a target |
| `/api/repos/{repo}/policy` | GET | Effective policy (repo + org merged) |
| `/api/repos/{repo}/gate/{hash}` | GET | Gate check result for a commit |
| `/api/org/policy` | GET/POST | Organization-level policy |

Backward-compatible single-repo endpoints (`/api/log`, `/api/runs`, `/api/object/{hash}`, `/api/graph`) route to the default repo.

The single-page app is embedded in the binary via `include_str!`; no separate static directory at runtime.
