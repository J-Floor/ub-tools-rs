[Back to ub-tools-rs](../../README.md)

# ub-close

User-invoked (`/ub-close`, `disable-model-invocation: true`) fix-until-green closure skill paired with [`../ub-quality-gate/scripts/gate_check.py`](../ub-quality-gate/scripts/gate_check.py) and [`../ub-quality-gate/references/ub-tools.md`](../ub-quality-gate/references/ub-tools.md).

![Skill /ub-close](https://img.shields.io/badge/skill-%2Fub--close-0969da?style=flat-square)
![License 0BSD](https://img.shields.io/badge/license-0BSD-blue?style=flat-square)

## What it enforces

* **Boundaries:** `bouncer --changed --strict --json` with `0` errors and `0` warnings.
* **Complexity:** `CRAP < 10` across touched files and their parent packages (`--crap-scope touched-packages` by default, `--crap-scope full` when whole-repo legacy debt is requested) using fresh coverage.
* **Duplication:** `dryer --focus-changed --json --threshold 0.8` (`--dry-scope full` when requested) with `summary.duplicates == 0`, or explicit structural rationale for intentional decoupled pairs.
* **Mutation:** `mutator` across changed decision lines regardless of risk tier until `0` survived, `0` timed-out, and `0` uncovered mutants, rewriting clean equivalent branches when simpler or escalating ambiguous ones for sign-off.

## Installation

When installing standalone without Magpie's library junctions, link or copy `references/` and `scripts/` from [`skills/ub-quality-gate/`](../ub-quality-gate/README.md) beside `ub-close/SKILL.md` so `<skill-dir>/scripts/gate_check.py` resolves directly.

## License

Licensed under `0BSD` in [../../LICENSE](../../LICENSE).
