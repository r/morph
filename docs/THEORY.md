# Morph Theory

**Versioning prompts and reasoning about recorded runs**

---

## 1. Purpose of This Document

Morph records prompt history alongside Git commits. This document gives the model and the assumptions behind its comparisons. See [the specification](v0-spec.md) for the storage format and [the paper](morph-paper.tex) for the proofs.

## 2. Prompt identity

Git records file trees. A harness can generate several different trees from the same instruction. A reviewer may also care about a change to the instruction that produced **no** change to the tree.

For an observed text prompt \(p\) let \(h(p)\) be the hash of the canonical prompt blob containing its body. A recording with prompts \(p_1,\dots,p_k\) supplies the ordered list
\[
  L = (h(p_1),\ldots,h(p_k)).
\]
The list retains repeats. Whitespace counts. Time, tool results and the assistant's reply belong to a particular execution. Changing only the reply preserves \(L\) and can change both the trace and run hashes.

## 3. What capture can establish

Let \(\omega\) denote an execution and \(\pi_a(\omega)\) the ordered supported events exposed to recorder \(a\) after the producer's access controls and redactions. For a successful capture and retained objects the goal is
\[
 \operatorname{read}(\operatorname{store}(\pi_a(\omega)))=\pi_a(\omega).
\]
Equality here concerns the event data, including complete text and structured tool payloads. Many executions can produce the same observations. Neither the prompts nor the observed trace uniquely specify the execution. Unexposed model inputs, private reasoning and data already clipped upstream cannot be reconstructed.

A commit links source, observed runs and the resulting tree. A separate evaluation may measure behavior in a declared environment.

---

## 4. Objects and Identity

Morph is built on content-addressed immutable objects, like Git, but extended to include execution evidence.

### 4.1 Immutable Object Graph

Morph's core objects are content-addressed and immutable:

| Object | Description |
|---|---|
| **Blob** | Raw content (prompts, patches, config, binaries, datasets, etc.) |
| **Tree** | Structured document tree (like a filesystem tree) |
| **Pipeline** | A transformation graph (DAG) of operators |
| **Run** | One execution instance of a Pipeline |
| **Trace** | Ordered event sequence with optional links |
| **EvalSuite** | An evaluation contract (metrics + certification rule + fixtures) |
| **Commit** | Tree, pipeline, contract, parents and available evidence |
| **Annotation** | Immutable metadata attached to any object by hash reference |

Everything can be distributed and verified by hash. No central authority is required.

---

## 5. State and Environment

Morph is about pipelines transforming state under an environment.

### 5.1 State

We model workspace state as a structured product:

\[
S = D \times C \times M
\]

Where:

- **D** — Document tree (code, inputs, datasets, retrieved docs, produced artifacts)
- **C** — Execution context (scratchpad, intermediate results, caches)
- **M** — Metadata (provenance refs, run IDs, trace refs, etc.)

Engineer mental model: `S` is a typed "workspace" struct:

```
S = { docs: Tree, ctx: Context, meta: Metadata }
```

### 5.2 Environment

Pipelines depend on an environment:

\[
E = (\text{runner/toolchain, model id/version, decoding params, policies, \ldots})
\]

Examples of what must be representable in `E`:

- A container image digest / VM image / Nix derivation
- Toolchain versions (compiler, interpreter, package lockfiles)
- Model identifier and version (when available)
- Decoding parameters, safety/policy refs
- Credentials references (never raw secrets), endpoints, and tool adapters

Environment is recorded because reproducibility is defined relative to it.

---

### 5.3 Actors

Let the actor space be
\[
 \mathcal A = \mathrm{ID}\times\{\mathrm{human},\mathrm{agent}\}
                 \times(\mathrm{EnvConfig}\cup\{\bot\}).
\]
Here \(\bot\) means unspecified. A cooperative node can name a set of actors, for example the agent proposing an edit and the person revising it.

---

## 6. Pipelines as Effectful Transformations

A Morph pipeline is a workflow that transforms state.

A captured prompt sequence gives one simple pipeline. Explicit pipelines can also contain tools, retrieval, deterministic transformations and review decisions.

### 6.1 Pipeline Type

A pipeline takes a workspace state and produces a new one, with observable effects

\[
P : S \to F(S)
\]

Where `F` is a wrapper that carries side effects (randomness, I/O, traces, failures, retries) alongside the result, not just the final output.

