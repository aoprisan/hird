#!/bin/sh
# TEMPORARY: diagnose the simultaneous-dispatch race on CI runners.
set -u
repo=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
tmp=$(mktemp -d)
cp -r "$repo/herdr-plugin" "$tmp/plugin"
cat >>"$tmp/plugin/lib.sh" <<'LIB'
_ev() { printf '%s %s %s\n' "$(date +%s.%N)" "$$" "$*" >>"$RACE_LOG"; }
worker_busy() {
    _state=$("$herdr" agent get "$1" 2>/dev/null </dev/null) || { _ev "get $1 FAILED"; return 1; }
    _ev "get $1 -> $_state"
    printf '%s\n' "$_state" | grep -Eq '"agent_status"[[:space:]]*:[[:space:]]*"(working|blocked)"'
}
worker_prompt() {
    _ev "prompt $1"
    if "$herdr" agent prompt "$1" "$2" --wait --until working --timeout 5000 >/dev/null 2>&1 </dev/null; then
        _ev "prompt $1 ok"; return 0
    fi
    _ev "prompt $1 nonzero"; worker_busy "$1"
}
lock_release() {
    [ "${locked:-no}" = yes ] || { _ev "release (not held)"; return 0; }
    rm -f "$lock/pid.$$"; rmdir "$lock" 2>/dev/null || _ev "release rmdir failed"
    locked=no; _ev "released"
}
lock_acquire() {
    _lock_waits=0; _lock_nameless=0
    while ! mkdir "$lock" 2>/dev/null; do
        [ -d "$lock" ] || { _ev "acquire: lock vanished, giving up"; return 1; }
        _ev "acquire: busy, files=$(ls "$lock" 2>&1 | tr '\n' ,)"
        lock_reap
        _lock_waits=$((_lock_waits + 1))
        [ "$_lock_waits" -lt "$_lock_max_waits" ] || { _ev "acquire: timed out"; return 1; }
        lock_wait
    done
    locked=yes
    : >"$lock/pid.$$" 2>/dev/null || { _ev "acquire: pid file failed"; lock_release; return 1; }
    _ev "acquired"
}
LIB
mkdir -p "$tmp/bin" "$tmp/state"
sed -n '/^cat >"\$tmp\/bin\/herdr" <<.EOF.$/,/^EOF$/p' "$repo/.github/scripts/check-herdr-plugin.sh" | sed '1d;$d' >"$tmp/bin/herdr"
chmod +x "$tmp/bin/herdr"
printf 'worker claude claude-code browser,network\nworker codex codex,codex-cli filesystem,shell\n' >"$tmp/dispatch.conf"
run() {
    RACE_LOG="$tmp/log" FAKE_HERDR_LOG="$tmp/prompts" FAKE_HERDR_STATE="$tmp/state" FAKE_HERDR_MODE=plain \
    HERDR_BIN="$tmp/bin/herdr" HIRD_HERDR_ROSTER="$tmp/dispatch.conf" HIRD_HERDR_LOCK="$tmp/dispatch.lock" \
    HIRD_EVENT=filed HIRD_TASK=7 HIRD_TITLE=t HIRD_RECUSED= HIRD_REQUIRES= \
    sh "$tmp/plugin/dispatch.sh"
}
echo "nproc=$(nproc) sh=$(readlink -f /bin/sh) sleep-fraction=$(sleep 0.05 && echo yes || echo no)"
bad=0; shown=0
for i in $(seq 1 40); do
    echo idle >"$tmp/state/claude"; echo idle >"$tmp/state/codex"; : >"$tmp/prompts"; : >"$tmp/log"
    run & a=$!; run & b=$!; wait $a; wait $b
    p=$(tr '\n' ' ' <"$tmp/prompts")
    case "$p" in *claude*codex*|*codex*claude*) ;; *)
        bad=$((bad + 1))
        if [ $shown -lt 2 ]; then shown=$((shown + 1)); echo "--- iteration $i prompted: $p (a=$a b=$b)"; cat "$tmp/log"; fi ;;
    esac
done
echo "bad=$bad of 40"
rm -rf "$tmp"
