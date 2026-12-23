# AGENTS.md

Guidelines for AI coding agents working in this repository.

## Rule 0

If Goku gives a direct instruction, follow it. Project-local guidance exists to encode standing preferences, not to overrule the user.

## Integrating with Beads (dependency-aware task planning)

Beads provides a lightweight, dependency-aware issue database and a CLI (`br`) for selecting "ready work," setting priorities, and tracking status.

**Important:** `br` is non-invasive. It NEVER executes git commands. After `br sync --flush-only`, you must manually run `git add .beads/ && git commit`.

### Workflow Pattern

1. **Start**: Run `br ready` to find actionable work
2. **Claim**: Use `br update <id> --status=in_progress`
3. **Work**: Implement the task
4. **Complete**: Use `br close <id>`
5. **Sync**: Run `br sync --flush-only` then manually commit

### Key Concepts

- **Dependencies**: Issues can block other issues. `br ready` shows only unblocked work.
- **Priority**: P0=critical, P1=high, P2=medium, P3=low, P4=backlog (use numbers, not words)
- **Types**: task, bug, feature, epic, docs. Type, label, and priority filter and
  rank; only status (`deferred`, `in_progress`, `closed`) or a blocking dep
  removes a bead from `br ready` and `bv`.
- **Blocking**: `br dep add <issue> <depends-on>` to add dependencies
- **Deferring**: `br defer <id> --transition-comment "…"` parks a bead waiting
  on something no agent can supply. It leaves `br ready` and `bv`; its
  dependents stay blocked.
- **Local-only**: `br create --ephemeral` keeps a bead in this clone's database
  and out of `issues.jsonl`, so it never reaches git. Use it for problems with
  the owner's own machines and setup. Unlike any type or label, it also keeps
  the bead out of `br ready`. A local-only bead may depend on a tracked one, but
  a tracked bead never depends on a local-only one.

### Commands

```bash
# Essentials
br update <id> --claim --transition-comment "claim: <files>" --json
br close <id> --reason "..." --transition-comment "done: <evidence> · found: <ids>"
br defer <id> --transition-comment "NEEDS OWNER: ..."
br undefer <id> --transition-comment "answered: ..."

# Querying
br list --json                                # Filter with --type/--status/--label etc.
br lint <ids> --json                          # Missing sections on beads you touched

# Dependencies
br create "..." --deps discovered-from:<id>   # Work found while doing <id>
br epic close-eligible                        # Close epics whose children are all closed

# Sync
br sync --flush-only                          # DB → JSONL
br sync --import-only                         # JSONL → DB

# Health
br doctor
```

### Stale Claims and Reclaiming Abandoned Work

`br ready` excludes `in_progress` beads, so a crashed or abandoned session can
hide work indefinitely. Do not treat every old claim as free work. Reclaim only
after you have evidence from the bead metadata and coordination trail.

Use this rule of thumb:

- Agent swarm claim: stale candidate after two hours without an `updated_at`
  change, unless the human operator explicitly says the pane/session is dead.
- Human or unclear claim: stale candidate after one business day.
- Any claim with live agent reservations, recent comments, or visible dirty
  work in the same files is not abandoned.

### Blocked on a Human

Beads are for agents. Never file a bead whose next step belongs to a person:
no owner beads, no questions addressed to the owner, no placeholders that
wait for an answer.

Decide first. README.md is the product contract so where it answers, that is
the answer. Where it is silent, choose, record why in the bead, and extend
README.md if the choice changes what the product promises. A choice with a
sensible default is a choice: take the default and comment `decided: …`.

Defer only for what no agent can supply: a secret, a physical device, a
file only the owner has, or a change to something README.md already
promises. Defer the bead that is stuck, not a new one:

```bash
br defer <id> --transition-comment "NEEDS OWNER: <what> · <why no agent can> · <what the answer changes>"
```

Waiting on a date or an external event instead: `br defer <id> --until +7d`.
Waiting on another bead: that is a dependency, not a deferral. The exception
is a local-only bead, because a tracked bead never depends on an `--ephemeral`
one. Defer the tracked bead with a reason that names no private machine, and
undefer it when the local bead closes.

