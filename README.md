# LookaCore (`lkc`)

Local verification gate and CI runner for AI coding agents.

**Platforms:** macOS (arm64, x86_64) and Linux (x86_64). Single static Rust binary, no runtime dependencies. Windows is not supported. The command is `lkc` (`looka` is installed as a compatibility alias).

AI coding agents run in repos that already have failing tests or noisy lint on `main`. Checking an exit code alone blocks every harmless edit; skipping checks lets new breakage slip in. LookaCore solves two concrete problems before code leaves your machine:

1. **Attributed verification gate (`lkc verify --changed`, `lkc verify --base <ref>`, `lkc init`).** Discovers the repo's own typecheck, lint, and test commands, narrows lint and tests to what your changes reach through the import graph, and when something fails, re-runs that command on a pristine clone of `HEAD` (or the merge-base with `--base`). Pre-existing failures are counted separately; Claude Code's Stop hook and git's `pre-commit` hook block only on failures your diff introduced, or when changed source files had no check run against them (`NOT VERIFIED`).
2. **Local GitHub Actions (`lkc ci`).** Runs `pull_request` jobs from `.github/workflows` locally at a committed rev before `git push`: `ubuntu-*` legs in Docker (or an on-demand Colima profile that stops itself when idle), `macos-*` legs natively on macOS, and `windows-*` legs explicitly reported as GitHub-only.

Compilers, test runners, and build systems stay the authority. LookaCore discovers them from the manifests already in the repository and normalizes what they report.

## What `lkc verify --changed` looks like

Repo with one pre-existing failing test on `HEAD` (`tests/test_legacy.py`). An agent breaks `shop/pricing.py`:

```text
$ lkc verify --changed --kinds test
# verify: FAIL — 2 failure(s) introduced by the changes
✗ exit 1 (.) test `python3 -m pytest -q 'tests/test_cart.py' 'tests/test_legacy.py'` 0.5s
  error tests/test_cart.py:8 AssertionError
    hint: test expectation failed: compare expected vs actual values
  error tests/test_cart.py [test_total_applies_discount] assert 0 == 1350
    hint: test expectation failed: compare expected vs actual values
  … 2 pre-existing on HEAD (not caused by these changes; listed in the evidence file)
evidence: .looka/evidence/1796343767.json
```

Exit code `1`: only the introduced failure blocks the agent. After fixing `shop/pricing.py` (while `tests/test_legacy.py` is still failing on `HEAD`):

```text
$ lkc verify --changed --kinds test
# verify: PASS — no failures introduced (all failures pre-exist on HEAD)
✗ exit 1 (.) test `python3 -m pytest -q 'tests/test_cart.py' 'tests/test_legacy.py'` 0.4s
    runner: 1 failed, 1 passed in 0.02s
  … 2 pre-existing on HEAD (not caused by these changes; listed in the evidence file)
evidence: .looka/evidence/1796343768.json
```

Exit code `0`.

## Install

Prebuilt binary (macOS arm64/x86_64, Linux x86_64, SHA-256 verified):

```bash
curl -fsSL https://raw.githubusercontent.com/lucasmartins-ai/lookacore/main/install.sh | sh
```

From source:

```bash
cargo install --path .
```

### Wire the gate

Per repository (merges Claude Code `SessionStart`/`Stop` hooks into `.claude/settings.json` and installs a git `pre-commit` hook):

```bash
lkc init
```

Or install the Claude Code plugin globally (hooks plus MCP server, no `lkc init` required per repo):

```text
/plugin install lookacore --marketplace lucasmartins-ai/lookacore
```

Because verifying executes the repository's own scripts, the plugin stays off in every repo until you opt in once with `lkc trust` (`lkc init` trusts the repo automatically). Trusted repo roots are stored in `~/.config/lookacore/trusted`. Without the `lkc` binary installed, the plugin prints a single session-start notice and blocks nothing.

## Core commands

### Verification gate

```bash
lkc verify                              # discovered typecheck + lint + test (exit 1 FAIL, 2 not verified)
lkc verify --changed                    # narrowed lint/tests + failure attribution against HEAD
lkc verify --base origin/main           # range since merge-base with origin/main + uncommitted work
lkc verify --changed --ci               # replicate CI job env, local Postgres/Redis services, and DB setup first
lkc verify --kinds test --component web # filter by check kind or monorepo component
lkc gate --hook git                     # entrypoint called by pre-commit / Claude Code hooks
```

Every command accepts `--root DIR` and `--json`. `verify`, `probe`, `gate`, and `ci` refuse to follow symlinks under `.looka/` and exit `2` (not verified) whenever evidence or state cannot be written inside the repository.

How failure attribution and safety work:

- **Command allowlist and scrubbed env:** `verify` runs only commands discovered by `lkc map` (an agent cannot pass arbitrary shell), inside the component directory, in its own process group, with secrets stripped (`PATH`, toolchain dirs, and `CI=1` stay; pass extras with `LOOKA_ENV_PASS=NAME1,NAME2`).
- **Counted baseline attribution:** on failure, `verify --changed` (or `--base <ref>`) clones `HEAD` (or the merge-base) with `git clone --shared`, symlinks git-ignored build/install directories (`node_modules`, `.venv`, generated clients), re-runs the failing command, and caches the baseline under `.looka/baseline/`. Each baseline diagnostic excuses at most one matching diagnostic (same file, id/code, severity, message). Unparsed failures count as pre-existing only when the base exits with the same code, also unparsed, and already printed every normalized error line.
- **Flake isolation:** a test file failing in a full run that the diff does not touch or reach is re-run alone once without `--passWithNoTests`; if it passes cleanly alone it is marked flaky rather than blocking. Tests touched or reached by the diff are never waived.
- **Fail closed on unverified source:** if changed source files had zero checks that can read them (for example a Python script changed beside a Rust crate, or a missing toolchain), the gate blocks as `NOT VERIFIED` instead of passing silently. Docs, config, and asset edits alone still pass.
- **Not yet:** filesystem and network jails (see [ADR 0001](docs/adr/0001-reuse-native-toolchains.md)).

### Local GitHub Actions (`lkc ci`)

```bash
lkc ci                  # run pull_request workflows at HEAD before git push
lkc ci --rev origin/dev # run against a specific commit
lkc ci --help           # engine selection, CPU/memory/idle env vars
```

`lkc ci` reads `.github/workflows/*.yml` directly from the commit (leaving the working tree clean), runs `ubuntu-*` legs in Docker (picking `DOCKER_HOST`, then the active Docker context, then an on-demand Colima `lkc` profile that shuts itself down after `LKC_ENGINE_IDLE_MIN` minutes idle), runs `macos-*` legs natively on macOS, and reports `windows-*` legs as GitHub-only.

Repo-scoped secrets and variables are loaded from `~/.config/lkc/ci-secrets/<owner>/<name>.env` (mode `0600`) and `~/.config/lkc/ci-vars/<owner>/<name>.env`. Custom job images can live at `.looka/ci/<job>.Dockerfile`.

## Supported ecosystems

### Tier 1 (tested daily on real projects)

| Ecosystem | Manifests | Discovered commands |
|---|---|---|
| TypeScript / JavaScript | `package.json` (npm, pnpm, yarn, bun; monorepo hoisting) | install, build, typecheck (`tsc --noEmit` fallback), lint, test, dev/start |
| Python | `pyproject.toml`, `setup.py`, `requirements.txt` (`uv.lock` and hoisted `.venv`) | `uv sync` / pip install, `pytest`, `ruff`, `mypy` / `pyright` (checks actual tool presence) |
| Rust | `Cargo.toml` (workspaces) | `cargo build`, `cargo check`, `cargo clippy -D warnings`, `cargo test`, `cargo run` |
| Go | `go.mod` | `go build ./...`, `go vet ./...`, `go test ./...` |
| Godot 4 | `project.godot` | `--import` (typecheck), headless `extends SceneTree` runners in `qa/`, `test/`, `tests/` |
| Make | `Makefile` | `build`, `check`/`typecheck`, `lint`, `test` targets |

### Experimental (fixture-tested or host-SDK dependent)

| Ecosystem | Manifests | Notes |
|---|---|---|
| CMake (C/C++) | `CMakeLists.txt` | `cmake -S . -B build`, `ctest --no-tests=error`; fixture-tested |
| Flutter | `pubspec.yaml` | `flutter pub get`, `flutter analyze`, `flutter test`; fixture-tested |
| Gradle (Java/Kotlin) | `build.gradle`, `build.gradle.kts` | `./gradlew` or `gradle` build and test; fixture-tested |
| Xcode / iOS Simulator | `*.xcodeproj` | `xcodebuild` (no signing) plus simulator launch/crash capture in `probe`; macOS + Xcode only |
| Unity | `ProjectSettings/ProjectVersion.txt` | Editor discovery from Unity Hub / `UNITY_PATH`, batch compile, EditMode tests; fixture-tested only |
| Unreal | `*.uproject` | `Build.sh`, `Automation RunTests`; fixture-tested only |

Experimental ecosystems run only when their toolchain or editor is installed; otherwise they are reported as skipped, never as passing.

## Measured results

All numbers below come from [docs/benchmark.md](docs/benchmark.md) and the scripts under `bench/` on the author's repositories (TypeScript/Next.js, Python, Rust, Godot):

