# casr

<div align="center">
  <img src="casr_illustration.webp" alt="casr - Cross Agent Session Resumer">
</div>

<div align="center">

![Rust](https://img.shields.io/badge/Rust-2024%20nightly-orange)
![License](https://img.shields.io/badge/license-MIT%20%2B%20OpenAI%2FAnthropic%20rider-blue)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-blue)
[![Fork of](https://img.shields.io/badge/fork%20of-Dicklesworthstone%2Fcross__agent__session__resumer-lightgrey)](https://github.com/Dicklesworthstone/cross_agent_session_resumer)

</div>

**casr** (Cross Agent Session Resumer) converts a coding-agent session from one tool into another tool's native session format, so you can resume it there. It reads the source session into a canonical model, writes a native session file for the target (Claude Code, Codex, Gemini CLI and 13 more), reads the result back to verify it, and prints the exact resume command.

> **This is a fork.** [a44-io/cross_agent_session_resumer](https://github.com/a44-io/cross_agent_session_resumer) is a fork of [Dicklesworthstone/cross_agent_session_resumer](https://github.com/Dicklesworthstone/cross_agent_session_resumer), written by Jeffrey Emanuel. The fork fixes how sessions are written for Codex and translates Claude Code's harness records for other tools, as listed in [What this fork changes](#what-this-fork-changes). The upstream installer, the upstream release binaries and the `cross_agent_session_resumer` crate on crates.io are built from upstream and **do not include these changes**. This fork has no releases, so build it from source.

<div align="center">
<h3>Install this fork</h3>

```bash
cargo +nightly install --git https://github.com/a44-io/cross_agent_session_resumer --locked
```

</div>

**The main workflow.** Get a second opinion from Codex on the Claude Code session you are in.

```bash
# Inside Claude Code (the ! prefix runs a shell command):
! casr resume cod "$CLAUDE_CODE_SESSION_ID"

# Then, in a terminal, with the ID casr printed:
codex exec resume <new-session-id> "Review the approach in this session. What would you change?"
```

---

## Table of Contents

- [TL;DR](#tldr)
- [Quick Example](#quick-example)
- [What this fork changes](#what-this-fork-changes)
- [Second opinion from Codex on one Claude Code session](#second-opinion-from-codex-on-one-claude-code-session)
- [Design Philosophy](#design-philosophy)
- [How casr Compares](#how-casr-compares)
- [Supported Providers](#supported-providers)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [Commands](#commands)
- [JSON Output, Exit Codes and Errors](#json-output-exit-codes-and-errors)
- [Configuration](#configuration)
- [Architecture](#architecture)
- [The Conversion Pipeline](#the-conversion-pipeline)
- [Harness Record Translation](#harness-record-translation)
- [How Sessions Are Written for Codex](#how-sessions-are-written-for-codex)
- [Context Budget](#context-budget)
- [Canonical Session Model](#canonical-session-model)
- [Session Resolution](#session-resolution)
- [Validation Rules](#validation-rules)
- [Read-Back Verification and Atomic Writes](#read-back-verification-and-atomic-writes)
- [How `casr list` Works](#how-casr-list-works)
- [Provider Format Notes](#provider-format-notes)
- [Adding a New Provider](#adding-a-new-provider)
- [Repository Layout](#repository-layout)
- [Testing](#testing)
- [Troubleshooting](#troubleshooting)
- [Limitations](#limitations)
- [Editor and Terminal Integrations](#editor-and-terminal-integrations)
- [FAQ](#faq)
- [About Contributions](#about-contributions)
- [License](#license)

---

## TL;DR

**The problem.** Each coding agent stores sessions in its own format, in its own folder. A long Claude Code session can't be opened in Codex, and a Codex session can't be resumed in Claude Code. Copying the transcript by hand loses the tool calls, the structure and the project folder, and the receiving agent sees a wall of pasted text instead of a conversation.

**The solution.** casr finds the session by its ID across every installed tool, reads it into one canonical model, writes a session file in the target tool's native format, re-reads that file to check it, and prints the command that resumes it, such as `codex resume <id>` or `claude --resume <id>`.

### Why use casr?

| Feature | What it does |
|---|---|
| **One-command conversion** | `casr resume cod <session-id>` turns any supported session into a Codex session. `casr -cod <session-id>` is the same thing. |
| **17 providers** | Claude Code, Codex, Gemini CLI, Antigravity CLI (read only), Cursor, Cline, Aider, Amp, OpenCode, ChatGPT, ClawdBot, Vibe, Factory, OpenClaw, Pi-Agent, Kiro CLI and Grok Build. |
| **Native output** | Writes the target's real format: Claude Code JSONL, Codex rollout JSONL plus its thread index row, Gemini chat JSON, Cursor's SQLite store, and so on. |
| **Automatic source detection** | You give a session ID, and casr asks every installed provider whether it owns that ID. It stops with a clear error if two do. |
| **Read-back verification** | Every write is read back with the target's own reader and compared message by message. A mismatch rolls the write back. |
| **Safe writes** | Session files are written to a temp file, fsynced and renamed into place. Existing files are never overwritten without `--force`, and `--force` keeps a `.bak`. Only you can read the new files. The source session is only ever read. |
| **Harness translation** | `!` commands, folder changes and background notices from Claude Code and Codex, and Antigravity's system messages, become context records the target understands. Reminders, skill bodies, project instructions and local slash-command output are dropped. |
| **Context budget** | Cross-provider conversions drop the source agent's hidden reasoning, trim tool output to 4,000 characters each and cap history at about 200,000 tokens, while keeping the original task and the latest turns. |
| **Built for scripts and agents** | `--json` output for `resume`, `list`, `info` and `providers`, stable exit codes, typed error names. |

---

## Quick Example

```bash
# Which tools are installed, and where casr found their data
casr providers

# Sessions recorded in the current project folder, newest first, 10 per tool
casr list

# Every project, 20 per tool
casr list --all --limit 20

# Inspect one session and show its last few turns
casr info 019c3eae-94c3-7d73-9b2a-9edb18f1563b --peek

# Preview a conversion without writing anything
casr resume cc 019c3eae-94c3-7d73-9b2a-9edb18f1563b --dry-run

# Convert a Codex session into a Claude Code session
casr resume cc 019c3eae-94c3-7d73-9b2a-9edb18f1563b
#   ✓ Converted codex session to claude-code
#     ...
#     Resume: claude --resume <new-session-id>

# Shorthand for Claude Code, Codex and Gemini CLI targets
casr -cc  019c3eae-94c3-7d73-9b2a-9edb18f1563b   # Claude Code
casr -cod 40f2cb68-fed7-4cee-83de-2b63ba9b7813   # Codex
casr -gmi 40f2cb68-fed7-4cee-83de-2b63ba9b7813   # Gemini CLI

# From inside a Claude Code session: hand this session to Codex
! casr resume cod "$CLAUDE_CODE_SESSION_ID"
```

---

## What this fork changes

The fork's commits sit on top of upstream commit `fddac72` (`git log --stat fddac72..HEAD` lists them). Changes 1 to 7 serve one goal, which is to convert a Claude Code session into a session Codex can actually use. Change 8 is about the other targets, change 9 about Codex as the source, change 10 about where Claude Code keeps its sessions, change 11 about message order in ChatGPT and OpenCode, change 12 about Gemini and Pi as targets, changes 13 and 14 about Antigravity as the source, change 15 about tool calls in Cline, Amp and OpenClaw, change 16 about Aider as a target, changes 17 and 18 about tool calls and results in all others, change 19 about OpenCode as a target, change 20 about finding a session by its ID, change 21 about which targets work, changes 22 and 23 about OpenClaw and Vibe, as the source and as a target, change 24 about who can read what casr writes, and change 25 about Amp as the source.

| # | Area | Before (upstream) | After (this fork) |
|---|---|---|---|
| 1 | **Codex writer** | User prompts were written only as `event_msg/user_message` UI events, so the Codex model never saw them on resume. Assistant replies were written only as `response_item`s, so the Codex UI showed none of them. Tool calls and results were written as `tool_use`/`tool_result` content blocks, which Codex's content parser does not accept, so Codex discarded every message that carried one, text included. | Each user prompt is written both as a `response_item` message (what the model replays on resume) and as an `event_msg/user_message` (what the Codex UI shows). Each assistant reply is mirrored to an `agent_message` event. Tool calls and results become text blocks rendered the way Codex's own importer renders other agents' tools (`[external_agent_tool_call: Name]` … `[/external_agent_tool_call]`), and each block carries the structured call or result in a `casr_tool_call`/`casr_tool_result` field, which Codex ignores and casr reads back losslessly. |
| 2 | **Pipeline, Codex target** | Messages that held only tool calls or results got `[Tool: …]`/`[Tool Output] …` text pasted into their content, and the Codex writer also rendered the call or result, so Codex saw every tool output twice. | The pipeline skips that text for Codex, as it already did for Claude Code. |
| 3 | **Claude Code reader, workspace** | The workspace was the first `cwd` in the file. A session that moved with `/cd` converted with its starting folder, so Codex resumed there and loaded that folder's `AGENTS.md`. | The workspace is the session's **latest** `cwd`, the folder Claude Code itself files a moved session under. Codex resumes in that folder and loads its `AGENTS.md`. The recorded git branch follows that folder and is dropped when the session leaves a repository. |
| 4 | **New step, harness record translation** | Claude Code's notes for its own model (the caveat before a `!` command, `<system-reminder>` blocks, skill bodies, slash-command echoes and their local output) were copied verbatim, so Codex showed them as things the user typed, worded for Claude. | For cross-provider conversions the source provider translates its own records (`Provider::translate_harness_records`) into `model::HarnessContext` values, and the target renders them (`Provider::render_harness_context`, plain text by default). Codex renders them as its own context records, for the model only. Details in [Harness Record Translation](#harness-record-translation). Same-provider conversions are unchanged. |
| 5 | **Context budget** | The budget pinned `messages[0]` as "the task". Any synthetic context placed first (an `--enrich` notice, the folder a moved session started in) would be pinned instead of the real first prompt, which could then be dropped. | The budget pins everything up to and including the first message that is not synthetic, so synthetic context can't push out the real first prompt. |
| 6 | **Claude Code reader, rewinds and forks** | Every entry was read in file order. Rewinding to an earlier message, or resuming one with `claude --fork-session`, leaves the abandoned branch in the file, so a question asked again appeared twice, each copy followed by its own answer. | The reader follows the `parentUuid` tree and keeps the live branch. Details in [Claude Code](#claude-code) under Provider Format Notes. |
| 7 | **Codex, paginated history** | The thread was left in Codex's legacy history format. Codex resumed it, but rewinding or editing a prompt failed with `thread/revert only supports paginated threads`. | Once the conversion verifies, casr runs Codex's own `codex migrate-rollouts --thread <id> --apply`, which moves the thread to paginated history and keeps the model-visible history byte for byte. Details in [Paginated history](#paginated-history). |
| 8 | **Session IDs, other writers** | ClawdBot, Vibe, Factory, OpenClaw, OpenCode and Pi-Agent sessions kept the source session's ID. Converting a session again failed with `SessionConflict`, the source ID then matched several providers, and `--enrich --force` within one provider replaced the source session. | Every writer mints a new ID, and the pipeline rejects a writer that returns the source's. |
| 9 | **Codex reader, rewinds and lookup** | Codex continues a rewound thread in a second rollout file. casr read only the first one, so it converted the abandoned turns and none of the new ones. Any ending of an ID also matched, so `casr resume cc 41` converted some session whose ID ends in `41`. | casr takes the thread's newest file and reads the earlier files it continues, up to where each one was left. Rollouts that Codex has compressed (`.jsonl.zst`), which casr used to skip, are read too. The ending of an ID matches nothing. Details in [Reading Codex sessions](#reading-codex-sessions). |
| 10 | **Claude Code, several accounts** | casr looked only in `CLAUDE_HOME` or `~/.claude` and ignored `CLAUDE_CONFIG_DIR`, the variable Claude Code itself reads. Sessions of a second account weren't found, and conversions into Claude Code landed in the first account. | Without `CLAUDE_HOME`, casr reads and writes in `CLAUDE_CONFIG_DIR`. |
| 11 | **ChatGPT and OpenCode, message order** | Messages without a time, or with the same one, were read back in random order. Cline and Aider record no times, so converting their sessions to ChatGPT or OpenCode usually failed verification. | ChatGPT messages follow the links between them, and OpenCode messages keep the order they were written in. |
| 12 | **Gemini and Pi writers, foreign records** | The Gemini writer copied fields from the source's raw records into its own files. ChatGPT's content has a shape Gemini can't read, so that conversion always failed. The Pi writer copied token counts the same way. | Both reuse a raw record only if it is in their own format, and build everything else from the canonical message. |
| 13 | **Antigravity reader, workspace and list** | casr never knew the folder of an Antigravity conversation. `casr list` showed none of them for any project, and conversions landed in the current folder. `casr list --all` was full of untitled subagents and empty conversations. | casr reads the folder from Antigravity's database, and lists only conversations the user started. |
| 14 | **Antigravity reader, tool calls** | Tool results were read as things the assistant said, and the calls had no IDs. Claude Code got calls without an answer, and messages from background tasks looked typed by the user. Long answers and results lost their middle without a warning. | Each result is paired with its call, and system steps go through harness record translation. Long texts come whole from the database, and a warning counts those it doesn't have. For the paired results, Cursor and Codex as targets now store tool results as the user's side. Cursor rejected such sessions before, and Codex got a role that OpenAI's API doesn't accept. The Codex reader keeps parallel results that have the same time. |
| 15 | **Cline, Amp and OpenClaw, tool calls** | A session in which the assistant called a tool without writing any text always failed verification, which is nearly every session with tools. The call was stored as text and as a block. Cline's reader skipped messages with only tool results. A text the user added to a tool result was lost on the way to Claude Code. | All three store each call and result once, as native blocks, and read them back with their IDs. |
| 16 | **Aider as a target** | Nearly every real session failed verification. Messages of the same role merged, a prompt with several lines was split up, and headings, quotes and code comments in an answer were lost or given to someone else. Aider would not have shown its model any tool output. `--enrich` also failed for ChatGPT, whose reader skips system messages. | casr writes what Aider's own parser reads back as the same conversation. ChatGPT files mark the system messages casr wrote, and only those are read. |
| 17 | **Gemini, Grok and OpenCode as sources, tool results** | These tools keep a result with its call. casr wrote it into the assistant's message, where the Anthropic API accepts none, and Claude Code left all tool output out of the resumed session. The Grok and OpenCode readers also put what the agent said after a tool call in front of it, and OpenCode's reasoning could look like an answer. | A result goes into a message of its own right after the call. Gemini, Grok and OpenCode as targets keep it with the call. Text that follows a tool call in Grok or OpenCode stays behind it, and OpenCode's reasoning is marked as such. |
| 18 | **Tool calls in every other target** | Targets that store only text lost each call of a message that also had text, which is most of them, and never learned which file or command a call was about. Gemini, OpenCode, Kiro and Grok got calls twice, as text and natively, and Gemini and Grok got the results as things the user typed. The OpenCode reader repeated tool output as the assistant's words, uncut. | Text-only targets name every call and what it was about. The others get calls and results once, in their own form. |
| 19 | **OpenCode as a target** | casr created `./.opencode/opencode.db` in your project, with the layout of the archived Go version. Current OpenCode never opens that file, so no converted session could be resumed, and casr still reported success. | casr hands the session to OpenCode 2's own `opencode session import` and prints `opencode --session <id>`. If OpenCode can't take the session, the conversion fails and says why. Details in [OpenCode](#opencode). |
| 20 | **Session lookup** | casr needed the whole ID. For anything else it said `0 sessions scanned`, whatever it had looked at. The IDs that `casr list` shows for Pi did not work at all. | The first 8 characters are enough if they fit one session. Otherwise the error names the sessions you may have meant. Details in [Session Resolution](#session-resolution). |
| 21 | **Choosing a target** | A dry run into Antigravity passed, and the real run failed with an `InternalError`. The same went for OpenCode if it wasn't installed or the folder didn't exist. Nothing said which targets work, and the help listed `agy` but left out seven that do. | Dry runs refuse what a real run would. `casr providers --json` says what casr can do with each provider, and the help lists the targets casr can write. Details in [Supported Providers](#supported-providers). |
| 22 | **OpenClaw** | casr knew only the session files of older versions, and only those of an agent named `openclaw`. Current OpenClaw keeps sessions in a database for each agent. So casr found none of them, and OpenClaw never saw a converted one. The printed `openclaw --resume` doesn't exist. | casr reads the databases of all agents, including compressed and archived sessions, and follows OpenClaw's resets and branches. It adds sessions through OpenClaw's own import, and prints a command that opens them. Details in [OpenClaw](#openclaw). |
| 23 | **Vibe** | casr wrote folders that `vibe --resume` doesn't look into, and described tool calls in the text. Vibe's own sessions were listed under the name of their folder, without title and workspace, and those of current versions not at all. `VIBE_HOME` meant another folder than it does for Vibe. | casr writes Vibe's folders with `meta.json`, native calls and results. It reads title, workspace, model, calls and reasoning from them and from the store of current versions. `VIBE_HOME` is Vibe's home folder. Sessions that casr wrote before are still read. |
| 24 | **File permissions** | With the usual settings, every user of the machine could read a converted session. | New files and folders are only open to you. A file that casr replaces keeps its permissions. |
| 25 | **Amp as the source** | The output of shell commands came out empty, and a tool's error as `[tool_result status: error]`. Reasoning and commands the user ran were left out. | casr reads all of them, also from what `amp threads export` prints. |

`CHANGELOG.md` covers upstream releases through v0.5.0 and does not list these changes. Both upstream and this fork report version `0.5.0`, so use the git SHA that `casr --version` also prints to tell a fork build apart.

```text
casr 0.5.0 (8cceb61 2026-12-07T16:05:54.211003003Z x86_64-unknown-linux-gnu)
```

---

## Second opinion from Codex on one Claude Code session

The fork was built for this workflow. You are deep in a Claude Code session and want Codex to look at that exact conversation (the plan, the code it read, the commands it ran) without re-explaining anything.

Codex's desktop app can import Claude Code sessions, but it imports all of them at once. casr converts the one session you name, from the command line, and you can repeat it whenever the session has moved on.

### Step 1. Convert the current session

Claude Code exports the current session's ID as `CLAUDE_CODE_SESSION_ID` to the shell commands it runs. That includes `!` commands you type and Bash calls Claude makes, so either of these works.

```bash
# Type this in the Claude Code prompt; ! runs it as a shell command
! casr resume cod "$CLAUDE_CODE_SESSION_ID"
```

Or ask Claude, *"Run `casr resume cod "$CLAUDE_CODE_SESSION_ID"` and give me the resume command."*

The output looks like this.

```text
✓ Converted claude-code session to codex
  Source → <your Claude Code session id>
  Target → 6ceb8b54-a9d8-4929-9505-82cb0407b6cf
  Messages → 749
  Written → /home/you/.codex/sessions/2026/12/07/rollout-2026-12-07T16-04-41-6ceb8b54-a9d8-4929-9505-82cb0407b6cf.jsonl

  Resume: codex resume 6ceb8b54-a9d8-4929-9505-82cb0407b6cf
```

Your Claude Code session is only read, never changed. Keep working in it.

### Step 2. Ask Codex

To talk to Codex interactively, run this in a terminal.

```bash
codex resume 6ceb8b54-a9d8-4929-9505-82cb0407b6cf
```

To ask one question and get the answer on stdout, use `codex exec resume`. It reads the prompt from stdin if you pass `-`.

```bash
codex exec resume 6ceb8b54-a9d8-4929-9505-82cb0407b6cf \
  "You are reviewing another agent's work. Read this session and point out mistakes or risks in its approach."
```

### Step 3. Repeat later

Each `casr resume` run writes a **new** Codex session with a new ID that holds the Claude Code history up to that moment. Run it again when you want Codex to see newer turns. Earlier Codex sessions are left alone.

### What Codex receives

| From the Claude Code session | In the Codex session |
|---|---|
| Prompts you typed | `response_item` user messages (model) and `user_message` events (UI) |
| Claude's replies | `response_item` assistant messages (model) and `agent_message` events (UI) |
| Tool calls and results | Text blocks `[external_agent_tool_call: Name] input: … [/external_agent_tool_call]` and `[external_agent_tool_result] … [/external_agent_tool_result]`. Each result is trimmed to 4,000 characters by default |
| `!` commands and their output | One `<user_shell_command>` context record each, for the model only |
| Folder changes (`/cd`) | `<environment_context><cwd>…</cwd></environment_context>` before the first message in the new folder, plus one for the starting folder, all for the model only |
| Background task notices, messages from other sessions, image-path notes | `<codex_internal_context source="external_agent">…</codex_internal_context>`, for the model only |
| Slash commands such as `/review the parser` | The line you typed, as a user prompt. Local commands such as `/effort` are dropped along with their output |
| `<system-reminder>` blocks inside your messages | Stripped. The rest of the message is kept |
| Other `isMeta` records (caveats, skill bodies, injected docs) | Dropped |
| Claude's thinking blocks | Not carried over (the reader keeps text and tool blocks only) |
| Images | Not carried over. Codex sees the `[Image #1]` placeholder text with no picture |
| The folder the session ended in | The Codex session's `cwd`, so Codex works there and loads that folder's `AGENTS.md` |

casr also registers the new session in Codex's thread index (`~/.codex/state_*.sqlite`), because `codex resume <id>` looks sessions up there rather than scanning rollout files. See [How Sessions Are Written for Codex](#how-sessions-are-written-for-codex).

### Tuning for long sessions

Long sessions hit the [context budget](#context-budget). casr prints a warning for anything it trims.

```text
⚠ Truncated 37 oversized tool result(s) to ~4000 chars each.
⚠ Context budget (~200000 tokens) exceeded; dropped 112 older turn(s) between the task and the most recent history.
```

Use these flags to send more or less.

```bash
casr resume cod "$CLAUDE_CODE_SESSION_ID" --max-context-tokens 0       # no history cap
casr resume cod "$CLAUDE_CODE_SESSION_ID" --max-tool-output 0          # full tool output
casr resume cod "$CLAUDE_CODE_SESSION_ID" --max-context-tokens 80000   # smaller handoff
```

---

## Design Philosophy

1. **Sessions belong to you, not to a tool.** Every provider reads into the same `CanonicalSession` and writes out of it, so any readable source can reach any writable target without per-pair converters.
2. **Write what the target actually reads.** A converted session is only useful if the target tool loads it on resume. Writers emit the real native format, register the session where the tool looks for it (Codex's thread index), and print the exact resume command.
3. **Verify before claiming success.** Every write is read back with the target's own reader. If the message count, role or text differs, casr rolls the write back and reports a `VerifyFailed` error instead of leaving a broken session behind.
4. **Carry the conversation, not the harness.** Another agent can't use Claude's reminders, skill bodies or hidden reasoning. casr translates what the conversation depends on (commands the user ran, folder changes, notices) and drops the rest.
5. **Warn when the result is still useful.** Missing timestamps, a missing workspace, trimmed history and an undetected target tool are warnings, not errors. Only sessions that can't be resumed at all (no messages, or no user or no assistant message) stop the conversion.
6. **Never touch the source.** casr only reads the source session. Writes go to the target's storage. Session files go through atomic renames, with backups when `--force` replaces a file, and SQLite-backed targets (Cursor, the Codex thread index) get database inserts. OpenCode adds the session to its database itself.

---

## How casr Compares

| Capability | casr | Manual copy/paste | Read-only session search tools | Ad-hoc scripts |
|---|---|---|---|---|
| Convert one named session to another tool | Yes | Partly, by hand | No | Per format pair |
| Output the target loads on resume | Yes, native format | No, pasted text | No | Often breaks on format changes |
| Tool calls kept as structured data | Yes (in IR, rendered per target) | No | Read only | Rarely |
| Find the source tool from a session ID | Yes | No | Sometimes | Rarely |
| Verify the written file | Yes, read-back with rollback | No | N/A | Rarely |
| Atomic writes, conflict checks, backups | Yes | N/A | N/A | Rarely |
| Machine-readable output | `--json` | No | Sometimes | Depends |
| Translate harness records (`!` commands, folder moves) | Claude Code, Codex, Amp, Antigravity, OpenClaw and Pi-Agent sources | No | No | No |

**When casr fits.**

- You want another agent to continue or review a specific session.
- A provider is rate-limited or down and you want to carry on elsewhere.
- You are moving from one tool to another and want old sessions to come along.
- An automation needs to hand a session from one agent to another (`--json`).

**When casr is the wrong tool.**

- You want to search across all your past sessions. Use a session search tool such as `cass` instead.
- The target is Antigravity CLI (`agy`), which casr can read but not write.
- You need images, Claude's thinking blocks or tool side effects carried over (see [Limitations](#limitations)).

---

## Supported Providers

| Provider | Alias | Slug | Read | Write | Resume by ID | Resume command casr prints |
|---|---|---|---|---|---|---|
| Claude Code | `cc` | `claude-code` | Yes | Yes | Yes | `claude --resume <session-id>` |
| Codex | `cod` | `codex` | Yes | Yes | Yes | `codex resume <session-id>` |
| Gemini CLI (legacy) | `gmi` | `gemini` | Yes | Yes | Yes | `gemini --resume <session-id>` |
| Antigravity CLI | `agy` | `antigravity` | Yes | **No** | Yes, its own sessions | `agy --conversation <uuid>` |
| Cursor | `cur` | `cursor` | Yes | Yes | No | `cursor .` |
| Cline | `cln` | `cline` | Yes | Yes | No | `code .` |
| Aider | `aid` | `aider` | Yes | Yes | No | `aider --restore-chat-history` |
| Amp | `amp` | `amp` | Yes | Yes | No | `amp threads continue --execute "Continue from @<session-id>"` |
| OpenCode | `opc` | `opencode` | Yes | Yes, needs OpenCode 2 | Yes | `opencode --session <session-id>` |
| ChatGPT (desktop) | `gpt` | `chatgpt` | Yes | Yes | No | `open "https://chatgpt.com/c/<session-id>"` |
| ClawdBot | `cwb` | `clawdbot` | Yes | Yes | No | `clawdbot --resume <session-id>` |
| Vibe | `vib` | `vibe` | Yes | Yes | Yes | `vibe --resume <session-id>` |
| Factory | `fac` | `factory` | Yes | Yes | Yes | `droid --resume <session-id>` |
| OpenClaw | `ocl` | `openclaw` | Yes | Yes, while its Gateway is stopped | Yes | `openclaw tui --local --session <session-key>` |
| Pi-Agent | `pi` | `pi-agent` | Yes | Yes | Yes | `pi --session <path-to-session.jsonl>` |
| Kiro CLI | `kr` | `kiro` | Yes | Yes | Yes | `kiro-cli --resume-id <session-id>` |
| Grok Build | `grk` | `grok` | Yes | Yes | Yes | `grok --resume <session-id>` |

"Resume by ID" says whether the command opens the converted session itself in current versions of the tool. Where it doesn't, casr still writes the session, and [Provider notes](#provider-notes) say what you get. `casr providers --json` has the same facts under `capabilities`.

Anywhere casr takes a provider (`resume <target>`, `--source`, `list --provider`), it accepts the alias, the slug, or a common spelling. Matching ignores case and treats `_` and spaces as `-`. These extra names are mapped: `claude` → `claude-code`, `codex-cli` → `codex`, `gemini-cli` → `gemini`, `antigravity-cli` → `antigravity`, `grok-build` and `grok-cli` → `grok`.

A provider counts as installed when its binary is on `PATH` or its data directory exists. For Gemini CLI that is `~/.gemini/tmp`, because Antigravity CLI uses `~/.gemini`, too. `casr providers` shows the evidence for each.

### Where sessions live

| Provider | Default location (Linux unless noted) | Override |
|---|---|---|
| Claude Code | `~/.claude/projects/<project-key>/<session-id>.jsonl`, where `<project-key>` is the workspace path with every non-alphanumeric character replaced by `-` | `CLAUDE_HOME`, then Claude Code's own `CLAUDE_CONFIG_DIR` (each replaces `~/.claude`) |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` (compressed `.jsonl.zst` and legacy `.json` also read), and the thread index `~/.codex/state_*.sqlite` | `CODEX_HOME` (replaces `~/.codex`) |
| Gemini CLI | `~/.gemini/tmp/<project>/chats/session-*.jsonl` (`.json` in older versions), where `<project>` is a short name or, in older versions, the SHA-256 of the workspace path | `GEMINI_HOME` (replaces `~/.gemini`), then Gemini CLI's own `GEMINI_CLI_HOME` (replaces the home folder, so sessions are in `$GEMINI_CLI_HOME/.gemini`) |
| Antigravity CLI | `~/.gemini/antigravity-cli/conversations/<uuid>.db` plus `~/.gemini/antigravity-cli/brain/<uuid>/.system_generated/logs/transcript.jsonl` | `GEMINI_HOME` (shared with Gemini CLI). For casr only: `agy` has no variable that moves its conversations (checked with 1.6.1) |
| Cursor | `~/.config/Cursor/User/globalStorage/state.vscdb`, or `~/Library/Application Support/Cursor/...` on macOS | `CURSOR_HOME` (the Cursor config directory) |
| Cline | `<editor>/User/globalStorage/saoudrizwan.claude-dev/tasks/<task-id>/`, where `<editor>` is VS Code, VS Code Insiders, VSCodium or Cursor | `CLINE_HOME` (the `saoudrizwan.claude-dev` directory) |
| Aider | `.aider.chat.history.md` in the current folder, under `AIDER_HOME`, or at `AIDER_CHAT_HISTORY_FILE`. One file can hold many sessions | `AIDER_HOME`, `AIDER_CHAT_HISTORY_FILE` |
| Amp | `~/.local/share/amp/threads/<thread-id>.json`, plus legacy editor storage `sourcegraph.amp/threads3/`. Current versions have their threads on ampcode.com, see below | `AMP_HOME` (directory containing `threads/`), `AMP_DATA_HOME`, `XDG_DATA_HOME` |
| OpenCode | `opencode.db` (or a preview build's `opencode-<channel>.db`) in `$XDG_DATA_HOME/opencode/` (default `~/.local/share/opencode/`). Older versions: `opencode.db` in `./.opencode/` (current folder and its parents), `~/.opencode/`, or a `data.directory` set in OpenCode's config | OpenCode's own `OPENCODE_DB` (replaces the ones in the data folder). `OPENCODE_DB_PATH` (a file) or `OPENCODE_HOME` replace all of them, for casr only |
| ChatGPT | `~/Library/Application Support/com.openai.chat/conversations-<uuid>/` (unencrypted v1 files), macOS only | `CHATGPT_HOME` |
| ClawdBot | `~/.clawdbot/sessions/*.jsonl` | `CLAWDBOT_HOME` (replaces `~/.clawdbot/sessions`) |
| Vibe | `~/.vibe/logs/session/unified/<ID>/`. Older versions, and sessions casr writes: `~/.vibe/logs/session/session_<time>_<start of the ID>/`, with `messages.jsonl` and `meta.json` | Vibe's own `VIBE_HOME` (replaces `~/.vibe`). It can also name a folder with such session folders, to read them. `save_dir` and `session_prefix` in Vibe's settings are not read |
| Factory | `~/.factory/sessions/<workspace-slug>/<uuid>.jsonl` | `FACTORY_HOME` (replaces `~/.factory/sessions`) |
| OpenClaw | For every agent, `~/.openclaw/agents/<agent>/agent/openclaw-agent.sqlite` with the archived sessions in `sessions/cold/`. Older versions: `~/.openclaw/agents/<agent>/sessions/*.jsonl` | OpenClaw's own `OPENCLAW_STATE_DIR` (replaces `~/.openclaw`) and `OPENCLAW_PROFILE` (`~/.openclaw-<profile>`). `OPENCLAW_HOME` is OpenClaw's replacement for `~`, and can also name the `.openclaw` folder, or a folder with session files for casr only |
| Pi-Agent | `~/.pi/agent/sessions/--<path>--/<timestamp>_<uuid>.jsonl` | `PI_AGENT_HOME` (replaces `~/.pi/agent`), then Pi's own `PI_CODING_AGENT_SESSION_DIR`, `sessionDir` in Pi's user settings (each replaces the `sessions` folder) and `PI_CODING_AGENT_DIR` (replaces `~/.pi/agent`). A `sessionDir` in a project's settings is not read |
| Kiro CLI | `~/.kiro/sessions/cli/<id>.json`, `<id>.jsonl`, optional `<id>.history` | `KIRO_HOME` (replaces `~/.kiro`) |
| Grok Build | `~/.grok/sessions/<percent-encoded-cwd>/<uuid>/updates.jsonl` and `summary.json` | `GROK_HOME` (replaces `~/.grok`) |

Overrides also let you test conversions safely. Point the provider homes at a temp folder and nothing in your real `~/.claude` or `~/.codex` is touched.

### Provider notes

- **Antigravity CLI (`agy`)** stores conversations as protobuf trajectories that the `agy` runtime owns. casr reads them (from `transcript.jsonl`, with long texts from the database) but refuses to write one, because there is no supported way to create a resumable `agy` conversation. To use `agy` as a source, run `casr resume cc <agy-uuid> --source agy`.

- **OpenCode** sessions of every version can be read. Converting into it needs OpenCode 2 on `PATH`, since OpenCode itself imports the session. See [OpenCode](#opencode).

- **Grok Build** sessions are written as the native session folder (`updates.jsonl` plus `summary.json`) under `~/.grok/sessions/<percent-encoded-cwd>/<uuid>/`.

- **Cursor, Cline** have no "resume this session ID" command, so casr prints a command that opens the tool. **Aider** loads its whole chat history file.

- **Amp**: casr writes the thread to a local file, but current Amp (checked in December 2026) only opens threads from ampcode.com, so the printed command doesn't find it. casr warns about that. Amp's own import does work with sessions of Claude Code and Codex, also with those casr wrote: convert with `casr resume cc <session-id>`, then run `amp threads import claude <new-session-id>`. That uploads the session to ampcode.com as a read-only thread. Add `--dry-run` to try it without uploading.

  For the same reason, casr doesn't find the threads of current Amp by itself, only those that older versions left in the folders above. Export the thread first:

  ```bash
  amp threads export T-<uuid> > T-<uuid>.json
  casr resume cc T-<uuid> --source T-<uuid>.json
  ```

  casr reads texts, reasoning, tool calls with their results, and shell commands you ran yourself. This was checked with the messages that Amp's import creates and a local server in place of ampcode.com, not with a thread of a real account.

- **ChatGPT**: the command opens chatgpt.com, which doesn't have conversations that casr wrote for the macOS app.

- **OpenClaw** sessions of current and older versions can be read. Converting into it needs `openclaw` on `PATH`, since OpenClaw itself imports the session, and it only does that while its Gateway is stopped. See [OpenClaw](#openclaw).

- **Vibe** (tested with 2.16, 2.22, 2.26 and 3.2) opens the sessions casr writes, with tool calls and results. Current versions go to the session's folder themselves. 2.22 and older stay where you start them, so start those in the project. Since 2.26, and for some users since 2.25, Vibe keeps its own sessions in a new store (`logs/session/unified/`). casr reads that too, tested with 3.2.8, but never writes there. When Vibe resumes an older session, it goes on in the new store under a new ID. casr then lists only the new one, and finds it by the whole older ID as well. Subagents' sessions are not listed.

- **ClawdBot** has been renamed to OpenClaw. Don't convert into it: neither its last release (2026.1.24) nor OpenClaw opens the files casr writes for it, and casr warns about that. Use `ocl` instead. The sessions of a real ClawdBot have OpenClaw's format, so casr reads them as OpenClaw's: `OPENCLAW_STATE_DIR=~/.clawdbot casr list --all --provider ocl`.

---

## Installation

### Build this fork from source (recommended)

The fork has no release binaries. Build it with Cargo. The code targets Rust 2024 and the repository pins a nightly toolchain in `rust-toolchain.toml` (`nightly-2026-08-31`).

**Straight from GitHub.**

```bash
cargo +nightly install --git https://github.com/a44-io/cross_agent_session_resumer --locked
casr --version
```

`cargo install --git` builds outside the checkout, so `rust-toolchain.toml` does not apply. That is why the command selects your nightly toolchain explicitly with `+nightly`. The binary goes to `~/.cargo/bin/casr`.

**From a local checkout.**

```bash
git clone https://github.com/a44-io/cross_agent_session_resumer
cd cross_agent_session_resumer
cargo install --path . --locked      # rustup picks the pinned nightly from rust-toolchain.toml
```

If rustup reports that the pinned toolchain is missing, install it with `rustup toolchain install nightly-2026-08-31`.

**Build without installing.**

```bash
cargo build --release
./target/release/casr --help
```

**Run without building a release binary.**

```bash
cargo run -- --help
cargo run -- list --all
```

### Upstream builds (without this fork's changes)

These install Jeffrey Emanuel's upstream casr. They work, but they **do not** have the Codex writer fixes, the latest-folder workspace rule or harness translation described above.

**Upstream installer.**

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/cross_agent_session_resumer/main/install.sh?$(date +%s)" | bash
```

The installer (`install.sh` in this repository, unchanged from upstream) downloads release binaries from the upstream repository. The table shows what it does.

| Capability | Behavior |
|---|---|
| Platform targeting | Detects Linux/macOS and x86_64/aarch64 and picks the matching artifact |
| Supply-chain checks | Requires a matching SHA256 checksum (fails closed unless `--no-verify`) and checks the Sigstore/cosign signature when cosign is available |
| Download fallback | The selected release's asset, then the same tag's legacy asset name. It never substitutes `latest` and never builds from source unless you pass `--from-source` |
| Airgapped install | `--offline <tarball>` installs from a local archive |
| Proxies | Honors `HTTPS_PROXY` / `HTTP_PROXY` |
| Shell setup | Installs bash/zsh/fish completions |
| Agent setup | Installs a `casr` skill for Claude Code and Codex, and `cc`/`cod`/`gmi` wrapper commands for `claude`/`codex`/`gemini` (it leaves existing commands with those names alone) |

The installer accepts these flags.

| Flag | Purpose |
|---|---|
| `--version vX.Y.Z` | Install a specific version (defaults to the latest) |
| `--dest DIR` | Install to `DIR` (defaults to `~/.local/bin`) |
| `--system` | Install to `/usr/local/bin` (needs sudo) |
| `--easy-mode` | Add the install directory to `PATH` in shell rc files |
| `--yes` | Accept prompts without asking |
| `--verify` | Run a self-test after installing |
| `--from-source` | Build from source instead of downloading |
| `--quiet` | Print errors only |
| `--no-gum` | Plain output even if `gum` is installed |
| `--no-verify` | Skip checksum and signature checks (not recommended) |
| `--no-configure` | Skip agent skill and wrapper setup |
| `--no-skill` | Skip the Claude Code/Codex skill |
| `--offline TARBALL` | Install from a local tarball |
| `--force` | Reinstall even if the same version is installed |

Environment overrides: `VERSION`, `ARTIFACT_URL`, `CHECKSUM`, `HTTPS_PROXY`, `HTTP_PROXY`. Run `bash install.sh --help` for the full text.

**Upstream crate on crates.io.** The package is `cross_agent_session_resumer` and the binary is `casr`.

```bash
cargo install cross_agent_session_resumer --locked
```

---

## Quick Start

1. **Check what casr can see.**

   ```bash
   casr providers
   ```

2. **Find a session.** Run this from the project folder, because `list` only shows sessions recorded there unless you pass `--all` or `--workspace`.

   ```bash
   casr list
   casr list --all --limit 20
   ```

3. **Inspect it** to make sure it is the one you want.

   ```bash
   casr info <session-id> --peek
   ```

4. **Preview the conversion.**

   ```bash
   casr resume <target-alias> <session-id> --dry-run
   ```

5. **Convert it.**

   ```bash
   casr resume <target-alias> <session-id>
   ```

6. **Resume it** with the command casr printed.

   ```bash
   claude --resume <new-session-id>
   codex resume <new-session-id>
   gemini --resume <new-session-id>
   ```

   Claude Code finds sessions by the folder you run it from. Run `claude --resume` from the session's workspace (the folder in the `Written →` path's project key), or set the folder with `--workspace` when converting.

---

## Commands

```text
casr [--verbose] [--trace] [--json] <COMMAND>

Commands:
  resume       Convert and resume a session from another provider
  list         List all discoverable sessions across installed providers
  info         Show details for a specific session
  providers    List detected providers and their installation status
  completions  Generate shell completions
```

These global flags work before or after the subcommand.

| Flag | Effect |
|---|---|
| `--json` | Machine-readable JSON on stdout. Errors become a JSON envelope on stderr, and log lines are left out unless you ask for them |
| `--verbose` | Debug logging for casr (`casr=debug`) on stderr |
| `--trace` | Trace logging, including per-message parsing (`casr=trace`) |

`-h`/`--help` works on casr and on each subcommand. `casr -V`/`casr --version` prints the version, git SHA, build time and target triple.

Without `--verbose` or `--trace`, casr uses `RUST_LOG` if it is set and `warn` otherwise. `--trace` wins over `--verbose`, which wins over `RUST_LOG`.

### `casr resume <target> <session-id>`

Converts a session into the target provider's format and prints the resume command.

```bash
casr resume cc 019c3eae-94c3-7d73-9b2a-9edb18f1563b
casr resume claude 019c3eae-94c3-7d73-9b2a-9edb18f1563b         # provider name works too
casr resume cod 40f2cb68-fed7-4cee-83de-2b63ba9b7813 --dry-run
casr resume gmi 40f2cb68-fed7-4cee-83de-2b63ba9b7813 --source cc
casr resume cc <session-id> --source ~/.codex/sessions/2026/02/06/rollout-2026-02-06T10-00-00-<uuid>.jsonl
casr resume cc <session-id> --workspace ~/projects/myapp
casr resume cod <session-id> --max-context-tokens 0 --max-tool-output 0
casr resume cc <session-id> --json
```

| Option | Default | Effect |
|---|---|---|
| `<target>` | required | Target provider alias, slug or name (`cc`, `cod`, `gmi`, `cur`, `cln`, `aid`, `amp`, `opc`, `gpt`, `cwb`, `vib`, `fac`, `ocl`, `pi`, `kr`, `grk`). `agy` is accepted, but the write always fails because Antigravity sessions can't be created |
| `<session-id>` | required | The source session's ID, or at least its first 8 characters if no other ID starts with them. For Codex this can also be the rollout path relative to `~/.codex/sessions`, such as `2026/02/06/rollout-1` |
| `--dry-run` | off | Resolve, read, translate and validate, then print the message count and warnings. Writes nothing. Fails like a real run if the target can't take the session. The context budget is not applied in a dry run, so the count can be higher than a real run's |
| `--force` | off | If the target file already exists, rename it to `.bak` (or `.bak.1`, `.bak.2`, …) and write the new one. Every conversion gets a new session ID, so this is rarely needed |
| `--source <alias-or-path>` | auto | Limit the search to one provider, or read a specific session file. See [Session Resolution](#session-resolution) |
| `--enrich` | off | Prepend two synthetic system messages, a conversion notice and a snapshot of the last 4 messages. Also forces a write for same-provider conversions |
| `--max-context-tokens <N>` | `200000` | Cap the transferred history at about N tokens (estimated at 4 characters per token). `0` means no cap |
| `--max-tool-output <N>` | `4000` | Trim each tool result to about N characters, keeping the start and end. `0` means no trimming |
| `--keep-reasoning` | off | Keep the source agent's reasoning traces (from Amp, Codex, Grok, Kiro, OpenClaw, OpenCode, Pi and Vibe sources). By default they are dropped, since another agent can't use them |
| `--workspace <PATH>` | recorded, else current folder | Project folder to stamp into the target session. Relative paths are made absolute. casr warns, but continues, if the folder does not exist (OpenCode as the target needs one that does) |

**Shorthand.** `-cc`, `-cod`, `-gmi` and `-agy` before the session ID expand to `resume <alias>`.

```bash
casr -cc  <session-id>             # = casr resume cc <session-id>
casr -cod <session-id> --dry-run   # = casr resume cod <session-id> --dry-run
casr --json -gmi <session-id>      # global flags before the shorthand are kept
```

casr rewrites the arguments before parsing them, so output, logging and errors are identical to the long form. `-agy` fails for the same reason `resume agy` does.

**Same-provider conversions.** If source and target are the same provider and `--enrich` is not set, casr writes nothing, warns `Source and target provider are the same. Skipping conversion write.` and prints the resume command for the original session.

**Human output.**

```text
✓ Converted codex session to claude-code
  Source → 019c3eae-94c3-7d73-9b2a-9edb18f1563b
  Target → b180ecdf-6dae-474e-a928-54eaae40a41b
  Messages → 42
  Written → /home/you/.claude/projects/-home-you-projects-myapp/b180ecdf-6dae-474e-a928-54eaae40a41b.jsonl
  ⚠ Dropped 3 source reasoning trace(s); pass --keep-reasoning to retain.

  Resume: claude --resume b180ecdf-6dae-474e-a928-54eaae40a41b
```

### `casr list`

Lists sessions grouped by provider, newest first.

```bash
casr list                                   # current folder's project, 10 per provider
casr list --all                             # every project; adds a Workspace column
casr list --workspace ~/projects/myapp      # one project (can't be combined with --all)
casr list --provider codex                  # one provider (alias or slug)
casr list --limit 0                         # no per-provider limit
casr list --sort messages                   # biggest sessions first
casr list --all --json --enrich-fs          # JSON, with repo_name from the git root
```

| Option | Default | Effect |
|---|---|---|
| `--provider <P>` | all installed | Only this provider |
| `--workspace <PATH>` | current folder | Only sessions recorded in this folder (most providers also match its subfolders). `~/` is expanded |
| `--all` | off | Sessions from every folder |
| `--limit <N>` | `10` | Sessions per provider, or `0` for all |
| `--sort <S>` | `date` | `date` (last activity), `messages` (count, then recency) or `provider` (groups are always per provider, so this orders by recency within each) |
| `--enrich-fs` | off | Add `repo_name`, found by walking up to the git root (worktrees included) |

Table columns: `#`, `Session ID`, `Name` (the provider's own session name, such as Claude Code's `/rename` title), `Workspace` (with `--all`), `Msgs`, `Size KB`, `Unique Users` (distinct user messages), `Agent Avg Chars`, `Tool Uses`, `Started`, `Last Active` (relative age).

### `casr info <session-id>`

Shows a session's details without converting it.

```bash
casr info 019c3eae-94c3-7d73-9b2a-9edb18f1563b
casr info 019c3eae-94c3-7d73-9b2a-9edb18f1563b --peek            # last 5 turns
casr info 019c3eae-94c3-7d73-9b2a-9edb18f1563b --peek-lines 10   # last 10 turns
casr info <session-id> --source opc                              # when two providers share the ID
casr info <session-id> --json --enrich-fs
```

```text
Session Info

  ID: cc-complex-001
  Provider: claude-code
  Title: Refactor the API handler to use async/await
  Workspace: /data/projects/webapp
  Messages: 6
  Model: claude-sonnet-4-5-20250929
  Path: /home/you/.claude/projects/-data-projects-webapp/cc-complex-001.jsonl
  Roles: 3 user, 3 assistant
```

`--peek` adds a "Transcript Tail" with one line per turn (up to 200 characters). `--peek-lines N` implies `--peek`.

### `casr providers`

Shows every provider, whether it counts as installed, its alias, and why. It also warns about databases that casr can't read.

```text
Detected Providers

  ✓ Claude Code (claude-code) — alias: cc
    claude binary found in PATH
    /home/you/.claude exists
  ✓ Codex (codex) — alias: cod
    codex binary found in PATH
    /home/you/.codex exists
  ✗ Cursor (cursor) — alias: cur
  ...
```

### `casr completions <shell>`

Prints a completion script. The help text lists `bash`, `zsh` and `fish`, but `powershell` and `elvish` are accepted too.

```bash
casr completions bash > ~/.local/share/bash-completion/completions/casr
casr completions zsh  > "${fpath[1]}/_casr"
casr completions fish > ~/.config/fish/completions/casr.fish
```

---

## JSON Output, Exit Codes and Errors

Every command accepts `--json`. Results go to stdout, and errors go to **stderr** as a JSON envelope. When stderr is not a terminal, the envelope is a single line without colors:

- On failure, stderr has the envelope and nothing else, and stdout is empty.
- On success, stderr is empty. What you should know about the result is in its `warnings`.
- `--verbose`, `--trace` and `RUST_LOG` add log lines to stderr as plain text. The envelope is then the last line.

Usage errors (exit code 2) are plain text.

**`resume --json`.**

```json
{
  "ok": true,
  "source_provider": "claude-code",
  "target_provider": "codex",
  "source_session_id": "cc-complex-001",
  "target_session_id": "6ceb8b54-a9d8-4929-9505-82cb0407b6cf",
  "written_paths": [
    "/home/you/.codex/sessions/2026/12/07/rollout-2026-12-07T16-04-41-6ceb8b54-a9d8-4929-9505-82cb0407b6cf.jsonl"
  ],
  "resume_command": "codex resume 6ceb8b54-a9d8-4929-9505-82cb0407b6cf",
  "dry_run": false,
  "warnings": []
}
```

With `--dry-run`, `target_session_id`, `written_paths` and `resume_command` are `null` and `dry_run` is `true`.

**`list --json`.** The output is an envelope `{"schema_version": 2, "items": [...]}`. Each item has `schema_version`, `session_id`, `provider`, `title`, `native_name`, `messages`, `workspace`, `started_at`, `last_active_at` (epoch milliseconds), `file_size_bytes`, `file_size_kb`, `unique_user_messages`, `avg_agent_response_chars`, `avg_agent_response_chars_rounded`, `tool_uses`, `path`, `workspace_name`, `workspace_name_source`, and `repo_name` with `--enrich-fs`. If casr can't read a database of Cursor, OpenCode or OpenClaw, the envelope also has `warnings`, which name the database and the reason. Without `--json`, a log line on stderr says so.

**`info --json`.** The object has `schema_version`, `session_id`, `provider`, `title`, `native_name`, `workspace`, `messages`, `started_at`, `ended_at`, `model_name`, `source_path`, `metadata` (provider-specific), `workspace_name`, `workspace_name_source`, plus `repo_name` with `--enrich-fs`, `transcript_tail` (`[{idx, role, snippet}]`) with `--peek`, and `warnings` if there are any, for example about lines that could not be read.

**`providers --json`.** The output is an array of `{name, slug, alias, installed, version, evidence, capabilities}`. `capabilities` is `{read, write, resume_by_id, notes}`: whether the provider can be a source, whether it can be a target, whether its resume command opens the session itself, and what to know before choosing it as a target (or `null`). A provider with a database casr can't read also has `warnings`.

**Errors (`--json`, on stderr).**

```json
{
  "ok": false,
  "error_type": "SessionNotFound",
  "message": "Session 'nope-123' not found. Checked: Claude Code. Run 'casr list --all' to see all sessions."
}
```

If sessions match an ambiguous or too short ID, the envelope also has `candidates`: `[{session_id, provider, workspace, path}]`, where `workspace` can be `null`. If a session isn't found and casr couldn't read one of the databases, the message names that database.

### Exit codes

| Code | Meaning | What to do |
|---|---|---|
| `0` | Success, including dry runs and same-provider no-ops. Also if the reader of stdout stops early, as in `casr list \| head` | Read stdout |
| `1` | casr ran and failed: not found, ambiguous, unknown alias, read, write, validation or verification failure, or stdout could not be written to | Read the error, fix the input, retry |
| `2` | Usage error from argument parsing (missing argument, unknown flag). Printed as plain text even with `--json` | Fix the command line |

### Error types

| `error_type` | When |
|---|---|
| `SessionNotFound` | No installed provider owns the ID, the `--source` provider doesn't, or the `--source` path doesn't exist |
| `AmbiguousSessionId` | More than one provider owns the ID, or several IDs start with it. The message lists them, so pick a provider with `--source` or type more of the ID |
| `UnknownProviderAlias` | The target or `--source` alias matches no provider. The message lists all aliases |
| `SessionReadError` | A source file could not be parsed, or a `--source` path outside every provider's folders matched no provider's format |
| `SessionWriteError` | Creating folders, writing the temp file, renaming, or restoring a backup failed |
| `SessionConflict` | The target file exists and `--force` was not given |
| `ValidationError` | The session has no messages, or lacks a user or an assistant message |
| `VerifyFailed` | The written session read back differently, so casr rolled the write back. This is a casr bug |
| `TargetNotWritable` | casr can't write sessions for the target. That is only Antigravity |
| `ProviderUnavailable` | The target tool has to be installed for this conversion and isn't. Only OpenCode needs that |
| `InternalError` | Anything else |

---

## Configuration

casr has no config file. It is configured with flags and environment variables.

```bash
# Provider data locations (see "Where sessions live" for what each one replaces).
# Set only the ones you need; the values are examples.
export CLAUDE_HOME="$HOME/.claude"            # wins over CLAUDE_CONFIG_DIR
export CLAUDE_CONFIG_DIR="$HOME/.claude-work" # Claude Code's own variable, honoured too
export CODEX_HOME="$HOME/.codex"
export GEMINI_HOME="$HOME/.gemini"            # also Antigravity CLI; wins over GEMINI_CLI_HOME
export GEMINI_CLI_HOME="$HOME/work"           # Gemini CLI's own variable, honoured too
export CURSOR_HOME="$HOME/.config/Cursor"
export CLINE_HOME="$HOME/.config/Code/User/globalStorage/saoudrizwan.claude-dev"
export AIDER_HOME="$HOME/projects"            # searched for .aider.chat.history.md, 4 levels deep
export AIDER_CHAT_HISTORY_FILE="$HOME/projects/myapp/.aider.chat.history.md"
export AMP_HOME="$HOME/.local/share/amp"      # the folder that contains threads/
export OPENCODE_DB="work.db"                  # OpenCode's own variable, honoured too
export OPENCODE_DB_PATH="$HOME/backup/opencode.db" # for casr only
export OPENCODE_HOME="$HOME/.opencode"        # folder holding opencode.db, or a .db path
export CHATGPT_HOME="$HOME/Library/Application Support/com.openai.chat"
export CLAWDBOT_HOME="$HOME/.clawdbot/sessions"
export VIBE_HOME="$HOME/.vibe"                # Vibe's own variable, honoured too
export FACTORY_HOME="$HOME/.factory/sessions"
export OPENCLAW_STATE_DIR="$HOME/.openclaw"   # OpenClaw's own variable, honoured too
export PI_AGENT_HOME="$HOME/.pi/agent"        # wins over Pi's own variables
export PI_CODING_AGENT_DIR="$HOME/.pi-work"   # Pi's own variable, honoured too
export PI_CODING_AGENT_SESSION_DIR="$HOME/pi-sessions" # likewise
export KIRO_HOME="$HOME/.kiro"
export GROK_HOME="$HOME/.grok"

# Seconds to wait for `opencode` or `openclaw` when converting into it (default: 120)
export CASR_OPENCODE_TIMEOUT=300
export CASR_OPENCLAW_TIMEOUT=300

# Logging when --verbose/--trace are not given (default: warn)
export RUST_LOG="casr=debug"

# Force colored output when stdout is not a terminal (color is off when piped)
export CLICOLOR_FORCE=1
```

**Try a conversion without touching your real Codex data.**

```bash
export CODEX_HOME="$(mktemp -d)"
casr resume cod <claude-session-id>
ls -R "$CODEX_HOME/sessions"
```

casr will warn that Codex's thread index was not found in the empty folder, but the rollout file is still written and verified.

---

## Architecture

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ CLI (src/main.rs)                                                        │
│   casr resume <target> <id> | -cc/-cod/-gmi/-agy <id> | list | info | …  │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Provider registry + discovery (src/discovery.rs)                         │
│   detect installed tools · resolve <id> by --source path, --source alias │
│   or asking every installed provider · ambiguity check                   │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Source provider reader (src/providers/<source>.rs)                       │
│   native JSONL / JSON / SQLite / Markdown  →  CanonicalSession           │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Conversion pipeline (src/pipeline.rs)                                    │
│   workspace → harness translation → validation → enrichment →            │
│   [dry-run stop] → [same-provider stop] → context budget →               │
│   tool-text synthesis (targets other than Claude Code and Codex)         │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Target provider writer (src/providers/<target>.rs)                       │
│   CanonicalSession → native format · atomic write · extra registration   │
│   (Codex thread index)                                                   │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Read-back verification (src/pipeline.rs)                                 │
│   target reader re-reads the file · compare count, role, text            │
│   mismatch → roll back, restore backup, VerifyFailed                     │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ Hand over to the target (Provider::finish_write)                         │
│   Codex: `codex migrate-rollouts` to paginated history · else warning    │
└──────────────────────────────────────────────────────────────────────────┘
                                   │
                ┌──────────────────┴───────────────────┐
                ▼                                      ▼
┌─────────────────────────────────┐    ┌───────────────────────────────────┐
│ Human output                    │    │ JSON output (src/responses.rs)    │
│   paths, warnings, resume cmd   │    │   typed, schema_version 2         │
└─────────────────────────────────┘    └───────────────────────────────────┘
```

Every provider implements one trait, `Provider` in `src/providers/mod.rs`, and the pipeline only talks to that trait. Adding a provider never touches the pipeline.

---

## The Conversion Pipeline

`ConversionPipeline::convert` in `src/pipeline.rs` runs these stages in this order:

1. **Resolve the target.** Look up the target alias. Unknown aliases fail with `UnknownProviderAlias`. If the target tool isn't detected, add a warning and carry on, because the files can still be written.
2. **Resolve the source.** Find the provider and file that own the session ID (see [Session Resolution](#session-resolution)). Then ask the target whether it can take a session at all (`Provider::check_target`), unless the session is already its own.
3. **Read** the source file into a `CanonicalSession`.
4. **Settle the workspace.** `--workspace` wins and is made absolute (warning if the folder doesn't exist). Otherwise the recorded workspace is kept. If the source recorded none, casr uses the current folder and warns that cwd-keyed tools such as Claude Code must then be resumed from that folder.
5. **Translate harness records.** For cross-provider conversions, call `source.translate_harness_records(&mut session, target)`. Claude Code, Codex, Gemini CLI, Amp, Antigravity, OpenClaw, Pi-Agent and Vibe implement this today, and for other sources it does nothing. See [Harness Record Translation](#harness-record-translation). Messages that still have a role only the source knows become a `Notice` from the user's side, because other tools and their APIs refuse such a role. Then put tool results where the target has them: with their calls for Gemini and Grok (`Provider::keeps_results_with_calls`), in a message of their own right after for all others.
6. **Validate.** Errors stop the conversion with `ValidationError`, warnings are collected, and info notes are logged at debug level. See [Validation Rules](#validation-rules). Then ask the target about this session (`Provider::check_session`). Only OpenCode has a condition, that the workspace folder exists.
7. **Enrich.** With `--enrich`, prepend a conversion notice and a recent-conversation snapshot as synthetic system messages.
8. **Dry run stops here** and reports the message count and warnings.
9. **Same provider without `--enrich` stops here.** Nothing is written, and the original session's resume command is returned.
10. **Apply the context budget.** Drop reasoning traces, trim tool output, drop the oldest turns if still over the cap, and repair tool call/result pairs. See [Context Budget](#context-budget).
11. **Describe tools in the text.** ClawdBot, Factory, Cursor, ChatGPT and Aider as targets store only text. Each call and result is added to the text of its message as `[Tool: name - what]`, `[Tool Output] …` or `[Tool Error] …`, where "what" is the command, path, search or similar the call was about. The other targets have a form of their own for calls and results (`Provider::stores_tool_blocks`) and skip this. Then fit each text to what the target can store (`Provider::storable_text`, only Aider and OpenCode need it).
12. **Write** with the target provider's writer, which mints a new session ID and writes atomically. Writer warnings (such as a failed Codex thread registration) are added to the output.
13. **Verify** by reading the first written file back with the target's reader. On any mismatch casr takes the write back (`target.rollback_write(&written)`), which deletes the written files and restores a `--force` backup if there was one, and fails with `VerifyFailed`.
14. **Hand over** the verified session with `target.finish_write(&written)`, for what the target tool does to sessions it did not write itself. Only Codex implements this today (see [Paginated history](#paginated-history)). Problems become warnings, not errors.

---

## Harness Record Translation

A coding-agent harness writes notes for its own model into the session alongside the conversation. Claude Code records them as `user` entries: the caveat before a `!` command and the command's input and output, `<system-reminder>` blocks, skill bodies, slash-command echoes and their output. Copied verbatim into another tool, these show up as messages the user typed, worded for Claude ("run directly in Claude Code", "its CLAUDE.md").

For cross-provider conversions, casr lets the source translate its own records into a neutral type, and lets the target render that type natively.

```rust
// src/model.rs
pub enum HarnessContext {
    ShellCommand { command: String, output: String }, // a command the user ran themselves
    WorkingDirectory(PathBuf),                        // the folder the session continues in
    Notice(String),                                   // an event the harness reported
}

// src/providers/mod.rs (both have defaults)
fn translate_harness_records(&self, session: &mut CanonicalSession, target: &dyn Provider) {}
fn render_harness_context(&self, context: &HarnessContext) -> String { context.plain_text() }
```

### Claude Code source

| Claude Code record | Becomes |
|---|---|
| `<bash-input>cmd</bash-input>` (a `!` command) plus the next `<bash-stdout>`/`<bash-stderr>` record | One `ShellCommand` (stdout, then stderr) |
| A new `cwd` on the records, when the session moved | A `WorkingDirectory` before the first message in the new folder, plus one for the starting folder before the first message |
| `isMeta` records starting with `<task-notification>`, `Another Claude session sent a message:`, `[Cross-session idle notice]` or `[Image: source:` | A `Notice` |
| A non-meta record starting with `<task-notification>` (background task finished) | A `Notice` |
| `<command-name>/name</command-name>` … `<command-args>args</command-args>` | The line the user typed, `/name args` |
| A slash command answered by `<local-command-stdout>` (such as `/effort`) | Dropped, with its output |
| `<local-command-…>` records on their own | Dropped |
| `<system-reminder>…</system-reminder>` inside a typed message | Stripped. The message is dropped if nothing else is left |
| Every other `isMeta` record (the `!` caveat, reminders, skill bodies, injected tool docs) | Dropped |

A session that never changed folders gets no working-directory records. Same-provider conversions (Claude Code to Claude Code) keep every record as it was.

### Gemini CLI source

| Gemini CLI message | Becomes |
|---|---|
| `<session_context>` (the date, the system and the files) | Dropped |
| `<hook_context>` in a message of its own | A `Notice` that starts with `Context from a hook:` |
| `info`, `warning` and `error`, which Gemini CLI shows only to you | Dropped |

### Antigravity source

| Antigravity step | Becomes |
|---|---|
| `SYSTEM_MESSAGE` (a background task finished, or a message from another agent) | A `Notice` with the message, without Antigravity's wrapper |
| The first `SYSTEM_MESSAGE` of a conversation without a user prompt, which is a subagent's task | The prompt |
| `CHECKPOINT` (Antigravity's summary of the conversation so far) | A `Notice` that starts with `Summary of the conversation up to this point:` |
| `ERROR_MESSAGE` | A `Notice` |

### Codex source

| Codex record | Becomes |
|---|---|
| `<user_shell_command>` (a `!` command) | A `ShellCommand`, without the exit code and duration |
| The `<cwd>` in an `<environment_context>`, when the session moved | A `WorkingDirectory` |
| `<subagent_notification>`, and notices casr wrote (`<codex_internal_context source="external_agent">`) | A `Notice` |
| `# AGENTS.md instructions` | Dropped, since the target loads the project's instructions itself |
| `developer` messages (permissions, tools, skills, multi-agent notes) | Dropped |
| Codex's other records (`<skill>`, `<recommended_plugins>`, `<turn_aborted>`, …) | Dropped |
| Claude Code's records, in sessions Codex imported | As for a Claude Code source |

### Pi-Agent and OpenClaw sources

OpenClaw has Pi's entries. Its `custom_message` entries whose type starts with `openclaw` describe OpenClaw itself, such as its tools, and are left out.

| Entry | Becomes |
|---|---|
| A message with the role `bashExecution` (a `!` command) | A `ShellCommand`, without the exit code |
| `custom_message` (a note from an extension) | A `Notice` |
| `compaction` | A `Notice` that starts with `Summary of the conversation up to this point:` |
| `branch_summary` | A `Notice` that starts with `Summary of a part of the conversation that the user went back from:` |

### Amp sources

| Block in a message with the role `info` | Becomes |
|---|---|
| `manual_bash_invocation` (a command you ran yourself) | A `ShellCommand`. If the block is `hidden`, it is left out |
| A text or a summary | A `Notice`, like every message with a role that only its source knows |

Translated records are marked synthetic (`extra.synthetic = true`) so the context budget treats them as context, not as the task.

### Rendering by target

| `HarnessContext` | Codex | Every other target (plain text) |
|---|---|---|
| `ShellCommand` | `<user_shell_command>` `<command>…</command>` `<result>Output: …</result>` `</user_shell_command>` | `The user ran a shell command themselves (not a request):` then `$ cmd` and the output |
| `WorkingDirectory` | `<environment_context>` `<cwd>/path</cwd>` `</environment_context>` (XML-escaped) | `Working directory: /path` |
| `Notice` | `<codex_internal_context source="external_agent">` text `</codex_internal_context>` | The notice text |

Claude Code gets the plain text in a `<system-reminder>` block, on a record marked `isMeta`, as its own harness does.

The Codex forms are the ones Codex itself writes for the same events (its shell-command record also has an exit code and duration, which Claude Code doesn't record). The Codex writer gives them no `user_message` UI event, so the Codex transcript lists only what the user typed while the model still sees the context. A session converted from the `cc_harness_records.jsonl` test fixture looks like this.

```text
response_item user       <environment_context><cwd>/data/projects/start</cwd></environment_context>
event_msg user_message   Why did the hook block that command?
response_item user       Why did the hook block that command?
event_msg agent_message  It matched a destructive-command pattern.
response_item assistant  It matched a destructive-command pattern.
response_item user       <user_shell_command><command>git clone https://example.com/tool.git</command>…
response_item user       <environment_context><cwd>/data/projects/start/tool</cwd></environment_context>
event_msg user_message   /review the parser changes
response_item user       /review the parser changes
event_msg agent_message  Reviewing the parser changes now.
response_item assistant  Reviewing the parser changes now.
response_item user       <codex_internal_context source="external_agent"><task-notification>…
event_msg user_message   Looks good. What should we rename?
response_item user       Looks good. What should we rename?
event_msg agent_message  Rename the tokenizer module.
response_item assistant  Rename the tokenizer module.
```

(Newlines inside the context records are collapsed here.) The fixture's 15 Claude Code records became 10 messages. The `!` caveat, the folder-change reminder, the `/effort` command with its output, a skill body and an injected tool document were dropped. The `!` command and its output merged into one record, the reminder inside the last prompt was stripped, and two folder records were added.

---

## How Sessions Are Written for Codex

Codex keeps two parallel records of a conversation in each rollout file, and a message written to only one of them is invisible to the other side.

- **`response_item`** lines are the model-visible history, replayed to the model on `codex resume`.
- **`event_msg`** lines (`user_message`, `agent_message`) drive the UI transcript.

For each canonical message, the writer (`codex_events_for_message` in `src/providers/codex.rs`) emits these lines.

| Canonical message | Lines written |
|---|---|
| User prompt | `event_msg/user_message`, then `response_item` (role `user`, `input_text`) |
| User message that is Codex context (`<user_shell_command>`, `<environment_context>`, `<codex_internal_context`) | `response_item` only |
| User message carrying tool calls or results | `response_item` only (it is the tail of the previous assistant turn, not a prompt) |
| Assistant reply | `event_msg/agent_message` with the text and rendered tools, then `response_item` (role `assistant`, `output_text`), then `event_msg/token_count` if the source had token usage |
| Assistant reasoning (`--keep-reasoning`) | `event_msg/agent_reasoning` |
| System (for example `--enrich` notices) | `response_item` with role `developer` |
| Tool | `response_item` with role `user`. The Responses API rejects a request with a `tool` message |

The order (UI event first, then the response item) matches Codex's own importer for external sessions.

**Tool calls and results.** Codex parses message content into a closed set of block types (`input_text`, `output_text`, `input_image`). One unknown block, such as an Anthropic-style `tool_use`, makes Codex drop the whole message. casr therefore writes each call and result as an extra text block.

```json
{
  "type": "output_text",
  "text": "[external_agent_tool_call: Read]\ninput: {\"file_path\":\"src/api.rs\"}\n[/external_agent_tool_call]",
  "casr_tool_call": { "id": "toolu_01", "name": "Read", "input": { "file_path": "src/api.rs" } }
}
```

Results use `[external_agent_tool_result]` (or `[external_agent_tool_result: error]`) and a `casr_tool_result` field with `tool_use_id`, `content` and `is_error`. Codex ignores the extra field. casr's Codex reader restores the structured call or result from it and leaves the rendered text out of the message text, so a Codex session written by casr reads back exactly.

**First line.** A `session_meta` line with a fresh UUIDv7 `id` (also as `session_id`), `cwd` (the settled workspace), an RFC 3339 `timestamp`, `originator: "casr"`, `cli_version` (casr's version), `source: "cli"`, `thread_source: "user"` and `model_provider: "openai"`. The model of the source session is kept as `casr_source_model`, which Codex ignores.

**File name.** `~/.codex/sessions/YYYY/MM/DD/rollout-YYYY-MM-DDThh-mm-ss-<uuid>.jsonl`, with the local date and time, as Codex names its own. Codex orders its list by them. Sessions that earlier casr versions named in UTC keep their place, which is off by your UTC offset.

**Thread index.** `codex resume <id>` does not scan rollout files. It looks the ID up in the `threads` table of `~/.codex/state_*.sqlite` (the highest-numbered file wins). After writing the rollout, casr adds one row for the new session.

- It reads the table's schema and writes only columns that exist.
- It copies environment values (`sandbox_policy`, `approval_mode`, `model`, `reasoning_effort` and so on) from your most recent user session, with safe defaults when there is none.
- `first_user_message` and `preview`, which Codex shows in its list, hold the first prompt you typed. Without one they hold the title, since Codex hides threads that have neither.
- It refuses, with a warning, if the schema has a required column it can't fill.
- It writes in one transaction with a 5-second busy timeout, only ever touches the row with the new ID, and checks that the row landed.

If the state database is missing or registration fails, the conversion still succeeds with a warning that names the rollout file. `codex resume <id>` may then report that no saved session was found.

### Paginated history

Current Codex releases keep thread history paginated. Codex then has a `thread_history_*.sqlite` next to the thread index, the thread's row says `history_mode = 'paginated'`, every rollout line carries an `ordinal`, and each turn has `task_started`/`task_complete` events. The rollout casr writes is the older legacy form. Codex resumes a legacy thread, but refuses to rewind or edit a prompt in it (`thread/revert only supports paginated threads`).

Codex moves legacy threads over itself with `codex migrate-rollouts`. After read-back verification, casr runs `codex migrate-rollouts --thread <id> --apply --json` with `CODEX_HOME` set to the home it wrote to. It only does this when that home already holds a `thread_history_*.sqlite`, so a Codex that keeps no paginated history is left alone.

The migration keeps every `response_item` byte for byte, so the model sees the same history. It turns the `user_message`/`agent_message` UI events into per-turn `item_completed` events and drops the `casr_tool_call`, `casr_tool_result` and `casr_source_model` fields. casr reads a migrated thread back with its tool calls and results as text, and without the model of the session it was converted from.

If `codex` isn't on PATH, the command fails, Codex doesn't report the thread as `migrated` or `already_paginated`, or it takes more than 60 seconds, the conversion still succeeds. You get a warning with the command to run yourself.

### Reading Codex sessions

When Codex is the source, `session_meta` gives the ID and workspace, and `response_item` lines become messages (`function_call_output`/`custom_tool_call_output` become tool-role messages). `event_msg/user_message` lines are de-duplicated against the mirrored `response_item`, `agent_message` lines are skipped, and `agent_reasoning` becomes an assistant message authored `reasoning`. A `compacted` line replaces everything read so far with its `replacement_history`, so the converted session holds what Codex actually had in context, not the full archive.

**Rewound and forked threads.** When you rewind a paginated thread, Codex leaves its rollout alone and continues in a new file, `rollout-<time>-<thread>_<segment>.jsonl`. The `history_base` in that file's `session_meta` names the segment it continues (the first file's segment ID is the thread ID) and the first `ordinal` that no longer counts. casr picks the file with the newest `session_meta` timestamp, puts the earlier files' records up to that ordinal in front of it, and leaves the abandoned turns out. A fork points at another thread in the same way and keeps its own ID and folder. Bases are looked up in `sessions/` and `archived_sessions/`. If one can't be read, casr converts the rest and warns that the start is missing.

**Compressed rollouts.** Codex compresses older rollouts in place to `.jsonl.zst`. casr finds and reads them like plain ones and never rewrites them. If both forms of a rollout exist, casr reads the plain one.

---

## Context Budget

Applied by `apply_context_budget` in `src/pipeline.rs` to every conversion that writes (cross-provider, or same-provider with `--enrich`). Steps 1 to 3 each add a warning when they change the session.

1. **Drop reasoning traces** (messages authored `reasoning`) unless `--keep-reasoning`. The warning is `Dropped N source reasoning trace(s); pass --keep-reasoning to retain.`

2. **Trim tool results** longer than `--max-tool-output` characters (default 4,000). The first two-thirds and the last third are kept around this marker.

   ```text
   …[casr: 18234 chars elided]…
   ```

3. **Drop the oldest turns** if the estimated size (characters / 4, counting text, tool names, arguments and results) is over `--max-context-tokens` (default 200,000). casr pins everything up to and including the first message that is not synthetic. That prefix holds the user's original task plus any synthetic context in front of it, such as an `--enrich` notice or the starting-folder record. After the prefix, casr keeps as many of the most recent messages as fit and drops the ones in between.

4. **Repair tool pairs.** Tool calls whose results were dropped, and results whose calls were dropped, are removed (the Anthropic API rejects unpaired ones), along with messages left empty.

`--max-context-tokens 0` and `--max-tool-output 0` turn the cap and the trimming off.

---

## Canonical Session Model

Defined in `src/model.rs`. Every reader produces this and every writer consumes it.

```text
CanonicalSession
  session_id     String             provider-assigned or derived from the file name
  provider_slug  String             e.g. "claude-code"
  workspace      Option<PathBuf>    project folder, if known
  title          Option<String>     explicit title or first user message
  started_at     Option<i64>        epoch milliseconds
  ended_at       Option<i64>        epoch milliseconds
  messages       Vec<CanonicalMessage>
  metadata       serde_json::Value  provider extras (gitBranch, native_name, …)
  source_path    PathBuf            file the session was read from
  model_name     Option<String>     most common model in the session

CanonicalMessage
  idx            usize              0-based, contiguous
  role           User | Assistant | Tool | System | Other(String)
  content        String             flattened text
  timestamp      Option<i64>        epoch milliseconds
  author         Option<String>     model name, "user", "reasoning", "casr-enrichment", …
  tool_calls     Vec<ToolCall>      { id, name, arguments }
  tool_results   Vec<ToolResult>    { call_id, content, is_error }
  extra          serde_json::Value  the raw provider record, kept for round trips;
                                    "synthetic": true marks casr-made context

HarnessContext                      see Harness Record Translation
  ShellCommand { command, output } | WorkingDirectory(PathBuf) | Notice(String)
```

The readers share these helpers.

| Helper | What it does |
|---|---|
| `flatten_content` | Turns strings, arrays of `text`/`input_text`/`output_text` blocks, `tool_use` blocks (as `[Tool: name - what]`), arrays of strings and ChatGPT-style `{parts: [...]}` objects into one string |
| `parse_timestamp` | Accepts integer or float epoch seconds or milliseconds, numeric strings, RFC 3339, and ISO-8601 without a zone (taken as UTC). Numbers below `100_000_000_000` are seconds, and larger ones are milliseconds |
| `normalize_role` | Case-insensitive. `user` → User, `assistant`/`model`/`agent`/`gemini` → Assistant, `tool` → Tool, `system`/`developer` → System, anything else → `Other` |
| `reindex_messages` | Renumbers `idx` after filtering |
| `effective_workspace` | The recorded workspace, else the current folder (never `/tmp`) |
| `transcript_tail` | The last N turns as one-line snippets, for `info --peek` |

---

## Session Resolution

`ProviderRegistry::resolve_session` in `src/discovery.rs` is deterministic and handles these cases.

1. **`--source` looks like a path** (contains `/`, or starts with `.` or `~`). casr reads that file directly and expands `~/`. A "virtual" path whose parent is a file is accepted too, for providers that keep many sessions in one file (`state.vscdb/<id>`, `opencode.db/<id>`, `openclaw-agent.sqlite/<id>`, `.aider.chat.history.md/<id>`). The owning provider is the one whose session folder contains the path. Outside every provider's folders, casr checks the file's shape (Codex `session_meta`, Grok ACP updates, Factory `session_start`, OpenClaw or Pi-Agent `session` headers, Claude Code `sessionId`+`uuid`+`cwd`, ClawdBot bare `role`/`content`, Gemini `sessionId`+`messages`, ChatGPT `mapping`, `.vscdb` for Cursor). If that fails, every provider tries to parse it and the best parse wins. A parse with both a user and an assistant message ranks first, then the one with the most messages.
2. **`--source` is an alias or slug.** Only that provider is asked.
3. **No `--source`.** Every installed provider is asked whether it owns the ID, and all of them are asked (there is no early exit), so a collision is caught.
4. **The result.** With one match, casr uses that one. With several, it fails with `AmbiguousSessionId` and lists the providers.
5. **No match.** casr looks for sessions whose ID starts with what you typed, in any case. If there is one and you typed at least 8 characters, casr uses it and warns which session that is. If there are several, it fails with `AmbiguousSessionId` and lists them, the 10 newest at most. With fewer than 8 characters, it fails with `SessionNotFound` and suggests up to 5 of them.

Each provider recognizes its IDs in its own way. Claude Code looks for `<id>.jsonl` in each project folder. Codex accepts a whole thread ID, a rollout file name, or a path relative to `sessions/`. If several rollouts have the same thread ID, the one started last wins, with a warning in the log if they are copies and not a rewound thread. Database-backed providers look the ID up in their database.

An absolute path or one with `..` is never an ID. To convert a specific file, pass it with `--source <path>`.

---

## Validation Rules

`validate_session` in `src/pipeline.rs` runs after harness translation.

**Errors.** These stop the conversion with `ValidationError`.

- The session has no messages.
- The session has no user message or no assistant message.

**Warnings.** These are shown and the conversion continues.

- No workspace recorded (casr then uses `--workspace` or the current folder, with its own warning).
- No message has a timestamp.
- Fewer than 3 messages.

**Info.** These are shown with `--verbose`.

- The session contains tool calls, whose semantics may not carry over exactly.
- A tool result refers to a tool call ID that isn't in the session.

---

## Read-Back Verification and Atomic Writes

### Verification

After writing, casr reads the first written file with the target's own reader and compares it to what it meant to write:

- The number of messages must match.
- Each message's role bucket must match (`assistant`, or `user` for every other role, because formats like Claude Code JSONL only have user and assistant entries).
- Each message's text must match exactly.

On a mismatch or a read failure, casr removes the written files, restores the `--force` backup if there was one, and fails with `VerifyFailed` (for example `message count mismatch: wrote 12 messages, read back 11; rollback succeeded`). Where sessions share a file, only the new one goes: Cursor's rows are deleted from its database, Aider's history file goes back to its backup, and OpenCode removes the session with `opencode session delete`.

### Atomic writes

Every writer that produces session files goes through `pipeline::atomic_write` (Cursor sessions are inserted into its SQLite database, and OpenCode imports its own). It takes four steps.

1. Create missing parent folders, open only to you (`0700`).
2. If the target exists, fail with `SessionConflict` unless `--force` is given. With `--force`, rename it to `<name>.bak`, or to `<name>.bak.1` … `<name>.bak.99` if that is taken.
3. Write the content to `.casr-tmp-<uuid>` in the same folder, flush and `fsync`. Only you can read it (`0600`), unless it replaces a file: then it gets that file's mode. Sessions converted with an older casr keep the mode they have, which usually lets every user of the machine read them.
4. Rename the temp file onto the target path.

If any step fails, the temp file is deleted and the backup is renamed back. Errors name the provider and the path.

Every writer mints a new session ID for every conversion, so conflicts are rare and the source session is never the file being written. If a writer ever returns the source's ID, the pipeline rolls the write back and fails with `InternalError`.

---

## How `casr list` Works

`list` is built to answer "what did I do in this project?"

- **Scope.** Without flags it shows sessions recorded in the current folder. Most providers also match sessions recorded in its subfolders, but Claude Code and Gemini CLI, which file sessions under a per-folder key, match the exact folder. `--workspace` picks another folder, and `--all` shows everything. Workspace matching accepts several spellings of the same folder: trailing slashes, symlinks resolved by `canonicalize`, and macOS's `/private/var` vs `/var`.
- **Fast paths.** For Claude Code and Gemini CLI, casr finds the project folder from the workspace (Claude Code's path key, Gemini's `.project_root` file or SHA-256 hash) and reads only the sessions in it. Providers that keep many sessions in one database implement `list_sessions()`. Others fall back to a directory walk, 4 levels deep, over `.jsonl`, `.json`, `.vscdb`, `.md`, `.db` and `.sqlite` files.
- **Probe cap.** When sorting by date, casr parses only the most recently modified candidates, `max(limit × 3, 30)` of them when scoped to a workspace and `max(limit × 8, 30)` with `--all`. `--limit 0` lifts the cap.
- **Parallel parsing.** At 256 candidates or more per provider, sessions are parsed in parallel with rayon.
- **Last Active** is the later of the session's last timestamp and the file's modification time.

---

## Provider Format Notes

### Claude Code

- **Files.** Sessions live in `~/.claude/projects/<project-key>/<session-id>.jsonl`. The project key is the workspace path with every non-alphanumeric character replaced by `-` (`/data/projects/my_app` → `-data-projects-my-app`). `claude --resume` only finds sessions under the key of the folder it runs in.
- **Title.** The latest recap Claude Code wrote, or else the first prompt you typed. A session with commands only is titled by the first one, as `! git status` or `/review the parser`.
- **Reading.** Only `user` and `assistant` entries become messages. Text blocks become content, `tool_use`/`tool_result` blocks become structured tool calls and results, and other blocks (thinking, images) are skipped. The **latest** `cwd` is the workspace. `gitBranch` follows the folder it was recorded in, and `HEAD` is ignored. The session ID comes from the first `sessionId`, else the file name. The title is the latest `away_summary` recap, else the first user message that isn't harness chrome. The native name (shown by `list`) is the `/rename` custom title, else the AI title, else a `summary` entry, else the `away_summary`.
- **Rewinds and forks.** Entries form a tree: each names its parent in `parentUuid`, or in `logicalParentUuid` after a compaction. Rewinding to an earlier message, or resuming one with `claude --fork-session`, starts a new branch and leaves the old one in the file. casr walks back from the latest message to the root, and leaves out a side branch when it holds a typed prompt and the live branch continues from the same point with the user's own input. Other side branches are kept: parallel tool calls branch, a `!` command interrupted before it ran leaves a dead end, and a compaction names the end of its preserved messages as its parent, not the last message before it. An `away_summary` sometimes names a parent from before the exchange it summarizes, so casr links it to the entry written just before it. Subagent (`isSidechain`) entries stay outside the tree and are kept.
- **Writing.** casr writes one JSONL entry per message, linked by `parentUuid`. Every non-assistant role becomes a `user` entry. Tool calls and results are native `tool_use`/`tool_result` blocks. Tool inputs are coerced to JSON objects, since the Anthropic API requires that. Each entry carries `cwd` (the workspace), `sessionId` (a new UUIDv4), `version: "casr"` and `gitBranch: "main"`. The file ends with a newline, so the first record Claude Code appends on resume isn't glued to the last line.
- **Model.** On resume, Claude Code restores the model that the assistant entries name, and warns if it doesn't know it. casr keeps a `claude-…` model and otherwise writes `<synthetic>`, Claude Code's own marker for entries no model wrote, so you get your default model without a warning. The original goes into a `casrAuthor` field, which casr reads back.

### Codex

- **Title.** The first prompt you typed. Codex also records project instructions, folders and notices as user messages, and casr skips those. A session with commands only is titled by the first one, as `! git status`.
- **Writing.** See [How Sessions Are Written for Codex](#how-sessions-are-written-for-codex).

### Gemini CLI

- **Files.** Sessions live in `~/.gemini/tmp/<project>/chats/`. `<project>` is a short name that Gemini CLI picks, and `.project_root` in that folder holds the workspace. Older versions used the SHA-256 of the workspace path. When Gemini CLI first runs in a workspace, it copies such a folder to the new one. A session can be in several files then, and casr takes the current one.
- **Format.** Sessions are logs (`session-*.jsonl`): the fields of the session, then messages, and records that change, reorder or take back earlier ones. casr applies them by Gemini CLI's own rules, so what you rewound is gone. Older versions wrote one JSON object per session (`session-*.json`), which casr reads, too.
- **Workspace.** From `.project_root`. For a folder named by a hash, casr takes the path in the first messages that has this hash.
- **Title.** Gemini CLI's own summary, or else the first prompt you typed.
- **Tool results.** casr takes what the model got. What Gemini CLI shows you instead is often only `Found 3 matching file(s)`.
- **Writing.** casr writes `session-<YYYY-MM-DDThh-mm>-<id-prefix>.json`, which every version reads, into the folder that Gemini CLI uses for the workspace. If it has not run there yet, that is the hash folder, which it takes over on its first run. `lastUpdated` is the time of the conversion, since Gemini CLI deletes sessions that were last updated more than 30 days ago (`general.sessionRetention`). The messages keep their times. Tool calls go into the `toolCalls` of a message, each with its `result`. Answers have the type `gemini`: older casr versions wrote `model`, on which current versions of Gemini CLI crash. Checked with Gemini CLI 0.74.1.

### Antigravity CLI

- **Files.** Conversations live in `~/.gemini/antigravity-cli/conversations/<uuid>.db` (SQLite with protobuf blobs) and `~/.gemini/antigravity-cli/brain/<uuid>/.system_generated/logs/transcript.jsonl` (the readable transcript, where casr gets the messages).
- **Long texts.** The transcript has only the first and last 2 KB of a long text, and only the first 2 KB of a long tool argument. casr takes the whole one from the database, if the parts and the size in the transcript fit it. Antigravity clears old tool results and arguments from its database, and casr doesn't look for system messages there. If a text stays cut, it keeps Antigravity's `<truncated N bytes>` line, and a warning says how many replies, tool results, tool calls and system messages are affected.
- **Workspace.** The folder, git root and repository name come from the database. If it can't be read, the folder comes from agy's cache, `cache/conversation_metadata.json`. casr opens the database so that no `-wal` or `-shm` files are left next to it.
- **Not listed.** `casr list` leaves out subagents, which another conversation started, and empty conversations, which Antigravity creates on every start. `casr info <id>` still reads them, and a subagent's metadata names its `parent_conversation_id`. A subagent can be converted by its ID, with its task as the prompt. An empty conversation can't.
- **Steps.** `USER_EXPLICIT` becomes user (the `<USER_REQUEST>` wrapper is removed), a `PLANNER_RESPONSE` from `MODEL` becomes assistant, any other `MODEL` step is a tool result, and `SYSTEM` becomes system. Housekeeping steps are skipped, and so is a model step that was canceled or failed before there was an answer. Its unfinished reasoning is not shown as one.
- **Tool calls.** Antigravity records no call IDs. Results follow their calls one by one and in the same order, so casr pairs them and makes up an ID from the step number (`agy_<step>_<n>`). A call that never got a result, for example because the stream broke off, gets an error result that says so. Arguments, which the transcript has as JSON in strings, become plain values. The `Created At:` and `Completed At:` lines ahead of a result are removed.
- **Model.** Each answer keeps the model that `agy` recorded for it, such as `gemini-4-neon-xhigh`. The session's model is the one with the most answers.
- **Resume command.** casr prints `agy --conversation <uuid>`, and `agy` uses the model you chose in it.

### Cursor

- **Store.** Sessions live in the `state.vscdb` SQLite database under Cursor's config folder. Modern sessions are in `cursorDiskKV` (`composerData:<id>` for the session, `bubbleId:<composerId>:<bubbleId>` for each message), and older ones are in `ItemTable`.
- **Addressing.** casr uses a virtual path `state.vscdb/<encoded-session-id>` for lookup and verification.

### Aider

- **File.** Sessions live in `.aider.chat.history.md`, an append-only Markdown log holding many sessions. `# aider chat started at …` starts a session, `####` lines are user messages, `>` lines are tool output, other text is the assistant.
- **IDs.** Aider has none, so casr derives one from the session's start time (`YYYY-MM-DDThh-mm-ss`) and addresses it as `<history-file>/<id>`. If the history already has a session from that second, casr stamps the new one with the next free second.
- **Writing.** casr appends a new `# aider chat started at …` session to `.aider.chat.history.md` in `AIDER_HOME` if it is set, else in the workspace. The whole file is rewritten atomically and the previous version is kept as `.aider.chat.history.md.bak` (then `.bak.1`, …), whether or not you pass `--force`. If the existing file can't be read, the conversion stops.
- **What Aider restores.** `aider --restore-chat-history` skips every line that starts with `#` and leaves out all `>` lines. casr therefore writes tool results and system messages as user messages, and indents a line of the assistant by one space if it starts with `# `, `>` or `#### `. Lines that start with `# casr:` are notes for casr's reader: where the session came from, and where one of two messages of the same role ends.

### OpenCode

- **Layouts.** A database has one of three layouts, detected from `sqlite_master`: OpenCode 2 (`session_v2` plus the `session_message` entry log), OpenCode 1.x (`session`/`message`/`part`) or the archived Go version (`sessions`/`messages`). A database that OpenCode 2 took over still has the old 1.x tables, so casr looks for the 2.x ones first.
- **Reading.** In 2.x, `user`/`assistant`/`system` entries map directly, and an assistant's `tool` parts become tool calls plus results. `shell` and `synthetic` entries become tool-side turns, and a completed `compaction` becomes system context. Model, agent and location switches are skipped. In every layout, reasoning becomes a message of its own, and so does text that follows a tool call, after the call's result.
- **Writing.** The rows are a projection of OpenCode's own event log, so casr never inserts any. It runs `opencode session import <file> --directory <workspace> --standalone` with the session in the format of `opencode session export`, then reads the new session back from OpenCode's database. The file is readable only by you and is deleted right after. `--standalone` gives the import a server of its own, which ends with it. OpenCode loads its config and plugins for this, but casr turns scheduled automations off.
- **What you see.** Context that nobody typed, such as a change of folder, reaches the model but not the transcript. A call without a recorded result is shown as aborted.
- **When it can't work.** The conversion fails, and leaves nothing behind, if `opencode` isn't on `PATH` or has no `session import`, if the workspace folder doesn't exist, or if the import takes longer than `CASR_OPENCODE_TIMEOUT` seconds. casr also stops if the database still has the 1.x layout, because the import would migrate all of it. Start OpenCode 2 once to do that yourself.
- **Another database.** OpenCode doesn't know `OPENCODE_DB_PATH` and `OPENCODE_HOME`. If one of them names a database OpenCode wouldn't open, the resume command starts with `OPENCODE_DB=<path>`. If it names a database of the Go version, casr writes that layout itself and warns that current OpenCode doesn't read it.
- **Old conversions.** Earlier versions of casr wrote to `<workspace>/.opencode/opencode.db`. `casr list --workspace <folder>` still shows those sessions. To convert one again, run casr in that folder.

### Pi-Agent

- **Files.** casr writes version 3 of Pi's session format, the one current Pi uses, so Pi doesn't convert the file when it opens it. The file goes into the folder of the session's working directory, where `pi --continue` and `/resume` look. In a session folder you chose yourself (`PI_CODING_AGENT_SESSION_DIR` or `sessionDir`), Pi has no such folders, and neither has casr.
- **Model.** Pi opens a session with the model of its last answer, and finds that by provider and name. casr names the provider for Claude, OpenAI, Gemini and Grok models. OpenAI's models have two in Pi. casr takes `openai` or `openai-codex` if one of them is `defaultProvider` in your Pi settings, and otherwise `openai-codex` for Codex sessions and `openai` for all others. For other models, or if you aren't signed in to the provider, Pi says `Could not restore model …` and uses your default.
- **Tools.** Calls and results are Pi's own `toolCall` blocks and `toolResult` messages. Pi has one message for each result. If a message of the source had several, casr marks the entries (`casr_continues`) and joins them again when it reads the session.
- **Reading.** Sessions of all three format versions work, and so do conversions by earlier versions of casr. Those have results as text, and lie directly in the sessions folder.
- **Branches.** After you go back with `/tree`, Pi keeps what you left in the file. casr reads the branch that Pi would continue. If an entry on the way back is missing from the file, casr keeps everything before the gap and warns.
- **What the model sees.** casr applies Pi's `context_edit` entries, so a message that was left out for the model isn't converted either. It leaves out `!!` commands, which Pi doesn't show the model. Messages from before a compaction are kept, next to Pi's summary of them.
- **Reasoning.** `thinking` blocks become messages of their own, which conversions drop unless you give `--keep-reasoning`. Reasoning kept from another tool is written as `thinking` too.

### OpenClaw

- **Where sessions are.** Current OpenClaw keeps each agent's sessions in a database of its own, and moves those that were idle for 30 days into compressed files. casr reads both without changing them, for every agent, and also the `.jsonl` files of older versions. If a session is in the database and in a file, casr takes the one in the database.
- **IDs.** casr lists the session's ID. It also finds a session by the key OpenClaw's commands use, such as `agent:main:main`, which stands for the current session of that key. Earlier ones have their own IDs.
- **What `casr list` leaves out.** Subagents and sessions without a transcript. A subagent can still be converted by its ID.
- **Resets and branches.** `/new` and `/reset` start over in the same session. casr takes what came after, as OpenClaw does, and says how many messages it left out. After a rewind, it reads the branch OpenClaw would continue.
- **Damage.** Entries that can't be read are counted in a warning. An agent's database that can't be read is skipped, with a log message, and the other agents are still searched.
- **Writing.** OpenClaw derives several tables from a session, so casr never inserts any rows. It puts the session into the agent's `sessions` folder in the format of older versions, runs `openclaw doctor --session-sqlite import` for it, and reads it back from the database. The agent is `main`, or the only one there is. OpenClaw keeps the imported files in `session-sqlite-import-archive/`.
- **When it can't work.** The conversion fails, and leaves nothing behind, if `openclaw` isn't on `PATH`, if its Gateway or another OpenClaw is running, or if the import fails or takes longer than `CASR_OPENCLAW_TIMEOUT` seconds. It also fails if the `sessions` folder has files that OpenClaw has not imported yet, because the import would take those along. A dry run reports all of this except a failed import.
- **Opening the session.** OpenClaw opens sessions by their key, so casr prints `openclaw tui --local --session agent:main:explicit:<session-id>`. While a Gateway runs, leave out `--local`. OpenClaw works in its agent's workspace folder, not in the folder of the converted session, and casr says so in a warning.
- **Older versions.** If OpenClaw has session files and no database, or if there is neither a database nor an `openclaw` on `PATH`, casr writes a session file. `openclaw tui` then only opens OpenClaw.

### Others

The remaining formats are Amp (thread JSON with Anthropic-style blocks), Cline (task folders with `api_conversation_history.json` and `ui_messages.json`, and numeric IDs), ChatGPT (`mapping` tree JSON, unencrypted v1 only; casr reads the branch that ends in `current_node`, so replies to a prompt you later edited are left out), ClawdBot (bare `{role, content, timestamp}` JSONL), Vibe (a folder with OpenAI-style messages in `messages.jsonl` and `meta.json`; in current versions a store with what the user saw, what the model gets, and a journal of the latest changes, which casr puts together), Factory (`session_start` header plus `message` entries), OpenClaw (typed entries with content blocks), Kiro (`.json` metadata, `.jsonl` journal of `Prompt`/`AssistantMessage`/`ToolResults`, optional `.history`) and Grok Build (ACP `session/update` stream in `updates.jsonl`, metadata in `summary.json`). Factory and OpenClaw files written by casr name the session they came from in the header, Vibe's in `meta.json` (`casr_source_provider`, `casr_source_session_id`). Each provider file in `src/providers/` opens with a description of its format.

---

## Adding a New Provider

Implement `Provider` (`src/providers/mod.rs`) in `src/providers/<name>.rs` and add it to `ProviderRegistry::default_registry()` in `src/discovery.rs`.

| Method | Required | Purpose |
|---|---|---|
| `name()`, `slug()`, `cli_alias()` | Yes | Display name, slug stored in sessions, short alias |
| `detect()` | Yes | Installed or not, with evidence strings (binary on `PATH`, data folder present) |
| `session_roots()` | Yes | Folders where sessions live, used for `--source <path>` ownership and `list` walks |
| `owns_session(id)` | Yes | Return the session's path if this provider has it |
| `read_session(path)` | Yes | Native format → `CanonicalSession` |
| `write_session(session, opts)` | Yes | `CanonicalSession` → native format via `pipeline::atomic_write`, returning paths, new ID and resume command |
| `resume_command(id)` | Yes | The exact command a user should run |
| `capabilities()` | No | Whether casr can read and write sessions, whether the resume command opens the session itself, and a note for users. Everything works by default |
| `check_target()` | No | Refuse to be a target at the moment, for example because a program is missing. Asked before the source is read, in dry runs too. Refuses by default if `capabilities().write` is `false` |
| `check_session(session)` | No | Refuse one session, for example because its folder doesn't exist. Asked in dry runs too. Takes every session by default |
| `list_sessions()` | No | Enumerate sessions when several live in one file or database, or when a file isn't named after its session's ID. Return the IDs that `owns_session` accepts, since casr completes the start of an ID from this list |
| `translate_harness_records(session, target)` | No | Rewrite this tool's own harness records for another tool (no change by default) |
| `render_harness_context(context)` | No | Render another tool's `HarnessContext` natively (plain text by default) |
| `stores_tool_blocks()` | No | Return `true` if the writer stores tool calls and results in a form of their own and the reader returns them apart from the text. Otherwise the pipeline describes them in the text (default) |
| `keeps_results_with_calls()` | No | Return `true` if the tool stores a result in the assistant's message, with its call. Otherwise the pipeline moves results into a message of their own (default) |
| `storable_text(text)` | No | Return the text as this provider can store it, if it can't store it as it is, such as other line endings. Applied before writing, so that read-back compares like with like |
| `rollback_write(written)` | No | Take back a write that failed verification. Deletes the written files and restores the backup by default, so override it if sessions share a file or database |

Follow these conventions.

- Support an environment variable that relocates the provider's data, so tests and users can sandbox it.
- Skip malformed lines with a `warn!` instead of failing, unless the session is unusable.
- Keep the raw record in `message.extra` and provider fields in `session.metadata`.
- Mint a new session ID on every write, in the tool's own ID format. The pipeline rejects a writer that returns the source session's ID.
- Read your own output back exactly, or the pipeline's verification will catch you.
- Never invent a workspace path.

Add reader and writer unit tests next to the code, fixtures under `tests/fixtures/<provider>/`, round-trip tests (`read(write(read(x)))`), and CLI coverage through `list`, `info` and `resume`.

---

## Repository Layout

```text
cross_agent_session_resumer/
├── Cargo.toml              single crate; package cross_agent_session_resumer, lib and binary casr
├── rust-toolchain.toml     pinned nightly (nightly-2026-08-31)
├── build.rs                embeds git SHA, build time and target (vergen-gitcl)
├── install.sh              upstream installer (downloads upstream releases)
├── src/
│   ├── main.rs             clap CLI, shorthand rewriting, output rendering
│   ├── lib.rs              library entry point
│   ├── model.rs            CanonicalSession, CanonicalMessage, HarnessContext, helpers
│   ├── discovery.rs        provider registry, detection, session resolution, git root lookup
│   ├── pipeline.rs         conversion pipeline, validation, context budget, atomic writes
│   ├── responses.rs        typed JSON response structs (schema_version 2)
│   ├── error.rs            CasrError variants
│   ├── subprocess.rs       running a target's own CLI with a time limit
│   ├── private_files.rs    files and folders that only their owner can open
│   └── providers/
│       ├── mod.rs          Provider trait
│       ├── json_lines.rs   reading files with a JSON value on each line
│       ├── claude_code.rs  Claude Code reader/writer and harness translation
│       ├── codex.rs        Codex reader/writer, thread index registration
│       ├── gemini.rs       Gemini CLI
│       ├── antigravity.rs  Antigravity CLI (read only)
│       └── aider.rs, amp.rs, chatgpt.rs, clawdbot.rs, cline.rs, cursor.rs, factory.rs,
│           grok.rs, kiro.rs, openclaw.rs (and openclaw/import.rs, store.rs, tree.rs),
│           opencode.rs (and opencode/import.rs),
│           pi_agent.rs, vibe.rs (and vibe/unified.rs)
├── tests/                  integration suites and fixtures (tests/fixtures/<provider>/)
├── scripts/                e2e_test.sh, real_e2e_test.sh, sandboxed_cli_smoke.sh, real_provider_smoke.sh
└── docs/                   CASS porting notes and independence policy
```

casr adapts some reader logic from [coding_agent_session_search](https://github.com/Dicklesworthstone/coding_agent_session_search) (CASS) but never depends on it at build or run time. `docs/cass-independence-policy.md` explains why, and CI enforces it.

---

## Testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

These commands run part of the suite.

```bash
cargo test --lib                          # unit tests next to the code
cargo test --test cli_e2e_test            # CLI end to end, fixture homes in temp folders
cargo test --test roundtrip_test          # cross-provider round-trip matrix
cargo test --lib providers::codex         # one module's unit tests
```

The integration suites live in `tests/`.

| Suite | Covers |
|---|---|
| `cli_e2e_test.rs` | The CLI end to end, including the fork's tests that Codex gets each tool output once and that harness records are translated (Codex) or rendered as plain text (Gemini) |
| `roundtrip_test.rs`, `real_world_roundtrip_test.rs` | Conversion matrices on synthetic and sanitized real sessions |
| `writer_test.rs`, `golden_output_test.rs` | Writer output and golden-file conformance |
| `pipeline_test.rs` | Pipeline stages with mock providers and error injection |
| `discovery_test.rs`, `invalid_session_id_test.rs` | Detection and session lookup |
| `json_contract_test.rs` | Every `--json` output shape |
| `atomic_write_test.rs`, `error_paths_test.rs` | Write safety and failure handling |
| `malformed_input_test.rs`, `corrupted_sqlite_test.rs` | Bad input and broken databases |
| `fixtures_test.rs`, `cass_parity_test.rs` | The fixture corpus and parity with CASS readers |
| `grok_test.rs`, `kiro_test.rs`, `opencode_v2_test.rs` | Provider-specific integration |
| `openclaw_db_test.rs` | OpenClaw's databases as a source, and as a target through OpenClaw's import |
| `opencode_import_test.rs` | Handing sessions to `opencode session import`, and what happens when that fails |
| `antigravity_fixture_test.rs` | The generator of the Antigravity fixtures, and that the committed files match it |
| `scalability_test.rs` | Large-session performance |
| `trace_event_test.rs`, `verbose_trace_test.rs`, `pipeline_trace_test.rs` | Logging output |

None of them runs an installed `opencode`. A stand-in from `tests/fake_opencode/` comes first on `PATH`.

There are also four shell harnesses.

```bash
bash scripts/e2e_test.sh            # full matrix, error cases and JSON output, in temp homes
bash scripts/real_e2e_test.sh       # copies your real sessions into sandboxes and converts them
bash scripts/sandboxed_cli_smoke.sh # asks the installed CLIs about converted fixtures, in a sandbox
bash scripts/real_provider_smoke.sh # opt-in; uses real provider homes and CLIs
```

`sandboxed_cli_smoke.sh` finds out whether the current versions of the tools still read what casr writes, which casr's own tests can't. It converts a fixture for each of Claude Code, Codex, Gemini CLI, Grok Build, OpenCode and Pi that is installed, and has the tool list or load it. It runs them in [bubblewrap](https://github.com/containers/bubblewrap) (Linux only), without network and with your home hidden, so it can't touch your sessions or call a model. It takes a few seconds, and reports PASS/FAIL/SKIP per tool. Name targets to check only those, for example `sandboxed_cli_smoke.sh cod pi`. The options are at the top of the script.

`real_provider_smoke.sh` works in your real provider folders and runs the real CLIs to check that CC↔Codex, CC↔Gemini and Codex↔Gemini conversions resume, then reports PASS/FAIL/SKIP per path under `artifacts/real-smoke/<timestamp>/` (or `SMOKE_ARTIFACTS_DIR`). Neither of the two smoke scripts is run in CI. The other scripts never write to real provider homes.

The repository's CI workflow (`.github/workflows/ci.yml`) runs format, clippy, unit, integration, coverage, round-trip, performance, end-to-end and release-build jobs. GitHub Actions has no recorded runs on this fork, so run the commands above locally.

---

## Troubleshooting

### `Session '<id>' not found`

The ID isn't owned by any installed provider casr checked. If the message asks `Did you mean …?`, you typed the start of an ID, but fewer than the 8 characters casr needs.

```bash
casr list --all                          # list every session casr can see
casr providers                           # is the source tool detected?
casr resume cc <id> --source cod         # search one provider only
casr resume cc <id> --source /path/to/session.jsonl   # skip discovery
```

If the tool keeps its data somewhere unusual, set its override variable (see [Configuration](#configuration)).

If you run several Claude Code accounts, casr uses the one in `CLAUDE_CONFIG_DIR`, which Claude Code passes on to the `!` commands you run in a session. For a session from another account, name that account's folder. `casr providers` shows the folder in use.

```bash
CLAUDE_HOME=~/.claude-work casr resume cod <id>
```

### `Session '<id>' found in multiple providers`

Two tools claim the same ID. The message lists them, so choose one with `--source`.

```bash
casr resume cc <id> --source cod
```

### `Several session IDs start with '<id>'`

You typed part of an ID, and it fits more than one session. Type more of it. Codex, Grok and other tools start their IDs with the time, so sessions from the same minute can share more than 8 characters.

### `Unknown provider alias '<x>'`

The message lists every valid alias. For example, `codex` and `cod` both work, but `cx` does not. `claude`, `cc` and `claude-code` all work.

### Codex says "No saved session found with ID"

casr couldn't register the session in Codex's thread index. Look for a warning like `Codex thread index (<your Codex folder>/state_*.sqlite) not found` or `Could not register the session in the Codex thread index`. Run Codex once so it creates its state database, then convert again. Each conversion makes a new session, so this is safe to repeat.

### Codex can't rewind or edit a prompt: `thread/revert only supports paginated threads`

The thread is in Codex's legacy history format. Either casr couldn't migrate it (the conversion warned you), or it was converted by an older casr. Run `codex migrate-rollouts --thread <id> --apply` (without `--apply` it only reports), then reopen the thread. See [Paginated history](#paginated-history).

### Claude Code says the session doesn't exist

`claude --resume` only looks in the project folder for the directory you run it from. Run it from the session's workspace, or convert again with the folder you want.

```bash
casr resume cc <id> --workspace ~/projects/myapp
cd ~/projects/myapp && claude --resume <new-id>
```

### `Session validation failed: Session must have at least one user message and one assistant message.`

The source session is one-sided, for example a session that was opened and closed before the agent replied. There is nothing to resume.

### `Written file(s) could not be read back (…). This is a bug in casr.`

The writer and reader disagree. casr has already removed the written files and restored any backup. Re-run with `--trace` to see where they differ.

```bash
casr resume cod <id> --trace 2> casr-trace.log
```

### `Antigravity CLI cannot be a target`

casr can't create Antigravity conversations. Convert from `agy` to another tool instead, for example with `casr resume cc <agy-uuid> --source agy`.

### The target has less history than the source

The context budget trimmed it, and the warnings say what was dropped. To send everything, run this.

```bash
casr resume cod <id> --max-context-tokens 0 --max-tool-output 0
```

### `--workspace … does not exist`

casr only warns about this and still writes the session with that folder. Create the folder before resuming, or Claude Code won't find the session. OpenCode takes no session for a missing folder, so there the conversion fails.

### Wrong source tool detected

Pin it with `--source <alias>` or point at the file with `--source <path>`.

---

## Limitations

| Area | Current state |
|---|---|
| Images | Not carried over. Claude Code image blocks are dropped, and the target sees `[Image #1]`-style text with no picture. A Claude Code `[Image: source: …]` note survives as a notice, so the target learns the file path but not the pixels |
| Thinking and reasoning | Claude Code thinking blocks are not read. Reasoning traces from Amp, Codex, Grok, Kiro, OpenClaw, OpenCode, Pi and Vibe are dropped unless `--keep-reasoning` |
| Harness translation | Implemented for Claude Code, Codex, Gemini CLI, Amp, Antigravity, OpenClaw and Pi-Agent sources. Native rendering exists for Codex and Claude Code, and other targets get plain text. Records from other sources pass through unchanged |
| Tool calls in text-only targets | ClawdBot, Factory, Cursor, ChatGPT and Aider get tool calls and results as text. Of a call's arguments, only the most telling one is kept |
| Antigravity CLI | Read only, so it can't be a target. Long texts that it cleared from its database stay cut, with a warning |
| OpenCode | As a target it needs OpenCode 2 on `PATH` and a workspace folder that exists. The import command is marked experimental in OpenCode, and casr was tested with 2.6.6 |
| OpenClaw | As a target it needs `openclaw` on `PATH` and a stopped Gateway. casr was tested with 2026.12.18. If the read-back check fails, only OpenClaw can delete the session again, and casr prints the command |
| ChatGPT | Only unencrypted v1 desktop conversations, and the default location is macOS only |
| Resume commands | For 6 of the 16 targets, the command doesn't open the converted session itself. See "Resume by ID" in [Supported Providers](#supported-providers) |
| Codex thread index | Needs an existing `~/.codex/state_*.sqlite` with a schema casr can fill. Otherwise `codex resume <id>` may not find the session |
| Claude Code output | Every written entry has `gitBranch: "main"` and `version: "casr"`, whatever the source recorded |
| Tool side effects | Tool calls are history. The target does not re-run them and doesn't know their results beyond the recorded (possibly trimmed) output |
| Snapshot | A conversion copies the session as it is at that moment. Later turns in either tool stay separate |
| Format drift | Provider formats are undocumented and change, so a new version of a tool can need reader or writer updates |
| Prebuilt binaries | None for this fork, and upstream binaries lack the fork's changes |

---

## Editor and Terminal Integrations

One community-built shortcut wraps casr.

- **iTerm2 (macOS).** [pirate/iterm-agent-fork](https://github.com/pirate/iterm-agent-fork) is a hotkey that forks the active session into a different coding agent through casr.

It is an external project and uses whichever casr is on your `PATH`.

---

## FAQ

### Does casr change my source session?

No. It only reads the source. It writes new files into the target tool's storage and, for Codex, adds one row for the new session to `~/.codex/state_*.sqlite`.

### Can I convert the Claude Code session I'm in right now?

Yes. Type `casr resume cod "$CLAUDE_CODE_SESSION_ID"` after `!`, or have Claude run it. The conversion captures the session up to that moment.

### Why does every conversion produce a new session ID?

Writers mint a fresh ID (a UUID for most tools) so a conversion never overwrites an earlier one or the source. Converting the same session twice gives two independent target sessions, and the source's ID keeps pointing at the source alone.

### Do I have to type the whole session ID?

No. The first 8 characters are enough if no other session's ID starts with them. casr then prints which session it used. A whole ID always wins over longer ones that start with it.

### How do I know which casr I'm running?

Run `casr --version`. Upstream and this fork are both `0.5.0`, but the git SHA in parentheses tells them apart.

### What if the target file already exists?

casr stops with `SessionConflict`. With `--force` it renames the old file to `.bak` (then `.bak.1`, …) and writes the new one. Because writers use a new ID each time, this rarely happens. Shared index files are the exception. Aider always appends to `.aider.chat.history.md`, and Cline always adds the new task to `state/taskHistory.json`. Both keep the previous file as a `.bak`.

### Can I convert within the same provider?

Yes, but without `--enrich` it is a no-op that prints the original resume command. With `--enrich`, casr writes a new copy with the synthetic context prepended.

### Does the target tool need to be installed?

No. casr warns that the target isn't detected and writes the files anyway. You need the tool only to resume.

### Why did `--dry-run` report more messages than the real conversion?

The dry run stops before the context budget, which can drop reasoning traces and old turns.

### Why doesn't the Codex UI show the shell commands I ran in Claude Code?

They are written as Codex context records for the model only, the way Codex records its own shell commands and folder changes. The model sees them, but the transcript lists only what you typed.

### Can I script casr?

Yes. Use `--json`, check the exit code (`0` success, `1` failure, `2` usage error), and read error envelopes from stderr. `error_type` values are listed in [Error types](#error-types).

### How do I debug a conversion?

`--verbose` for debug logs, `--trace` for per-message detail, or `RUST_LOG=casr=trace` when you can't change the command line. Logs go to stderr, so `--json` output on stdout stays clean.

### Is my data sent anywhere?

No. casr reads and writes local files only and makes no network requests.

---

## About Contributions

This repository is a fork. casr was created by Jeffrey Emanuel, and his policy for the original project follows. Please don't report problems with this fork's changes to the upstream project, because that code isn't in it.

*About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---

## License

MIT License (with OpenAI/Anthropic Rider). Copyright (c) 2026 Jeffrey Emanuel. See [LICENSE](LICENSE).