### Best Practices

- Beads are for **agent-ready implementation work**; nothing in the tracker is
  addressed to a person: decide or defer (§ Blocked on a Human)
- Living artifacts (docs, vision, decision records) are a single bead with
  `--status pinned --type docs`, updated with comments
- Every status change carries `--transition-comment`: what changed, why, what
  is next
- Work found while doing a bead is filed with `--deps discovered-from:<id>`
- Use `--json` to get structured output for parsing
- If `br ready` is empty, check deferred issues, then local-only ones with
  `br list --json | jq '.issues[] | select(.ephemeral)'`
- Update status as you work (in_progress → closed)
- Use descriptive titles and appropriate priority/type/labels
- `br lint <ids> --json` is clean for every bead you created or edited
- Always `br sync --flush-only && git add .beads/` before ending session

### Session Protocol

**Before ending any session, run this checklist:**

```bash
git status              # Check what changed
git add <files>         # Stage code changes
br lint <ids> --json    # Sections present on every bead you touched
br sync --flush-only    # Export beads to JSONL
git add .beads/         # Stage beads changes
git commit -m "..."     # Commit everything together
git push                # Push to remote
```

## UBS (Ultimate Bug Scanner)

**Golden Rule:** `ubs <changed-files>` before every commit, then act on the exit code:

| Exit | Meaning | Do |
|------|---------|----|
| 0 | No critical findings | Commit |
| 1 | Critical findings, or any warning under `--fail-on-warning` | Fix & re-run |
| 2 | The scan didn't finish: bad arguments, an environment error, or a scanner that timed out, crashed or hit its analysis limit | Not a pass. Fix the arguments or environment; if a scanner hit its limit, fix what it did report and say the scan was partial |
| 3 | Nothing scanned: UBS has no scanner for these files' languages | Not a pass, and nothing to fix. Say so and move on |

Never set `UBS_ALLOW_PARTIAL` or `UBS_ALLOW_NO_SCAN` to turn a 2 or 3 into a 0.

### Commands

```bash
ubs file1 file2                         # Specific files (< 1s) - USE THIS
ubs $(git diff --name-only --cached)    # Staged files - before commit
ubs --ci --fail-on-warning .            # CI mode - before PR
ubs .                                   # Whole project (ignores target/, Cargo.lock)
```

### Output Format

```
⚠️  Category (N errors)
    file.ts:42:5 – Issue description
    💡 Suggested fix
Exit code: 1
```

Parse: `file:line:col` → location | 💡 → how to fix | Exit 0 pass · 1 fix · 2 incomplete · 3 not scanned

### Fix Workflow

1. Read finding → category + fix suggestion
2. Navigate `file:line:col` → view context
3. Verify real issue (not false positive)
4. Fix root cause (not symptom)
5. Re-run `ubs <file>` → exit 0 (or 3 when UBS has no scanner for that language)
6. Commit

### Bug Severity

- **Critical (always fix):** Memory safety, use-after-free, data races, SQL injection
- **Important (production):** Unwrap panics, resource leaks, overflow checks
- **Contextual (judgment):** TODO/FIXME, println! debugging

## Code Editing Discipline

Work happens on `main`. Do not create feature branches unless the user explicitly asks for one.

### No Script-Based Changes

**NEVER** run a script that processes/changes code files in this repo. Brittle regex-based transformations create far more problems than they solve.

- **Always make code changes manually**, even when there are many instances
- For many simple changes: use parallel subagents
- For subtle/complex changes: do them methodically yourself

## Cross-session Messaging

Coordinate with the `SendMessage` and `ListAgents` tools in multi-agent sessions. Treat unrecognized working-tree changes as peer work. Do not revert or overwrite them.

## Interactive Terminal

If an interactive terminal is needed for sending keys, use `hc`. Run `hc --skill` for help.

## Landing the Plane (Session Completion)

**When ending a work session**, you MUST complete ALL steps below.

**MANDATORY WORKFLOW:**

