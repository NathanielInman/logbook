#!/usr/bin/env bash
# Runs a build against this machine's real PipeWire and voxtype, beside the
# installed daemon and without touching it, and says what it would put in the
# bar. The tests' graphs are made up: only this sees a real one. It records
# nothing.
#
#   scripts/live-check.sh [logbook binary]   default: target/release/logbook
#
# Exits 1 with error: lines when the bar's text is too long, or when the build
# and the installed daemon disagree on the lamp or on who has the mic. If the
# change means them to, say why before releasing.
set -uo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin="$(realpath -- "${1:-${CARGO_TARGET_DIR:-$root/target}/release/logbook}")"
max=40
bad=0
err() { printf 'error: %s\n' "$*" >&2; bad=1; }
for tool in jq timeout; do
  command -v "$tool" >/dev/null || { err "$tool is not installed"; exit 1; }
done
[[ -x $bin ]] || { err "$bin is not built"; exit 1; }
# A build that predates the code says nothing about it. A binary named on the
# command line (an old release, the installed one) is taken as it is.
if (($# == 0)); then
  newer="$(find "$root/crates" "$root/Cargo.toml" "$root/Cargo.lock" -type f -newer "$bin" -print -quit)"
  if [[ -n $newer ]]; then
    err "$bin is older than ${newer#"$root"/}; build it first"
    exit 1
  fi
fi
echo "checking $("$bin" --version) ($bin)"

# The socket's path has to be short.
base="${XDG_RUNTIME_DIR:?}"
work="$(mktemp -d "$base/lblive.XXXXXX")" || exit 1
pid=""
# shellcheck disable=SC2329 # the trap calls it
cleanup() {
  [[ -n $pid ]] && kill "$pid" 2>/dev/null && wait "$pid" 2>/dev/null
  rm -rf "$work"
}
trap cleanup EXIT
mkdir -p "$work"/{run,state,cfg,meetings,screen}
chmod 700 "$work/run"
cat >"$work/cfg/config.toml" <<C
[meeting]
dir = "$work/meetings"
dnd = false
[screen]
dir = "$work/screen"
dnd = false
C

mine=(env LOGBOOK_RUNTIME_DIR="$work/run" LOGBOOK_STATE_DIR="$work/state"
  LOGBOOK_CONFIG_DIR="$work/cfg")
# env becomes the daemon, so pid is the daemon's own. A function here would
# leave a shell in between, and killing that leaves the daemon running.
"${mine[@]}" "$bin" daemon >"$work/log" 2>&1 &
pid=$!

# Ready when it has heard from PipeWire.
new=""
for _ in {1..50}; do
  new="$("${mine[@]}" timeout 2 "$bin" status --json 2>/dev/null)"
  [[ "$(jq -r .mic_known <<<"${new:-null}" 2>/dev/null)" == true ]] && break
  new=""
  sleep 0.1
done
if [[ -z $new ]]; then
  err "the build did not hear from PipeWire in 5 seconds"
  cat "$work/log" >&2
  exit 1
fi
sleep 1 # links come after nodes
new="$("${mine[@]}" timeout 2 "$bin" status --json)"
bar="$("${mine[@]}" timeout -k 1 2 "$bin" bar </dev/null 2>/dev/null | sed -n 1p)"
text="$(jq -r .text <<<"$bar")" || { err "the bar line is not JSON: $bar"; exit 1; }
echo "bar: $text"
((${#text} <= max)) || err "the bar's text is ${#text} characters (at most $max): $text"

pick='"lamp " + .lamp, (.mic[] | "mic " + .name + (if .dictation then " (dictation)" else "" end))'
old="$(timeout 2 logbook status --json 2>/dev/null)"
if [[ -z $old ]]; then
  echo "no installed daemon to compare with"
elif ! d="$(diff <(jq -r "$pick" <<<"$old" | sort) <(jq -r "$pick" <<<"$new" | sort))"; then
  err "$(logbook --version) (<) and $("$bin" --version) (>) disagree:"
  printf '%s\n' "$d" >&2
fi
exit $bad
