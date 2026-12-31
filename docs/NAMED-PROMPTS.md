# Editing and merging prompts

An ordinary recording has ordered user instructions. A prompt author or
harness that knows which instructions survive across versions can opt into
a named snapshot. Use a stable name for the same responsibility even as its
text and position change.

## Make a snapshot

```sh
pipeline=$(morph prompt write - <<'JSON'
[
  {"name":"upload/retry", "text":"Retry only timeouts.\n"},
  {"name":"upload/check", "text":"Test success, timeout and rejection."}
]
JSON
)
morph commit --pipeline "$pipeline" --staged -m "Specify retry behavior"
```

The input may also be a JSON file. `prompt write --json` returns a pipeline
ID and the ordered name and hash references. The command stores immutable
objects and leaves the index and branch alone. A name is a unique logical
path. Empty components, dot components, backslashes, control characters
and leading or trailing whitespace are rejected. Morph never opens the name
as a file. The array order matters. Two names can share a text blob.

```sh
morph prompt show HEAD --manifest > prompts.json
# Edit prompts.json or have a harness produce the next version.
next=$(morph prompt write prompts.json)
morph prompt diff HEAD "$next" --json
morph commit --staged --pipeline "$next" -m "Clarify the retry limit"
```

A named snapshot carries forward until explicitly replaced. Submit `[]` to
remove every named prompt. Record the actual conversation normally. The
authored text can differ from what the producer sent to a model.
`morph prompt show HEAD --recorded --json` gives the recorded instructions
and their trace links. `morph prompt show HEAD --json` gives the authored
snapshot. A name change appears as a deletion and an addition.
`--manifest` fails if a source blob has been forgotten.

## Reconcile two branches

```sh
morph merge-plan topic --json
morph merge topic
```

The preview contains a `prompts` section for named sources. Its proposed
pipeline ID is computed without moving a branch. For direct three-way
comparison, supply three pipeline or commit references in base, ours and
theirs order.

```sh
morph prompt merge "$base" HEAD topic --json
```

A clean result writes a reusable pipeline and returns `clean: true`. Without
`--json` it prints just the hash. A conflict returns nonzero, a null pipeline
and the differing values or orderings. Entries with text conflicts are
omitted from the proposed list. Never use a partial list as a final answer.
Review the three sides and submit the full resolved manifest.

```sh
resolved=$(morph prompt write resolved.json)
morph merge topic --pipeline "$resolved"
```

For one name, identical changes agree. A change on one branch supersedes
an unchanged copy. Different edits, competing additions, and deletion
against a move or edit require a decision. Ordering is reconciled separately.
A change in relative order supersedes the unchanged base order. Independent
additions in one gap use lexical order as a tie breaker. Contradictory
placement of new names or a cycle in the combined ordering requires review.
No language model decides which version is correct.

Use `morph merge` to catch source conflicts before Git moves. A plain Git
merge can already have finished when the post-merge hook runs. For a
two-parent merge the hook can carry a clean named result and both parents'
evidence. An unresolved source requires an explicit follow-up snapshot.
The two original executions remain on the parents. They cannot establish a
score for the new instructions. See [merge checks](MERGE.md).

MCP exposes `morph_prompt_write`, `morph_prompt_merge` and `morph_merge_plan`.
They use the same identity and ordering rules as the CLI.