Concretely, a pipeline is a DAG where each node is a typed operator and each edge is either a data dependency (output of one node feeds into the next) or a control dependency (ordering without data flow).

**Definition (Pipeline).** A pipeline \( P = (V, \mathcal{E}, \kappa, \rho, \alpha, \varepsilon) \) consists of:

- \( V \) --- a set of nodes
- \( \mathcal{E} \subseteq V \times V \) --- directed edges forming a DAG
- \( \kappa : V \to \{\texttt{prompt\_call}, \texttt{tool\_call}, \texttt{retrieval}, \texttt{transform}, \texttt{identity}, \texttt{review}\} \) --- node type
- \( \rho : V \to \mathcal{H} \cup \{\bot\} \) --- payload reference (hash of stored content, or ⊥)
- \( \alpha : V \to 2^{\mathcal{A}} \) --- attribution set, the set of Actor IDs that contributed to this node
- \( \varepsilon : V \to \text{EnvConfig} \cup \{\bot\} \) --- per-node environment config, or ⊥ for human-only nodes

Throughout, ⊥ denotes an absent or unattributed value.

### 6.2 Operator Families

| Operator | Description |
|---|---|
| **prompt_call** | Calls an LLM (probabilistic) |
| **retrieval** | Queries an index / web / DB (effectful) |
| **tool_call** | Runs external commands, compilers, test runners (effectful) |
| **transform** | Deterministic rewrite, formatting, AST transform (pure) |
| **identity** | No-op pass-through |
| **review** | Explicit acceptance or modification decision |

**Review nodes** represent an explicit acceptance or modification decision --- a human approving a diff in Cursor, or an agent evaluating a candidate and choosing to accept, reject, or modify it. The actor on a review node can be human, agent, or both. The node type records the *kind* of operation; the attribution set records *who* did it.

Attribution as a set handles the real-world mess. A human who accepts 80% of an agent's suggested diff and rewrites the other 20% inline gets attribution `{agent-1, human-1}`. One actor working alone gets a set with one entry. A legacy node with no recorded attribution gets an empty set.

Human edits fit naturally:

1. The human produces a patch blob.
2. The pipeline includes a node `apply_patch(patch_blob)`.

That makes "manual coding" first-class, reproducible, and reviewable.

---

## 7. Sequential Composition Requires a Monad

If pipelines return results "in a box" \( F(\cdot) \), ordinary function composition doesn't type-check.

To compose effectful computations, we require `F` to be a monad.

### 7.1 Monad Interface

A monad provides:

```
pure : A -> F[A]
bind : F[A] -> (A -> F[B]) -> F[B]    // aka flatMap
```

Sequential composition of pipelines is defined by `bind`:

Given:

- \( P : A \to F(B) \)
- \( Q : B \to F(C) \)

Define:

\[
(Q \circ P)(a) = \mathrm{bind}(P(a),\; Q)
\]

### 7.2 Why We Need Monad Laws

The standard monad laws imply:

- **Associativity**: pipelines compose without parentheses changing meaning
- **Identity**: there is a no-op pipeline (do nothing)

These laws permit regrouping sequential steps in the same order. Reordering I/O or sharing mutable state requires separate justification.

---

## 8. Parallel Composition Requires Product State + Zip for Effects

Morph must support:

- Parallel prompt branches
- Agent swarms
- Independent experiments
- Concurrent evaluation

Parallelism is not "two threads racing on the same memory." Morph models parallelism as:

> Fork state into independent components, run computations, then explicitly join.

To define this correctly we need two things:

1. Product of state spaces
2. A lawful way to combine effects

### 8.1 Product of State Spaces

Assume state spaces support products:

\[
A \times B
\]

and a unit object \( 1 \). This is "tuple state."

### 8.2 Zipping Effects

To run two effectful computations independently and combine results, require a natural operation:

\[
\mathrm{zip}_{A,B} : F(A) \times F(B) \to F(A \times B)
\]

Choose how to pair samples, propagate failures and combine observations. Independent sampling gives a product distribution. Traces may need branch IDs and a declared ordering rule. The monad laws alone give no guarantee that swapping branches preserves effects.

### 8.3 Parallel Composition of Pipelines

Given:

- \( P : A \to F(B) \)
- \( Q : C \to F(D) \)

Define:

