#!/usr/bin/env bash
# scripts/sandboxed_cli_smoke.sh — Do the real CLIs see the sessions casr writes?
#
# Converts a fixture into each installed CLI and asks that CLI about the session,
# with its own listing or by loading it. casr's tests check casr against itself,
# so they miss a format that the tool no longer reads.
#
# Everything runs in bubblewrap: no network, so no model can be called, and the
# real home is hidden except for folders with programs. Each CLI gets a home of
# its own below one temporary folder. Linux only. NOT run in CI.
#
# Usage:
#   bash scripts/sandboxed_cli_smoke.sh [target...]     # default: all of them
# Optional:
#   CASR_BIN=/path/to/casr       the build to test (default: target/debug/casr)
#   SMOKE_ROOT=/path/to/folder   a new or empty folder for the homes and logs
#   SMOKE_MODEL=<model>          an Anthropic model the installed CLIs know
#   SMOKE_CODEX=/path/to/codex   a program that is not the first on PATH; also
#                                SMOKE_CLAUDE, SMOKE_GEMINI, SMOKE_GROK,
#                                SMOKE_OPENCODE and SMOKE_PI
#   SMOKE_PROGRAM_DIRS=a:b       more folders with programs to show in the sandbox
#
# Artifacts, in the folder it prints:
#   - matrix.tsv: PASS/FAIL/SKIP per target with the reason, and as MANUAL what
#     only a person can check
#   - <target>/run.log: every command with its exit code and time
#   - <target>/logs/: stdout and stderr of every command
set -euo pipefail

declare -A PROGRAM=([cc]=claude [cod]=codex [gmi]=gemini [grk]=grok [opc]=opencode [pi]=pi)

# ---------------------------------------------------------------------------
# Inside the sandbox: one target
# ---------------------------------------------------------------------------

# The first reason counts. The rest of the checks still run, for their logs.
fail() {
    [[ -s "$ROOT/result" ]] || printf 'FAIL\t%s\n' "$*" >"$ROOT/result"
}

# run <name> <command...>: keep the output in logs/<name>.{out,err}.
run() {
    local name=$1 code=0 start=$EPOCHREALTIME
    shift
    timeout 25 "$@" >"$ROOT/logs/$name.out" 2>"$ROOT/logs/$name.err" || code=$?
    printf '%s: %s\n    exit %s after %s ms\n' "$name" "$*" "$code" \
        "$(((${EPOCHREALTIME/./} - ${start/./}) / 1000))" >>"$ROOT/run.log"
    return "$code"
}

# The first line a command printed, errors first.
why() {
    cat "$ROOT/logs/$1.err" "$ROOT/logs/$1.out" | grep -m 1 . || echo "no output"
}

# rpc <name> <start of the last answer> <requests> <command...>: send the
# requests, one on each line, and close stdin once the last one is answered.
rpc() {
    local name=$1 last=$2 requests=$3
    shift 3
    : >"$ROOT/logs/$name.out"
    {
        printf '%s\n' "$requests"
        for _ in {1..150}; do
            grep -q "^$last" "$ROOT/logs/$name.out" && break
            sleep 0.1
        done
    } | run "$name" "$@"
}

# convert <target> <fixture>: sets SESSION and FILE.
convert() {
    run "convert" /tmp/casr --json resume "$1" x --source "$2" --workspace "$PWD" || {
        fail "casr could not convert: $(why convert)"
        exit 0
    }
    SESSION=$(jq -r .target_session_id "$ROOT/logs/convert.out")
    FILE=$(jq -r '.written_paths[0]' "$ROOT/logs/convert.out")
    if [[ -f "$FILE" ]]; then cp "$FILE" "$ROOT/logs/written"; fi
}

# Every text of the Claude Code fixture has to be in the output of a command.
check_texts() {
    local text
    while IFS= read -r text; do
        jq -se --argjson text "$text" 'any(.. | strings; contains($text))' \
            "$ROOT/logs/$1.out" >/dev/null || fail "$1 does not show the message $text"
    done < <(jq -c 'select(.message) | .message.content | if type == "string" then . else .[].text? // empty end' "$CC_FIXTURE")
}