- **Breaking vs harmless edits (`bench/mutation.py`, 5 repos, 60 harmless edits, 24 detectable mutants):** `lkc verify --changed` caught **24/24** bugs with **0/60** false alarms (median 25 s). Running the full test suite also caught 24/24 bugs but raised **12/60** false alarms (every harmless edit in the repo whose `HEAD` already had a failing DB test).
- **CI service replication (`--ci`):** on that same Next.js + Prisma repo, replicating the CI job's env and local Postgres took the test suite from 1 failing DB test to **2825/2825** passing and turned 500 responses in `probe` into rendered pages.
- **Context retrieval (`bench/retrieval.py`, 120 held-out commits across 6 repos):** `lkc context` ranked a modified file first in **52.5%** of commits (MRR **0.647**, median 561 ms) vs **37.5%** for BM25 (MRR 0.517, p = 0.002 hit@1, p = 0.004 MRR), **25.8%** for grep, and **10.0%** for aider's repo-map (17.9 s, evaluated out of the box as a retriever).
- **Agent solve rate (honest negative result):** across 57 paired SWE-bench-style runs on Sonnet (`bench/agent_tasks.py`: 22/57 vs 19/57, per task 3 better, 0 worse, 35 tied, p = 0.25) and 26 tasks on Haiku (14/26 vs 14/26, p = 1.0), **there was no statistically supported lift in task completion**, and wall time roughly doubled. In the Stop-hook A/B (`bench/gate_ab.py`, 117 paired `claude -p` runs), solve rate was flat (67/117 vs 69/117, p = 0.63); 0 gated runs vs 5 ungated runs ended with introduced lint failures (p = 0.062, indicative only). Gate speed work cut gated median wall time on the largest repo from 198-236 s to 99-103 s (54-60 s ungated).

LookaCore's measured value is in deterministic verification (separating introduced failures from pre-existing noise, local CI execution, runtime probes, and cross-stack contract checks), not in making frontier models solve more small-repo tasks by themselves.

## Also included

### Repo intelligence and MCP

```bash
lkc map                                   # components, toolchains, commands
lkc context "cap discount coupons at 50%" # ranked files, outlines, snippets (~4k tokens default)
lkc outline src/cart.rs                   # declared symbols
lkc impact src/pricing.rs                 # consumers and affected tests (3-hop import graph)
lkc impact --base origin/main             # impact of commits since merge-base + working tree
cargo build 2>&1 | lkc diagnose           # normalized diagnostics from stdin
```

`lkc mcp` serves `looka_map`, `looka_context`, `looka_outline`, `looka_impact`, `looka_verify`, `looka_probe`, and `looka_diagnose` over stdio:

```bash
claude mcp add looka -- lkc mcp
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.looka]
command = "lkc"
args = ["mcp"]
```

Cursor (`.cursor/mcp.json`): `{"mcpServers": {"looka": {"command": "lkc", "args": ["mcp"]}}}`

### Runtime probe (`lkc probe`)

Starts the app or game and observes actual behavior:

- **Web apps (Next.js, Vite, Nuxt, SvelteKit, Express, Fastify, Hono, Astro) and static sites:** launches the discovered `dev`/`start` script (or a built-in static server for `index.html`), crawls routes and links, checks HTTP 5xx, 404 links, missing assets, server-log errors, and runs headless Chromium (Chrome, Chromium, Brave, Edge, or `LOOKA_BROWSER`, WebGL via SwiftShader) for source-mapped JS runtime errors and blank-frame screenshots.
- **Godot 4 games:** runs `godot --headless --path . --quit-after 600` and parses `SCRIPT ERROR` / parse errors with `res://file.gd:line`.
- **iOS apps (`*.xcodeproj`, macOS):** builds into `<root>/.looka/ios-dd`, launches in an iOS Simulator, captures Swift `Fatal error:` / crash report frames with `File.swift:line`, and takes a screenshot.

### Cross-stack HTTP contracts (`lkc contracts`)

Matches server endpoints (Next.js App Router and `pages/api`, Express/Fastify/Hono, FastAPI/Flask, axum, Go `net/http`) against client calls (`fetch`/axios/ky, Godot `HTTPRequest`, Unity `UnityWebRequest`, Python `requests`/`httpx`) to report broken calls and uncalled endpoints. `lkc impact` follows these contracts across stacks.

### 3D and game assets (`lkc assets`)

Inspects models, textures, and audio across three.js/R3F/Babylon/Phaser/Pixi, Godot 4, Unity, Unreal, and Blender: checks engine-specific budgets (for example flagging Draco-compressed glTF in Godot 4), tracks which scenes or scripts load each asset, and runs headless Blender inspection and per-engine exports (`lkc assets inspect`, `lkc assets export --for three|godot|unity|unreal`).

## Development

```bash
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

The iOS Simulator crash test is opt-in so `cargo test` does not trigger macOS Crash Reporter dialogs: run `LOOKA_SIM_TESTS=1 cargo test --test cli probe_ios_app` when testing simulator probes.

Domain terms: [CONTEXT.md](CONTEXT.md). Benchmarks and reproduction commands: [docs/benchmark.md](docs/benchmark.md).

## License

MIT, see [LICENSE](LICENSE).