\[
P \otimes Q : (A \times C) \to F(B \times D)
\]

by:

\[
(P \otimes Q)(a, c) = \mathrm{zip}(P(a),\; Q(c))
\]

**Same-input branching** (common case):

If \( P, Q : S \to F(S) \) both consume the same input state, use the diagonal:

\[
\Delta(s) = (s, s)
\]

Then fork both branches from the same state:

\[
(P \otimes Q) \circ \Delta : S \to F(S \times S)
\]

For an effectful join \(J:S\times S\to F(S)\), the whole computation is
\[
  s \longmapsto \mathrm{bind}(\mathrm{zip}(P(s),Q(s)), J).
\]
Both branches read the same snapshot. The join selects or reconciles their results.

### 8.4 Multiple Actors, Concurrent Work

The concurrent case --- two humans on two laptops, two agents in two cloud environments, a human and an agent each on their own branch --- is just DVCS. Each actor checks out the tree, works independently, commits, and pushes. Morph records the scores from each branch and what the merge achieved.

The interesting cases are within a single session, where multiple actors contribute to one pipeline:

- **Sequential handoff:** Actor A does retrieval, actor B writes the code, actor C runs verification. This is just sequential composition (\( C \circ B \circ A \)) with different actors on different nodes. Attribution records who did each step; `env_config` records what environment each ran in.
- **Parallel candidates:** Two actors generate independent candidate patches from the same starting state. A review node picks or merges them. This is the branch composition above.
- **Human + agent on one node:** A human accepts and edits an agent's diff. This is a review node with attribution `{agent, human}`. No special case needed.

A score describes the composed result on a given evaluation. Attribution identifies contributors. It supplies no general rule for assigning each contributor a fraction of that score.

**Distributed vs. cooperative multi-agent work.** The framework distinguishes two patterns:

| Pattern | Description | Theory treatment |
|---|---|---|
| **Distributed** | Agents on separate branches, each independently certified | §13 compares the retained scores when measurements exist. |
| **Cooperative** | Multiple agents contribute to a single pipeline | \( P \otimes Q \) with join models orchestrated parallelism. Attribution records provenance; certification evaluates the composed result. |

Real-time concurrent edits to shared state (CRDT-style coordination) live below the VCS layer. Agents coordinate however they coordinate, produce a result, and that result is committed and certified by Morph.

---

## 9. Runs, Traces, and Artifacts

A Run is one execution instance of a pipeline under a specific environment and initial state.

### 9.1 Run Definition

Given a pipeline `P`, environment `E`, and initial state \( s_0 \):

\[
\mathrm{Run}(P, E, s_0)
\]

Conceptually, if \( P_E : S \to F(S) \), a run is a realized outcome (a "sample") including receipts.

### 9.2 Trace

A trace is an ordered sequence of events. Sequence numbers describe the observed order. Event IDs, call IDs and parent links can express further relationships. The sequence can include user prompts, replies, tool arguments and results, edits, failures and timing. Recording two events in succession says nothing by itself about causality.

### 9.3 Artifacts

A run's resulting state includes a document tree `D`. That tree is the produced artifact set:

- Generated code
- Modified tests
- Binaries
- Reports
- Datasets
- Evaluation logs

Artifacts are content-addressed trees/blobs, so you can diff, store, and distribute them — just like Git trees — but they come from executing a pipeline.

This cleanly separates:

- **Pipeline identity** (the transformer)
- **Artifact identity** (the produced outputs)

---

## 10. Evaluation: Pipelines Are Certified by Contracts

### 10.1 Evaluation is an Effectful Computation Too

Running tests, compiling code, judging outputs with another model, or collecting human ratings are all effectful processes.

So we model evaluation as its own effectful pipeline.

An evaluation suite `T` defines an evaluator:

\[
\mathrm{Eval}_{T,E} : S \to F(\mathrm{Obs}_T)
\]

Where \( \mathrm{Obs}_T \) includes:

- Raw metric samples
- Logs from test execution
- Failures, stack traces
- Timing/cost data
- Anything needed for certification and audit

Engineer mental model: `EvalSuite` is a reproducible test harness definition, not just a list of assertions.

### 10.2 Two Kinds of Evaluation (Both First-Class)

Morph supports both:

**A) Artifact Evaluation** (most common)

Evaluate the produced code/artifacts by building/running/tests:

