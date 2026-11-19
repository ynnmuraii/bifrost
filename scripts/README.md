# scripts/ — local guards against automation-eligible mistakes

Every script here exists because the mistake it guards actually happened in
this project (see headers for the incident). All are plain bash, `set -euo
pipefail`, no repo state changes except where noted. They are deliberately
NOT wired into push CI: `ci.yml` ignores non-build inputs by policy, and the
incidents were all local (agent runs, local commits, local verification).

| Script | Guards against | Usage |
| --- | --- | --- |
| `test-matched-guard.sh` | a test filter matching zero tests reported as green | wraps `cargo test`: `scripts/test-matched-guard.sh -p bifrost --test fault_injection` |
| `lint-shell-pipefail.sh` | `cargo … \| tail` swallowing a failure exit | `scripts/lint-shell-pipefail.sh [extra paths]` |
| `hooks/pre-commit` + `install-hooks.sh` | committing gitignored local tooling (the 206-file release commit); identity drift | `bash scripts/install-hooks.sh` (once per clone) |
| `check-mermaid.sh` | parser-green Mermaid blocks that fail to render | `scripts/check-mermaid.sh [files/globs]` |
| `check-version-drift.sh` | stale "latest release" claims; changelog/tag/HEAD inconsistency | `scripts/check-version-drift.sh [--fetch] [--strict]` |
| `check-identity-junk.sh` | refuted identity strings re-entering curated memory | `scripts/check-identity-junk.sh [memory dir]` |
| `check-installed-version.sh` | brittle exact-string version oracles | `scripts/check-installed-version.sh 0.5.2 ./bifrost.exe` |
| `actions-stuck-queue-probe.sh` | GitHub Actions runs stuck `queued` with zero jobs | `scripts/actions-stuck-queue-probe.sh <owner/repo> [--run <id>] [--dry-run]` |

Suggested rhythm: `install-hooks.sh` once per clone; `test-matched-guard.sh`
for every focused test invocation; `check-version-drift.sh --fetch` at
session start and before release work; `check-mermaid.sh` before publishing
docs; `lint-shell-pipefail.sh` and `check-identity-junk.sh` periodically.