# The tool may add to the file, but not rewrite what casr wrote.
check_file_kept() {
    cmp -s -n "$(stat -c %s "$ROOT/logs/written")" "$ROOT/logs/written" "$FILE" ||
        fail "the tool rewrote the file"
}

target_cod() {
    local init='{"id":1,"method":"initialize","params":{"clientInfo":{"name":"casr-smoke","version":"1"}}}
{"method":"initialized"}'
    # Codex creates its thread index, where casr adds the session.
    rpc first-start '{"id":1,' "$init" codex app-server || true
    convert cod "$CC_FIXTURE"

    # Codex sorts by the local time in the file names. Its own sessions from an
    # hour before and after have to end up around the converted one.
    local offset id name
    for offset in -1 +1; do
        id=00000000-0000-7000-8000-0000000000$([[ $offset == -1 ]] && echo 01 || echo 02)
        name=$CODEX_HOME/sessions/$(date -d "$offset hour" +%Y/%m/%d/rollout-%Y-%m-%dT%H-%M-%S)-$id.jsonl
        mkdir -p "$(dirname "$name")"
        jq -c --arg id "$id" --arg time "$(date -u -d "$offset hour" +%Y-%m-%dT%H:%M:%S.000Z)" \
            '.timestamp = $time | if .type == "session_meta"
             then .payload.id = $id | .payload.timestamp = $time else . end' "$ROOT/logs/written" >"$name"
    done

    rpc ask '{"id":3,' "$init
{\"id\":2,\"method\":\"thread/list\",\"params\":{}}
{\"id\":3,\"method\":\"thread/read\",\"params\":{\"threadId\":\"$SESSION\",\"includeTurns\":true}}" \
        codex app-server || true
    local order
    order=$(jq -r 'select(.id == 2) | .result.data[].id' "$ROOT/logs/ask.out" | tr '\n' ' ')
    [[ $order == *"$SESSION"* ]] || fail "thread/list does not show the session"
    [[ $order == "00000000-0000-7000-8000-000000000002 $SESSION 00000000-0000-7000-8000-000000000001 " ]] ||
        fail "thread/list has the session in the wrong place: $order"
    check_texts ask
}

target_opc() {
    # Here OpenCode itself takes the session from casr.
    convert opc "$CC_FIXTURE"
    run list opencode session list --standalone --format json || fail "opencode session list failed: $(why list)"
    grep -q "$SESSION" "$ROOT/logs/list.out" || fail "opencode session list does not show the session"
    run export opencode session export --standalone "$SESSION" || fail "opencode session export failed: $(why export)"
    check_texts export
}

target_gmi() {
    echo '{"security":{"auth":{"selectedType":"gemini-api-key"}},"general":{"disableAutoUpdate":true}}' \
        >"$GEMINI_CLI_HOME/.gemini/settings.json"
    convert gmi "$CC_FIXTURE"
    # The first start moves the folder of the project, and may list too early.
    run first-start gemini --skip-trust --list-sessions || true
    run list gemini --skip-trust --list-sessions || fail "gemini --list-sessions failed: $(why list)"
    cat "$ROOT/logs/list.out" "$ROOT/logs/list.err" | grep -q "$SESSION" ||
        fail "gemini --list-sessions does not show the session"
}

target_pi() {
    convert pi "$CC_FIXTURE"
    rpc ask '{"id":"2",' '{"id":"1","type":"get_state"}
{"id":"2","type":"get_messages"}' pi --mode rpc --session "$SESSION" || fail "pi --session failed: $(why ask)"
    if grep -q "Could not restore model" "$ROOT/logs/ask.err"; then
        fail "$(grep "Could not restore model" "$ROOT/logs/ask.err"). If $SMOKE_MODEL is no longer in Pi, set SMOKE_MODEL"
    fi
    check_texts ask
    check_file_kept
}

target_cc() {
    convert cc "$CODEX_FIXTURE"
    # Claude Code answers /context by itself. A session it can't find is an error.
    if run missing claude -p --resume 99999999-9999-4999-8999-999999999999 /context </dev/null; then
        fail "claude does not complain about a session that isn't there, so this check proves nothing"
    fi
    run context claude -p --resume "$SESSION" /context </dev/null ||
        fail "claude --resume failed: $(why context)"
    check_file_kept
    echo "that no 'Session model … could not be restored' appears, which only 'claude --resume' without -p shows" \
        >"$ROOT/manual"
}

target_grk() {
    convert grk "$CC_FIXTURE"
    run list grok sessions list </dev/null || fail "grok sessions list failed: $(why list)"
    grep -q "$SESSION" "$ROOT/logs/list.out" || fail "grok sessions list does not show the session"
}

# Nothing is converted unless all of this holds.
check_sandbox() {
    local name
    for name in HOME TMPDIR XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_CACHE_HOME \
        CLAUDE_CONFIG_DIR CODEX_HOME GEMINI_CLI_HOME GROK_HOME PI_CODING_AGENT_DIR; do
        [[ ${!name} == "$ROOT"/* ]] || fail "$name is not in the sandbox: ${!name}"
    done
    for name in .claude .claude.json .codex .config .gemini .grok .pi .local/share/opencode .local/state; do
        [[ ! -e "$REAL_HOME/$name" ]] || fail "the real ~/$name can be seen in the sandbox"
    done
    if tail -n +3 /proc/net/dev | grep -qv '^ *lo:'; then fail "the sandbox has a network"; fi
    if { : >"/etc/casr-smoke"; } 2>/dev/null; then fail "the sandbox can write to /etc"; fi
    [[ ! -s "$ROOT/result" ]]
}

if [[ ${1:-} == --inside ]]; then
    ROOT=$2 TARGET=$3 REAL_HOME=$4
    export XDG_CONFIG_HOME=$HOME/.config XDG_DATA_HOME=$HOME/.local/share \
        XDG_STATE_HOME=$HOME/.local/state XDG_CACHE_HOME=$HOME/.cache \
        CLAUDE_CONFIG_DIR=$HOME/.claude CODEX_HOME=$HOME/.codex GEMINI_CLI_HOME=$HOME \
        GROK_HOME=$HOME/.grok PI_CODING_AGENT_DIR=$HOME/.pi/agent
    # Without a key, some of them ask for a login first. No request gets out.
    export ANTHROPIC_API_KEY=sk-ant-made-up GEMINI_API_KEY=made-up OPENAI_API_KEY=made-up XAI_API_KEY=made-up
    # Claude Code retries for 20 seconds if there is no address to connect to.
    export ANTHROPIC_BASE_URL=http://127.0.0.1:9
    export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 PI_OFFLINE=1 \
        GEMINI_CLI_NO_RELAUNCH=true GEMINI_FORCE_FILE_STORAGE=true
    check_sandbox || exit 0
    mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" \
        "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" "$HOME/.gemini" "$GROK_HOME" "$PI_CODING_AGENT_DIR"
    CC_FIXTURE=$ROOT/claude.jsonl CODEX_FIXTURE=/tmp/fixtures/codex/codex_modern.jsonl
    sed "s/claude-sonnet-4-5-20250929/$SMOKE_MODEL/g" /tmp/fixtures/claude_code/cc_simple.jsonl >"$CC_FIXTURE"
    "target_$TARGET"
    [[ -s "$ROOT/result" ]] || printf 'PASS\t%s\n' "$SESSION" >"$ROOT/result"
    exit 0
fi

# ---------------------------------------------------------------------------
# Outside: set up the sandboxes, run them at the same time, collect the results
# ---------------------------------------------------------------------------

SCRIPT=$(readlink -f "${BASH_SOURCE[0]}")
PROJECT_ROOT=$(cd "$(dirname "$SCRIPT")/.." && pwd)
CASR=$(readlink -f "${CASR_BIN:-$PROJECT_ROOT/target/debug/casr}")
SMOKE_MODEL=${SMOKE_MODEL:-claude-opus-5-5}

for program in bwrap jq timeout; do
    command -v "$program" >/dev/null || { echo "$program is needed, and it is not on PATH" >&2; exit 2; }
done
[[ -x "$CASR" ]] || { echo "no casr at $CASR: run 'cargo build' or set CASR_BIN" >&2; exit 2; }

targets=("$@")
[[ $# -gt 0 ]] || targets=(cc cod gmi grk opc pi)
for target in "${targets[@]}"; do
    [[ -n ${PROGRAM[$target]:-} ]] || { echo "unknown target '$target', choose from: ${!PROGRAM[*]}" >&2; exit 2; }
done

BASE=${SMOKE_ROOT:-$(mktemp -d "${TMPDIR:-/tmp}/casr-smoke.XXXXXX")}
mkdir -p "$BASE"
BASE=$(readlink -f "$BASE")
[[ -z $(ls -A "$BASE") ]] || { echo "$BASE is not empty" >&2; exit 2; }

# Folders where package managers put programs, and nothing else.
binds=()
IFS=: read -ra more_dirs <<<"${SMOKE_PROGRAM_DIRS:-}"
for dir in "$HOME"/{.asdf,.bun,.cargo/bin,.local/bin,.local/lib,.local/share/claude,.local/share/mise,.local/share/pnpm,.npm-global,.nvm,.opencode/bin,.volta} \
    "${more_dirs[@]}"; do
    if [[ -n $dir && -d $dir ]]; then binds+=(--ro-bind "$dir" "$dir"); fi
done

# sandbox <root> <command...>
sandbox() {
    local root=$1
    shift
    bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp --tmpfs "$HOME" "${binds[@]}" \
        --ro-bind "$CASR" /tmp/casr --ro-bind "$SCRIPT" /tmp/smoke.sh \
        --ro-bind "$PROJECT_ROOT/tests/fixtures" /tmp/fixtures --bind "$root" "$root" \
        --unshare-net --unshare-pid --die-with-parent --chdir "$root/ws" \
        env -i PATH="$root/bin:$PATH" HOME="$root/home" TMPDIR="$root/tmp" SMOKE_MODEL="$SMOKE_MODEL" \
        LANG=C.UTF-8 TERM=dumb NO_COLOR=1 TZ=America/Chicago "$@"
}

# The first program on PATH that runs in the sandbox. A wrapper that depends on
# something in the real home doesn't.
find_program() {
    local root=$1 name=$2 candidate override=SMOKE_${2^^}
    while IFS= read -r candidate; do
        if sandbox "$root" timeout 20 "$candidate" --version </dev/null >"$root/version" 2>&1; then
            echo "$candidate"
            return
        fi
    done < <(if [[ -n ${!override:-} ]]; then echo "${!override}"; else type -ap "$name" | awk '!seen[$0]++'; fi)
}

check_target() {
    local target=$1 root=$BASE/$1 name=${PROGRAM[$1]} program
    mkdir -p "$root"/{home,ws,tmp,bin,logs}
    program=$(find_program "$root" "$name")
    if [[ -z $program ]]; then
        printf 'SKIP\t%s is not installed, or does not run in the sandbox\n' "$name" >"$root/result"
        return
    fi
    ln -s "$program" "$root/bin/$name"
    echo "$program: $(head -n 1 "$root/version")" >"$root/run.log"
    sandbox "$root" bash /tmp/smoke.sh --inside "$root" "$target" "$HOME" >"$root/logs/script.out" 2>&1 ||
        echo "the script stopped" >>"$root/logs/script.out"
    [[ -s "$root/result" ]] || printf 'FAIL\tthe check did not finish, see logs/script.out\n' >"$root/result"
}

for target in "${targets[@]}"; do check_target "$target" & done
wait

failed=0
printf 'target\tprogram\tresult\tdetail\n' >"$BASE/matrix.tsv"
for target in "${targets[@]}"; do
    printf '%s\t%s\t%s\n' "$target" "${PROGRAM[$target]}" "$(<"$BASE/$target/result")" | tee -a "$BASE/matrix.tsv"
    if [[ $(<"$BASE/$target/result") == FAIL* ]]; then failed=1; fi
    if [[ -s "$BASE/$target/manual" ]]; then
        printf '%s\t%s\tMANUAL\t%s\n' "$target" "${PROGRAM[$target]}" "$(<"$BASE/$target/manual")" |
            tee -a "$BASE/matrix.tsv"
    fi
done
echo "Logs: $BASE"
exit "$failed"