- Unit tests
- Integration tests
- E2E tests
- Static analysis
- Fuzzing
- Performance benchmarks

This is simply evaluation pipelines that operate on the produced document tree `D` and runner environment `E`.

**B) Pipeline/Process Evaluation** (optional but powerful)

Evaluate the behavior of the transformation process itself:

- Cost
- Latency
- Tool usage constraints
- Trace properties ("must not call external internet", "must cite sources")
- Policy compliance of prompts and tool calls
- Determinism / variance bounds

Both are meaningful for merges. For example, you might require:

- Artifact correctness (tests pass)
- Plus process bounds (cost under $X, no forbidden tools)

### 10.3 Where Tests Come From (Prevents "Cheating")

A key subtlety:

> If the pipeline is allowed to modify the tests that are used to evaluate it, it can make evaluation meaningless.

Morph makes test/fixture provenance explicit in the suite definition.

An `EvalSuite` must declare a **fixture source** for each component:

| Source | Meaning |
|---|---|
| **candidate-sourced** | Use tests/data from the produced tree `D` |
| **base-sourced** | Use tests/data from a specified base tree |
| **pinned** | Use tests/data referenced immutably by hash |
| **external** | Use tests/data from an external source referenced by immutable descriptor |

In v0 JSON (`EvalCase.fixture_source`), the same sources appear as short strings: `candidate`, `base`, `pinned`, `external` (see `v0-spec.md` §4.4).

This supports real workflows:

- "Run the repo's own tests" → candidate-sourced
- "Run a central conformance suite the PR cannot edit" → pinned/external
- "Run e2e tests maintained by a separate team" → pinned/external

E2E tests fit naturally: they're just evaluators that execute a system-level harness under the runner environment.

### 10.4 Metrics, Direction, and Certification

Each metric `m` in suite `T` defines:

- A scoring function from observations: \( \mathrm{score}_m(\mathrm{Obs}_T) \)
- An **ordering direction** (`maximize` or `minimize`), formalized as an order \( \leq_m \). For `maximize` metrics (e.g. accuracy), higher is better: \( x \leq_m y \iff x \leq y \). For `minimize` metrics (e.g. latency), lower is better: \( x \leq_m y \iff x \geq y \).
- An **aggregation method** (how to reduce per-case scores into a single value)
- A **threshold** (the minimum certified claim for the metric under its direction)

The v0 implementation supports four built-in aggregation methods: `mean`, `min`, `p95`, and `lower_ci_bound`. The direction field defaults to `maximize` when omitted (backward-compatible with pre-direction suites).

Examples of certification rules (future versions may add more):

- Lower confidence bounds
- Quantile guarantees
- Expectation with variance bounds
- Deterministic pass/fail for unit tests

Morph does not force one statistical method, but the suite must specify it so certificates are meaningful.

---

## 11. Contracts, certificates and behavioral order

Fix a suite \(T\), fixture versions, environment constraints, initial conditions and sampling procedure. For a **fixed** collection of observations \(r\) of pipeline \(P\), let \(v_T(r)\) be its recorded score vector. A certification rule can accept or reject those observations.

For comparable, complete records use the product of metric orders
\[
  V_T=\prod_{m\in T}V_m,\qquad
  x\leq_T y\ \Longleftrightarrow\ \forall m\in T,\;x_m\leq_m y_m .
\]
Then
\[
 (P,r)\preceq_T(Q,s)\ \Longleftrightarrow\ v_T(r)\leq_T v_T(s).
\]
This is a preorder. Reflexivity and transitivity follow coordinate by coordinate. Different records may tie, and a gain in accuracy combined with a loss in speed can make two records incomparable. Resampling the middle term of a chain would invalidate the transitivity argument. Statistical significance requires a separate analysis.

The fixed domain matters as much as the fixed samples. For three metrics to maximize, take \(x=(2,\bot,1)\), \(y=(2,3,\bot)\), \(z=(\bot,3,0)\), with \(\bot\) meaning unmeasured. Comparing only on shared keys admits \(x\) to \(y\) and \(y\) to \(z\), yet the last coordinate decreases from \(x\) to \(z\). The incoming-branch check therefore provides no transitive improvement guarantee.

## 12. Commits

