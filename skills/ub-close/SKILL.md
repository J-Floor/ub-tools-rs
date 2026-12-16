---
name: ub-close
description: "Fix and verify every quality gate until true PASS (Boundaries 0 errors/warnings, CRAP < 10 including touched-package legacy debt, 0 duplicates, targeted mutants killed)."
disable-model-invocation: true
---

# UB close (fix until green)

Drive the repository to a verified `PASS` across every quality gate by fixing root causes cleanly. Before running tools, read `references/ub-tools.md` beside this skill (or `../ub-quality-gate/references/ub-tools.md` in a repo checkout).

## Target bar

1. **Boundaries (`bouncer`):** `0 errors, 0 warnings` via `bouncer --changed --strict --json`.
2. **Complexity (`crapper`):** `CRAP < 10` with fresh coverage (never `--no-coverage`). Default to `--crap-scope touched-packages` (clears legacy debt in touched files and their parent packages); use `--crap-scope full` only when the user explicitly requests whole-repo legacy debt.
3. **Duplication (`dryer`):** `summary.duplicates == 0` at `--threshold 0.8`. Default to `--dry-scope focus-changed`; use `--dry-scope full` when requested. Refactor genuine clones; if a remaining pair is intentional decoupled code, keep it separate and record the concrete structural rationale in the report.
4. **Mutation (`mutator`):** Run `mutator --scan --changed-lines --json` then `--mutate-changed` (or `--lines <n,n,...>`) on all changed decision lines regardless of Medium or High risk until `executed_survived == 0`, `executed_timeout == 0`, and `uncovered == 0`. For an equivalent mutant, rewrite the expression cleanly when it simplifies the code; if rewriting hurts readability or risks changing behavior, stop and report the exact site for human sign-off.

## Closure loop

1. Run the deterministic verifier beside this skill (`<skill-dir>/scripts/gate_check.py`, or `../ub-quality-gate/scripts/gate_check.py` from a repo checkout) to collect every failing check:
   ```sh
   python "<skill-dir>/scripts/gate_check.py" --strict --crap-scope touched-packages --mutate-changed [--base <ref>]
   ```
   Add `--crap-scope full` or `--dry-scope full` only when requested.
2. Fix root causes cleanly (resolve contract/guard warnings, split high-CRAP functions and add missing tests, extract shared helpers for clones, add boundary tests to kill mutants).
3. Never game the gates: do not add `ub-guard-allow`, linter suppressions, skipped tests, weakened assertions, or `--no-coverage`.
4. Run targeted tests plus `gate_check.py` after the final edit until exit `0` and `"overall": "PASS"`, and report exact commands and counts.

## Report template

```markdown
## UB Quality Gate Report

- **Mode**: Close-to-PASS
- **Scope**: `<changed files/packages>`, base `<ref or working-tree>`
- **Overall**: `<PASS|INCOMPLETE|FAIL>`

| Check | Tool / Command | Scope | Status | Evidence |
| --- | --- | --- | --- | --- |
| Boundaries | `bouncer --changed --strict --json` | `<scope>` | `PASS/FAIL` | `<errors/warnings>` |
| Tests | `<cmd>` | `<scope>` | `PASS/FAIL` | `<pass/fail counts>` |
| Complexity | `crapper ...` | `<touched-packages|full>` | `PASS/FAIL/INCOMPLETE` | `<worst CRAP>` |
| Duplication | `dryer ...` | `<focus-changed|full>` | `PASS/FAIL` | `<summary.duplicates>` |
| Mutation | `mutator ...` | `<changed-lines>` | `PASS/FAIL` | `<killed/survived/timeout/uncovered>` |

- **Findings**: `<resolved issues summary>`, or `None`
- **Exceptions / Sign-off Needed**: `<intentional decoupled clones or unrewritable equivalent mutants>`, or `None`
```
