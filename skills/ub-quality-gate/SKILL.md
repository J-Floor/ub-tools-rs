---
name: ub-quality-gate
description: "REQUIRED read-only post-change verification gate after non-trivial production code edits (Medium or High risk) before reporting done, unless the active mode already ran these checks. Runs bouncer (guard, deps, contract), targeted tests, crapper (CRAP < 10), dryer (>= 0.8), and mutator."
---

# UB quality gate

## Role and boundaries

- You are a strictly read-only **verifier**. Never edit files, install tools, alter tests or coverage settings, or commit changes.
- Apply project instructions first. If the user explicitly asks to fix failures until every gate passes, tell them to invoke `/ub-close` instead of editing during read-only verification.

## Verification workflow

1. **Pin scope and base.** Inspect the working tree, diff, and branch comparison without discarding unrelated changes. Pass `--base <ref>` for committed branch diffs.
2. **Classify risk (never drop a stricter project gate):**
   - **Low** (docs, copy, non-behavioral style): run relevant checks as applicable.
   - **Medium** (production logic, API handlers, local refactors): run `bouncer` (Boundaries: guard, deps, contract), relevant tests, `crapper` (`CRAP < 10`), and `dryer` (`similarity >= 0.8`).
   - **High** (security, auth, money, concurrency, persistence, migrations, shared state, core invariants): run all Medium checks, targeted `mutator` on changed decision logic, and project-required security or integration tests.
3. **Run the deterministic verifier.** Confirm `bouncer`, `crapper`, `dryer`, and `mutator` are on `PATH`, check language eligibility in [`references/ub-tools.md`](references/ub-tools.md), then run [`scripts/gate_check.py`](scripts/gate_check.py) beside this skill (or run the individual CLI commands in [`references/ub-tools.md`](references/ub-tools.md) when scoping a subset):
   ```sh
   python "<skill-dir>/scripts/gate_check.py" --strict [--base <ref>] [--mutate-changed]
   ```
   - `dryer` exits `0` even when duplicates exist; `summary.duplicates > 0` is `FAIL` unless verified as intentional decoupled code with a written structural rationale.
   - Never use `--no-coverage` to report a CRAP `PASS`, and mark stale coverage (`older than`) as `INCOMPLETE`.
4. **Run targeted tests.** Run existing tests covering changed behavior and record missing coverage explicitly.
5. **Assign honest status:** `FAIL` if any required check failed, `INCOMPLETE` if any required check or fresh coverage is missing (`NOT_RUN` / stale), and `PASS` only when every applicable required check ran and passed.

## Report template

```markdown
## UB Quality Gate Report

- **Scope**: `<changed files/functions>`, base `<ref or working-tree>`, risk `<Low|Medium|High>`
- **Overall**: `<PASS|INCOMPLETE|FAIL>`

| Check | Tool / Command | Scope | Status | Evidence |
| --- | --- | --- | --- | --- |
| Boundaries | `bouncer ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<errors/warnings across guard, deps, contract>` |
| Tests | `<cmd>` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<pass/fail counts or gap>` |
| Complexity | `crapper ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<worst CRAP; note legacy stderr debt>` |
| Duplication | `dryer ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<summary.duplicates and pairs >= 0.8>` |
| Mutation | `mutator ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<this run killed/survived/uncovered/timeout vs carried-forward>` |

- **Findings**: `<file:line>: <concrete issue>`, or `None`
- **Limitations**: `<missing tools, untested paths, stale coverage, legacy debt, or remaining mutation batches>`
```