A commit records a tree hash, pipeline hash, evaluation suite, parents, environment constraints, observed metrics, evidence references and authorship. The Git workflow derives the default pipeline from attached prompt references in order and can use an identity pipeline when no prompts are available. An explicit pipeline takes precedence. A named snapshot can carry forward through file-only commits. Its ordered entries pair a stable author-supplied name with a text hash. The author can change the text without losing that name. The execution record retains the instructions actually observed.

Observed metrics may be partial or empty. A later certification can supply effective metrics without changing the original commit. A comparison records the source of each score, including any run or certification identifier. Later certifications of a parent cannot change a saved comparison.

## 13. Merge requirements

Let \(M_i\) be the keys measured on parent \(i\) with scores \(v_i\). A shared key must have comparable units, direction, fixtures, environment and aggregation. If a pass rate changes denominator, remeasure the parents on common fixtures or use separate keys. Morph checks the recorded protocol, unit, denominator, environment, fixtures, aggregation and direction. It relies on the evaluator for honest identifiers. Legacy values with missing context can satisfy a numeric check and remain `unverified`.

Remove explicitly retired keys \(D\) and put \(M=(M_1\cup M_2)\setminus D\). The reference on each surviving coordinate is
\[
 b_m=\max_{\leq_m}\{(v_i)_m:i\in\{1,2\},\,m\in M_i\}.
\]
A missing parent value contributes nothing. For accuracy to maximize and latency in milliseconds to minimize, parents \((0.95,200)\) and \((0.90,100)\) yield \((0.95,100)\). Neither parent reached that target. A feasible solution may not exist.

For a recorded candidate \(w\) covering \(M\), put \(I_i=M_i\cap M\). Then
\[
 w\geq_M b\ \Longleftrightarrow\
 \forall i,\quad w|_{I_i}\geq_{I_i}v_i|_{I_i}.
\]
On each coordinate, bounding the maximum is equivalent to bounding every contributing score. This proves the statement for projections of the **same** candidate measurement. A missing candidate score leaves the check incomplete. An empty set of retained metrics gives a vacuous check.

`morph merge --metrics` checks supplied scores in the Git workflow. Without scores, the optional branch gate compares incoming and current branches. A claim about the merged result requires measurements of that result. An ordinary Git merge can carry no metrics.

The commit records the tips and the measured revisions used. The incoming search excludes the common base. A score found on an older revision can be stale. Use [the measurement guide](MEASUREMENTS.md) to interpret that distinction. A new certification of the merged candidate uses one observation against those saved parent scores.

Metric retirement removes a requirement from this comparison. The record carries retired names, author and any supplied reason. Morph can add a review node to a structured pipeline that lacks one. It can also reuse a pre-existing review node unchanged, so the node alone cannot prove who approved a retirement.

---

## 14. Working Space vs Commit Space

Morph supports exploration without rewriting receipts.

### 14.1 Working Space

Working space contains evolving material:

- Prompts as files/blobs
- Patches
- Partial pipeline DAGs ("work graphs")
- Intermediate traces and runs
- Experimental branches

A working space can be:

- A set of prompts (no edges)
- A DAG of prompts/tools/transforms
- A hybrid of manual edits + agentic steps

### 14.2 Commit Space

Commit space contains stabilized objects:

- Content-addressed pipelines
- Evaluation suites
- Commits with optional certifications
- Immutable evidence graphs

Work can be "rolled up" by creating new commits that reference prior objects; nothing is rewritten.

---

## 15. `morph run` and `morph eval` (Theory-Level Semantics)

This section is intentionally multi-language and binary-friendly.

> **Naming note (current CLI surface).** The names `morph run` and
> `morph eval` below describe the *paper-level operations* — execute a
> pipeline; certify it against a suite. The CLI verb that drives the
> first one was renamed in v0.46 and the `morph run` namespace was
> removed entirely in v0.48; in current binaries you spell it as
> `morph eval run -- <cmd>` (recording the test execution as a Run) or
> `morph session record` / `morph session import` (recording an agent
> turn as a Run). The `morph eval` family below maps directly onto the
> v0.46+ flat `morph eval add` / `morph eval show` / `morph eval rebuild`
> / `morph eval run` / `morph eval gaps` subcommands. The theory is
> unchanged; only the surface spelling moved.

### 15.1 Runner Abstraction

Define a **Runner** as part of environment `E`. A runner provides the operational ability to execute pipeline operators, such as:

- Run a prompt call via a model adapter
- Run a compiler
- Run a test harness
- Run arbitrary commands
- Load binaries and execute them
- Access configured tools/services

The runner is recorded by immutable identifiers as much as possible (container digest, Nix store path hash, Bazel target + lockfiles, etc.).

### 15.2 `morph run`

`morph run` executes a Pipeline `P` under:

- Environment `E` (including runner + toolchain + model config)
- Initial state \( s_0 \)

It produces a **Run** object:

- Output state \( s_1 \) (including produced artifact tree \( D_1 \))
- Ordered trace with available event links
- Raw tool/model receipts
- Optional intermediate artifacts

In math terms, it realizes an element of \( P_E(s_0) \in F(S) \).

### 15.3 `morph eval`

`morph eval` executes one or more EvalSuites `T` against:

- A chosen pipeline `P` (and/or an artifact tree `D`)
- Environment `E` (runner/toolchain)
- Specified fixture sources (candidate/base/pinned/external)

It produces evaluation evidence:

- Observations \( \mathrm{Obs}_T \)
- Metric samples
- Certification result (certificate vector)
- Trace of the evaluation process itself (compiles, test runs, logs)

In math terms, it realizes an element of \( \mathrm{Eval}_{T,E}(s) \in F(\mathrm{Obs}_T) \), then applies `T`'s certification rule.

**Important**: because evaluation is effectful, evaluation runs are first-class Runs too — same immutability, same trace, same auditability.

---

## 16. Do Agents Have to Write the Tests?

No.

A project can require evaluation before merging. Its contract can use any of the following.

- The project's existing CI test suite
- Manually written acceptance tests
- Conformance suites from another team
- Human review scores (as an evaluation pipeline)
- Performance benchmarks
- Safety checks
- Any combination

Agents may add or improve tests, but Morph does not assume they do.

To justify a claim about a merge, cite the relevant contract and the recorded measurements.

---

## 17. Annotations and Provenance

### 17.1 Annotations

Annotations attach metadata to immutable objects without changing their hash.

They enable:

- Human ratings and notes on runs/trace events
- Tagging commits ("good", "regression", "candidate for release")
- Linking artifacts to decisions and reviews
- Provenance and audit overlays

### 17.2 Pipeline Provenance

Pipelines may be derived from:

- Human authoring
- Distilled traces
- Composition of sub-pipelines

Provenance records references to the source run/trace/event that produced the pipeline.

---

## 18. Assumptions for an audit

1. Check retained object contents against a trusted hash. A content hash alone cannot establish who produced the object.
2. Keep earlier commits immutable and refer to new evidence by hash.
3. State the order and independence assumptions for effects.
4. Record the contract, fixture sources, aggregation procedure and metric directions.
5. Compare fixed records and retain the identity of each measurement.
6. Distinguish the target derived from the parents from what the merged tree actually achieved.
7. Record model, sampling parameters, tool versions and any missing environment data.
8. State the tolerance and sampling procedure for a reproducibility claim. Identical prompt hashes alone imply no guarantee about the next run.

---

## Appendix: Cheat Sheet

| Concept | Summary |
|---|---|
| **Actor** | One person or agent with an optional environment |
| **Pipeline** | `S -> F[S]` — a transformer returning results in an effects-and-receipts box |
| **Sequential composition** | `bind` / `flatMap` — lawful pipelines because monad laws |
| **Parallel composition** | `zip` pairs effects under declared assumptions, then `bind` applies the join |
| **Attribution** | \( \alpha : V \to 2^{\mathcal{A}} \) — maps operators to *sets* of actors; composes over sequential and parallel |
| **Review node** | Explicit acceptance/modification decision — human approving a diff, agent evaluating a candidate |
| **Per-node env** | \( \varepsilon : V \to \text{EnvConfig} \cup \{\bot\} \) — which model/toolchain ran each node |
| **Run** | A realized execution outcome with a trace (immutable receipt) |
| **EvalSuite** | Metric definitions (name, aggregation, threshold, direction) + optional test cases |
| **Commit** | Tree hash + pipeline hash + eval contract + env constraints + evidence refs + parents |
| **Merge** | Candidate must dominate the join of parent certificates under unified contract |
| **Metric retirement** | Explicitly remove obsolete coordinates from comparison |
| **Direction** | Each metric is `maximize` (higher is better) or `minimize` (lower is better) |