1. **File issues for remaining work** - Create issues for anything that needs follow-up. Trouble with the owner's own machines or setup goes in an `--ephemeral` bead, so it is recorded without being published.
2. **Update issue status** - Close finished work, update in-progress items
3. **Sync beads** - `br sync --flush-only` to export to JSONL
4. **Commit and push** - `git add .beads/` alongside your code changes, then commit and push. The flush alone changes nothing for anyone else: `issues.jsonl` is tracked, and leaving it uncommitted is what leaves every other box stale. Full sequence in § Session Protocol.

## casr (Cross Agent Session Resumer) — This Project

casr is a high-fidelity Rust CLI that lets users resume sessions across AI coding providers by converting through a canonical intermediate representation (IR).

### What It Does

Converts AI coding assistant sessions between providers (Claude Code, Codex, Gemini CLI, Antigravity CLI, Aider, Amp, ChatGPT, Cline, Cursor, OpenCode, Clawdbot, Factory, OpenClaw, Pi Agent, Kiro CLI, Grok Build, Vibe) so you can resume work in a different tool without losing conversation context.

### Architecture

```
CLI Input
  -> Provider Detection + Session Discovery
  -> Read Native Session Format (source provider)
  -> CanonicalSession IR
  -> Translate Source Harness Records (cross-provider only)
  -> Validation + Warnings
  -> Context Budget (cross-provider only)
  -> Write Native Session Format (target provider)
  -> Read-back Verification
  -> Hand Over to Target (Codex: migrate to paginated history)
  -> Print Target Resume Command
```

### Project Structure

```
cross_agent_session_resumer/
├── Cargo.toml                        # Single crate (not a workspace)
├── build.rs                          # vergen-gitcl build metadata
├── src/
│   ├── main.rs                       # Clap CLI and output rendering
│   ├── lib.rs                        # Public library entry points
│   ├── model.rs                      # Canonical session/message types + normalization helpers
│   ├── discovery.rs                  # Provider registry, detection, cross-provider session lookup
│   ├── pipeline.rs                   # Detect->read->translate->validate->write->verify orchestration
│   ├── error.rs                      # Actionable typed errors (thiserror)
│   ├── responses.rs                  # Typed structs for every `--json` output
│   ├── subprocess.rs                 # Runs a target's own CLI with a time limit (Codex, OpenCode, OpenClaw)
│   ├── private_files.rs              # Creates files and folders that only their owner can open
│   └── providers/
│       ├── mod.rs                    # Provider trait + provider wiring
│       ├── json_lines.rs             # Reads files with a JSON value on each line
│       ├── claude_code.rs            # Claude Code reader/writer + harness record translation
│       ├── codex.rs                  # Codex reader/writer
│       ├── gemini.rs                 # Gemini CLI reader/writer
│       ├── antigravity.rs            # Antigravity CLI reader (read/resume only)
│       ├── aider.rs                  # Aider reader/writer
│       ├── amp.rs                    # Amp reader/writer
│       ├── chatgpt.rs                # ChatGPT reader/writer
│       ├── cline.rs                  # Cline reader/writer
│       ├── cursor.rs                 # Cursor reader/writer
│       ├── opencode.rs               # OpenCode reader/writer
│       ├── opencode/import.rs        # Hands sessions to `opencode session import`
│       ├── clawdbot.rs               # Clawdbot reader/writer
│       ├── factory.rs                # Factory reader/writer
│       ├── openclaw.rs               # OpenClaw reader/writer
│       ├── openclaw/import.rs        # Hands sessions to OpenClaw's own import
│       ├── openclaw/store.rs         # OpenClaw's folders and database
│       ├── openclaw/tree.rs          # Which entries of an OpenClaw session are live
│       ├── pi_agent.rs               # Pi Agent reader/writer
│       ├── kiro.rs                   # Kiro CLI reader/writer
│       ├── grok.rs                   # Grok Build reader/writer
│       ├── vibe.rs                   # Vibe reader/writer
│       └── vibe/unified.rs           # Reads the store of current Vibe
├── tests/                            # Integration tests
├── scripts/                          # E2E and smoke test scripts
└── docs/                             # Design docs and porting notes
```

