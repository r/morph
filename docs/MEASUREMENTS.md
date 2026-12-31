# Comparing two measured changes

A merge has two distinct questions. Does the incoming branch regress on the
current branch? Has anyone evaluated the combined result? Morph can answer
the first while the second is still open.

## Try it

In a new Git repository on `main`, run `morph init --no-agent-capture`. The
numbers below are **illustrative**. A real harness should use its evaluator's
results for the exact candidate under review.

```sh
spec=.morph/example-measurement.json
cat > "$spec" <<'JSON'
{
  "protocol":"uploads/v2",
  "fixtures":"timeouts/set-4",
  "environment":"runner/image-7",
  "units":{"success":"ratio","latency":"ms"},
  "directions":{"success":"maximize","latency":"minimize"},
  "aggregations":{"success":"mean","latency":"p95"},
  "denominators":{"success":100}
}
JSON
score() {
  morph commit --staged --no-auto-run -m "$1" --metrics "$2" --measurement "$spec"
}
score "Base" '{"success":0.8,"latency":200}'
morph branch fast
morph checkout fast
score "Reduce latency" '{"success":0.88,"latency":100}'
morph checkout main
score "Raise success rate" '{"success":0.9,"latency":140}'
morph merge-plan fast --json
morph merge fast --metrics '{"success":0.93,"latency":99}' --measurement "$spec"
morph comparison HEAD --json
```

The plan's targets are `success ≥ 0.90` and `latency ≤ 100 ms`. Neither
parent achieved both. The supplied observation `(0.93, 99)` meets both.
If either key were missing, the supplied result could not pass. Without a
candidate score, the ordinary branch check would block this particular merge
because `0.88 < 0.90`. An accepted merge without its own scores remains
`unmeasured`.

## Pin the measurement

Pass `--measurement FILE` or `--measurement -` with scores on `commit`,
`merge`, `merge --continue` or `certify`. For MCP supply the equivalent JSON
object in `measurement`. A commit can read metrics from `--from-run RUN`.
Explicit `--metrics` takes precedence and is labeled as supplied directly.
Without a measurement file legacy scores remain usable with weaker evidence.

Use identifiers that can locate the exact evaluation protocol, fixture set
and environment, such as immutable revisions or manifest digests. Include
sampling, evaluator model and seed policy in the protocol when relevant.
Morph takes them as supplied. It does not read those paths, record a copy
of the process environment or authenticate a benchmark.

| Field | Interpretation |
| --- | --- |
| `protocol`, `fixtures`, `environment` | Required nonempty identifiers shared by all supplied metrics. |
| `units` | A nonempty unit for every observed key, including any runner counters. |
| `directions` | `maximize` or `minimize`. Declared directions must agree with the suite and with each other. Planning checks repository policy too. The default is `maximize`. |
| `aggregations` | Optional identifiers for the statistic per metric. A suite declaration must agree. |
| `denominators` | Optional positive integers. For a parsed test run Morph uses a positive integral `tests_total` for `pass_rate`. |

When either observation has a protocol, both must agree on protocol, fixtures,
environment, unit, aggregation and denominator. A missing optional value on
one side and a supplied value on the other are different. For two legacy
observations, known disagreements still count. Morph does no unit conversion
and makes no statistical significance claim.

## Read the evidence

`morph merge-plan BRANCH --json` previews `comparison`. For each side `tip`
names the parent. `measured_at` names the first commit with effective scores
within 500 first-parent visits. The incoming search stops before the common
base. At that commit the newest certification overrides matching inline keys.
Every score records its source. A score inherited from an older tree may be
stale. Look at both IDs before relying on it.

The merge stores those inputs, metric directions, targets, conflicts and
retirements in `eval_contract.evidence.comparison`. Use `--retire METRIC
--retire-reason "why"` to record a deliberate exception. The check applies
only to surviving metrics. When both sides have a value, the target is their
maximum for higher-is-better or minimum for lower-is-better. When only one
side has a value, that is the target.

- `morph show HEAD` returns the immutable record, including the original
  `observed_metrics`. A merge with no result has an empty map.
- `morph certify --metrics JSON --measurement FILE --runner NAME` adds a
  new observation on HEAD. Use `--commit REF` to specify another commit.
  A failed check records its result and exits nonzero.
- `morph comparison HEAD --json` evaluates the latest whole result against
  the saved parents. Re-certifying an ancestor cannot move the target.
  `morph gate --json` separately applies repository policy. A failed latest
  certification cannot be rescued by an older passing one.

| Comparison status | Meaning |
| --- | --- |
| `unmeasured` | There is no candidate score. |
| `incomparable` | A known measurement definition conflicts. Inspect `issues`. |
| `no_targets` | The candidate has scores but there are no surviving parent targets. |
| `regression` | At least one comparable score missed its target. |
| `incomplete` | Some required values are absent from the result. |
| `unverified` | Numeric checks passed using evidence without full measurement context. |
| `meets_targets` | The supplied compatible observation meets every surviving target. |

A pre-existing commit can lack a comparison entirely. Morph does not
reconstruct its original targets from present-day annotations. See
[merge behavior](MERGE.md) and the [formal model](THEORY.md).