### Key Files

| File | Purpose |
|------|---------|
| `src/main.rs` | Clap CLI and output rendering |
| `src/lib.rs` | Public library entry points |
| `src/model.rs` | Canonical session/message types + normalization helpers |
| `src/discovery.rs` | Provider registry, detection, cross-provider session lookup |
| `src/pipeline.rs` | Detect->read->translate->validate->write->verify orchestration |
| `src/error.rs` | Actionable typed errors (`thiserror`) |
| `src/responses.rs` | Typed structs for every `--json` output |
| `src/providers/mod.rs` | `Provider` trait + provider wiring |
| `src/providers/claude_code.rs` | Claude Code reader/writer |
| `src/providers/codex.rs` | Codex reader/writer |
| `src/providers/gemini.rs` | Gemini reader/writer |
| `scripts/e2e_test.sh` | End-to-end conversion matrix tests |

### Provider System

- casr is built around a `Provider` trait (`detect`, `session_roots`, `owns_session`, `read_session`, `write_session`, `resume_command`), plus hooks with defaults: `list_sessions`, `find_session` (`owns_session` with warnings), `store_problems` (databases casr can't read, for `list --json`, `providers` and the not-found error), `capabilities` (what `casr providers --json` and the `<TARGET>` help report), `check_target` and `check_session` (target side, refusals that dry runs have to report too), `translate_harness_records` (source side), `render_harness_context`, `stores_tool_blocks`, `keeps_results_with_calls` and `storable_text` (target side), `rollback_write` (target side, when read-back verification fails; deletes the written files by default, so targets that share a file or database override it) and `finish_write` (target side, after read-back verification; Codex runs `codex migrate-rollouts` there).
- Core aliases:
  - `cc` -> Claude Code
  - `cod` -> Codex
  - `agy` -> Antigravity CLI (read/resume only; `agy --conversation <uuid>`)
  - `gmi` -> Gemini CLI (legacy)
  - `grk` -> Grok Build (read + write; `grok --resume <session-id>`)
- Provider home overrides:
  - `CLAUDE_HOME`, then `CLAUDE_CONFIG_DIR` (Claude Code's own variable); resolved in one place, `claude_home()` in `claude_code.rs`
  - `CODEX_HOME`
  - `GEMINI_HOME`, then `GEMINI_CLI_HOME` (Gemini CLI's own variable; the data is in `.gemini` inside it); resolved in one place, `gemini_home()` in `gemini.rs`. Antigravity follows `GEMINI_HOME` only, since `agy` reads no such variable
  - `PI_AGENT_HOME`, then Pi's own `PI_CODING_AGENT_SESSION_DIR`, `sessionDir` setting and `PI_CODING_AGENT_DIR`; resolved in `resolve_sessions_dir` in `pi_agent.rs`
  - `VIBE_HOME`, Vibe's own variable for its home folder; sessions are in `logs/session` inside it. casr used to read it as the folder with the sessions, so that is a second place to read from (`session_roots` in `vibe.rs`), but never to write to
  - `OPENCODE_DB_PATH`, then `OPENCODE_HOME` (casr only), then `OPENCODE_DB` (OpenCode's own variable); resolved in `DbSearchRoots` in `opencode.rs`
  - OpenClaw's own `OPENCLAW_STATE_DIR`, then `OPENCLAW_HOME`; resolved in `Home::resolve` in `openclaw/store.rs`. OpenClaw reads `OPENCLAW_HOME` too, as the user's home folder. If it is none, it means casr's older use of the name: a folder with session files. The state folder comes first here, so tests that set `OPENCLAW_HOME` have to unset `OPENCLAW_STATE_DIR`

### CLI Surface

- Primary flow: `casr resume <target-alias> <session-id>` (shorthand: `casr -cod <session-id>`)
- `<session-id>` can be the first 8 or more characters of an ID, if they fit one session (`resolve_by_start` in `discovery.rs`). A whole ID always wins.
- Inspection flows:
  - `casr list`
  - `casr info <session-id>`
  - `casr providers`
- Power flags:
  - `--dry-run`
  - `--force`
  - `--json`
  - `--source <alias_or_path>`
  - `--verbose`
  - `--trace`
  - `--enrich`
  - `--workspace <path>` (folder to stamp into the target session)
  - `--max-context-tokens <n>` (default 200000; 0 = unlimited)
  - `--max-tool-output <chars>` (default 4000; 0 = unlimited)
  - `--keep-reasoning`

### Output Modes

This tool has two output modes:

- **Human-readable CLI output:** Colorized progress, warnings, and next-step resume command
- **JSON output (`--json`):** Structured machine-readable output for automation

Output behavior:

- **Success:** Summary of source provider, conversion result, and exact resume command
- **Dry run:** What would be converted/written without filesystem changes
- **Error:** Actionable message with remediation hints
- **--version/-V:** Version info with build metadata
- **--help/-h:** Usage information

Colors are automatically disabled when stderr is not a TTY (e.g., piped to file).

### Adding New Providers

1. Implement `Provider` in `src/providers/<provider>.rs`
2. Add provider to the default registry wiring
3. Implement `detect()` and path probes with env override support
4. Implement `read_session()` into canonical IR
5. Implement `write_session()` back to provider-native format
6. Add fixtures + reader/writer tests + round-trip tests
7. Add e2e coverage for conversion paths involving the new provider
8. Update CLI docs and provider alias mapping

### Provider Format Notes (for contributors)

- **Round-trip fidelity first:** Preserve provider-specific fields in `session.metadata` and `message.extra` whenever they do not map cleanly to canonical fields.
- **Graceful parsing:** Malformed lines/events should be skipped with warnings when possible; only fail hard when the session is unusable.
- **Timestamp normalization:** Accept ISO-8601, epoch seconds, and epoch milliseconds; canonicalize to epoch millis internally.
- **Workspace handling:** Prefer explicit workspace fields, then heuristic extraction. Never invent ungrounded paths. When a session moved between folders, use the latest one.
- **Harness records:** Agents record notes for their own model as user messages (Claude Code: `!` command caveats and output, `<system-reminder>`s, skill bodies, slash-command echoes). The source provider translates them into `HarnessContext` in `translate_harness_records`; the target renders that natively in `render_harness_context` (plain text by default). Same-provider conversions keep them untouched.
- **Branches:** A Claude Code session file is a tree (`parentUuid`, or `logicalParentUuid` across a compaction). A rewind or `--fork-session` leaves the abandoned branch in the file; the reader keeps the live branch (`RecordTree` in `claude_code.rs`). Branching is also routine (parallel tool calls, interrupted `!` commands, compactions), so only branches the user rewound past are dropped. Codex instead continues a rewound thread in a new rollout file whose `session_meta` points back with `history_base`; the reader joins the files (`base_segments` in `codex.rs`). Pi's file is a tree too (`parentId`), with an exact rule: the last entry is the current position, and the path from it to the root is the conversation (`live_entries` in `pi_agent.rs`). OpenClaw has Pi's entries, but its last entry is not always the current position, and a `reset` entry starts over (`openclaw/tree.rs`, a port of OpenClaw's own rules).
- **Tests:** Prefer targeted tests in `src/providers/*.rs`, `src/model.rs`, and `src/pipeline.rs`.
  - `cargo test providers`
  - `cargo test model`
  - `cargo test pipeline`
  - Add positive and negative fixtures for each provider format variation.

### Performance Requirements

casr runs in interactive CLI loops, so latency matters:

- Fast provider detection with minimal filesystem probes
- Early short-circuit session ID ownership checks
- Streaming-friendly JSONL parsing for large sessions
- No unnecessary allocations in hot discovery/parsing paths
- Conversion should remain responsive for long multi-hundred-message sessions

### Key Design Decisions

- **Canonical IR** as the central pivot format — all providers read into and write from `CanonicalSession`
- **Private files** — conversations can hold secrets, so writers create files with `atomic_write` or `private_files.rs`, never with `std::fs` directly
- **Read-back verification** — after writing, re-read the output and compare to catch serialization bugs
- **Actionable errors** — every error type includes remediation hints for the user
- **Provider auto-detection** — probes filesystem in priority order, short-circuits on first match
- **Streaming JSONL** — large sessions parsed line-by-line, not loaded entirely into memory
- **Build metadata via vergen** — `--version` shows git SHA, build timestamp, rustc version
- **Sigstore-signed releases** — binary authenticity verification via cosign

## Testing

### Testing Policy

Every module includes inline `#[cfg(test)]` unit tests alongside the implementation. Tests must cover:

- Happy path
- Edge cases (empty input, max values, boundary conditions)
- Error conditions

Integration tests live in the `tests/` directory.

### Unit Tests

```bash
# Run all tests
cargo test

# Run with output
cargo test -- --nocapture

# Run specific test module
cargo test model
cargo test providers
cargo test pipeline
cargo test discovery
```

### End-to-End Testing

```bash
# Run the E2E test script
./scripts/e2e_test.sh

# After a change to a writer: do the installed CLIs still read its sessions?
# Runs in a sandbox without network and never sees the real home.
bash scripts/sandboxed_cli_smoke.sh

# Or test manually
cargo run --release -- providers
cargo run --release -- list --limit 10

cargo run --release -- resume cc <session-id> --dry-run
# Should show planned conversion without writing files
```

### Test Categories

Unit tests live inline in `src/` (`cargo test --lib`). Integration suites in `tests/`:

| File | Covers |
|------|--------|
| `cli_e2e_test.rs` | End-to-end CLI: conversions, output, error paths |
| `pipeline_test.rs` | `ConversionPipeline` with mock error injection and real providers |
| `roundtrip_test.rs` | Round-trip fidelity across core and extended provider paths |
| `real_world_roundtrip_test.rs` | Round-trip matrix over sanitized real sessions |
| `writer_test.rs` | Writers across providers |
| `golden_output_test.rs` | Writer golden-output conformance |
| `fixtures_test.rs` | Parsing the fixture corpus |
| `cass_parity_test.rs` | Reader parity with CASS |
| `discovery_test.rs` | Provider detection + session discovery |
| `invalid_session_id_test.rs` | Invalid session ID formats in discovery |
| `json_contract_test.rs` | Every `--json` output contract |
| `error_paths_test.rs` | Provider read/write failures |
| `malformed_input_test.rs` | Malformed input tolerance, all providers |
| `corrupted_sqlite_test.rs` | Corrupted SQLite (Cursor, OpenCode, OpenClaw) |
| `atomic_write_test.rs` | Atomic writes for real providers |
| `scalability_test.rs` | Discovery + reader scalability regression |
| `trace_event_test.rs`, `verbose_trace_test.rs` | Trace events and `--verbose`/`--trace` output |
| `pipeline_trace_test.rs` | Trace events of a conversion, captured in process. One test only: see the note in the file |
| `grok_test.rs`, `kiro_test.rs`, `opencode_v2_test.rs` | Provider-specific integration |
| `openclaw_db_test.rs` | OpenClaw's databases through the CLI: every agent, compressed and archived entries, older and damaged databases, and the import into one with every failure. Builds the databases itself |
| `opencode_import_test.rs` | Handing sessions to `opencode session import`: success, every failure, and the documents (golden files in `tests/fixtures/opencode/`) |
| `antigravity_fixture_test.rs` | Generates the synthetic Antigravity conversations and checks the committed files against it. How to regenerate: see the top of the file |

`test_env.rs` is a helper that serializes access to process-global environment variables, not a suite.

`fake_opencode/` is a stand-in for `opencode`. A test that converts into OpenCode must put it on `PATH` (`fake_opencode::env()`) and use a workspace folder that exists. Otherwise it runs the developer's own OpenCode.

`fake_openclaw/` is the same for `openclaw`. Only `openclaw_db_test.rs` uses it. All other tests set `OPENCLAW_HOME` to a folder that is no home of OpenClaw, where casr writes files and runs nothing.

### Test Fixtures

Test fixtures are stored in `tests/fixtures/` with per-provider format samples and expected canonical outputs.

## CI/CD Pipeline

### Jobs Overview

All jobs run on pushes and pull requests to `main`. Every job except `build` waits for `check`.

| Job | Purpose |
|-----|---------|
| `check` | Format, clippy, unit tests, CASS independence guardrail |
| `integration` | Integration tests (`cargo test --tests`) |
| `test-report` | Full suite as a libtest JSONL report, uploaded as an artifact |
| `coverage` | Coverage thresholds |
| `roundtrip` | Cross-provider fidelity matrix |
| `perf-regression` | Scalability regression + perf metrics artifact |
| `e2e` | End-to-end shell conversion tests |
| `build` | Release profile compile sanity |

### Check Job

- `cargo fmt --check` - Code formatting
- `cargo clippy --all-targets -- -D warnings` - Lints (pedantic + nursery enabled)
- `cargo test --lib` - Unit tests
- CASS independence guardrail - fails if `Cargo.toml` or `Cargo.lock` references `coding_agent_session_search`

UBS is not part of CI; run it locally before committing (see § UBS).

### Coverage Job

Runs `cargo llvm-cov` and enforces thresholds:

- **Overall:** >= 70%
- **src/model.rs:** >= 80%
- **src/pipeline.rs:** >= 80%

The lcov summary and HTML report are uploaded as a workflow artifact.

### Round-Trip Job

Runs `tests/roundtrip_test.rs` to enforce format fidelity: the core paths between Claude Code, Codex and Gemini, plus extended paths to and from the other providers.

Checks message count/role/content preservation and timestamp tolerance.

### E2E Job

Runs `./scripts/e2e_test.sh` with isolated provider homes (`CLAUDE_HOME`, `CODEX_HOME`, `GEMINI_HOME`) and validates:

- all conversion paths
- `--dry-run` and `--force`
- conflict handling + backup behavior
- JSON output mode
- verbose/trace diagnostics

### Perf Regression Job

Runs `tests/scalability_test.rs` on deterministic synthetic corpora and gates:

- session ID lookup latency (found and not-found budgets)
- per-provider reader throughput (messages per second)

It writes `perf-metrics.json`, which the job validates and uploads.

## Toolchain: Rust & Cargo

We only use **Cargo** in this project, NEVER any other package manager.

- **Edition:** Rust 2024 (nightly required — see `rust-toolchain.toml`)
- **Dependency versions:** Explicit versions for stability
- **Configuration:** Cargo.toml only (single crate, not a workspace)
- **Unsafe code:** Forbidden (`#![forbid(unsafe_code)]`)

### Key Dependencies

| Crate | Purpose |
|-------|---------|
| `clap` + `clap_complete` | CLI argument parsing and shell completions (`casr resume <target> <session-id>`) |
| `serde` + `serde_json` | Canonical session model + provider format parsing/writing |
| `anyhow` + `thiserror` | Internal propagation + actionable user-facing errors |
| `jiff` | Timestamp normalization and formatting (ISO-8601/RFC 3339, epoch seconds/millis, local time display) |
| `walkdir` + `dirs` + `which` | Provider detection and session discovery |
| `glob` | Pattern matching for file paths |
| `rusqlite` | SQLite session storage (bundled) |
| `uuid` | Target session ID generation |
| `sha2` | Content hashing for deduplication and integrity |
| `colored` | Terminal colors with TTY detection |
| `urlencoding` | URL encoding for provider path handling |
| `tracing` + `tracing-subscriber` | Structured debug/trace logging |
| `rich_rust` | Terminal table for `list` output |
| `rayon` | Parallel session scanning |
| `zstd` | Reading Codex's compressed rollouts (`.jsonl.zst`) |
| `flate2` | Reading compressed parts of Vibe's store (`.json.gz`) |
| `vergen-gitcl` | Build metadata embedding (build.rs) |

### Release Profile

The release build optimizes for runtime performance:

```toml
[profile.release]
opt-level = 3       # Optimize for runtime speed
lto = true          # Link-time optimization
codegen-units = 1   # Single codegen unit for better optimization
panic = "abort"     # Smaller binary, no unwinding overhead
strip = true        # Remove debug symbols
```
