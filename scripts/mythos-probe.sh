#!/bin/sh
# Mythos reachability probes for berserker. Prints no key material.
# Keys are passed to curl on stdin, so they never appear in process
# arguments or in the output.
#
# usage: sh /tmp/mythos-probe.sh all      <- runs the whole comparison (recommended)
#        sh /tmp/mythos-probe.sh 0|1|2    <- the original single probes
#
# "all" tries every combination below for each key it can find, and labels
# each result. Worst case it costs about $0.35; a few cents is typical.
#   keys:    the Claude Code login key (~/.claude.json), and
#            $BERSERKER_ANTHROPIC_API_KEY when that variable is set
#   calls:   model lookup (free), a tiny Mythos message, and a tiny
#            Haiku message as a control (does this key work for direct
#            calls at all?)
#   header:  with and without anthropic-workspace-id
set -eu

KEYFILE="${MYTHOS_PROBE_KEYFILE:-$HOME/.claude.json}"
API="${MYTHOS_PROBE_API:-https://api.anthropic.com}"
# The workspace id is account-specific, so it is never hardcoded here: take it
# from $MYTHOS_PROBE_WORKSPACE_ID, else from the Anthropic profile on this machine.
WS="${MYTHOS_PROBE_WORKSPACE_ID:-$(jq -r '.workspace_id // empty' "$HOME/.config/anthropic/configs/default.json" 2>/dev/null || true)}"
if [ -z "$WS" ]; then
  echo "no workspace id: set \$MYTHOS_PROBE_WORKSPACE_ID" >&2
  exit 1
fi
VER="anthropic-version: 2026-10-21"
MYTHOS="claude-mythos-5-2"
CONTROL="claude-haiku-5-5"
SHOW_MSG='{model, stop_reason, text: ([.content[]? | select(.type=="text") | .text] | join("")), usage, error}'
SHOW_MODEL='{id, max_input_tokens, max_tokens, error}'
KEEP='^(HTTP/|retry-after|anthropic-ratelimit|x-ratelimit|request-id|anthropic-organization-id|x-should-retry)'

have_stored() { [ -n "$(jq -r '.primaryApiKey // empty' "$KEYFILE" 2>/dev/null)" ]; }
have_env() { [ -n "${BERSERKER_ANTHROPIC_API_KEY:-}" ]; }

# printf is a shell builtin, so the key stays out of the process table.
key_header() {
  case "$1" in
    env) printf 'x-api-key: %s\n' "$BERSERKER_ANTHROPIC_API_KEY" ;;
    stored) printf 'x-api-key: %s\n' "$(jq -r '.primaryApiKey' "$KEYFILE")" ;;
  esac
}

# call <stored|env> <models|message> <ws|nows> <model>
call() {
  src=$1; kind=$2; ws=$3; model=$4
  hdrs=$(mktemp); body=$(mktemp)
  echo "### key=$src  call=$kind  model=$model  workspace-header=$ws"
  if [ "$kind" = models ]; then url="$API/v1/models/$model"; else url="$API/v1/messages"; fi
  set -- -sS "$url" -D "$hdrs" -o "$body" -H @- -H "$VER"
  if [ "$ws" = ws ]; then set -- "$@" -H "anthropic-workspace-id: $WS"; fi
  if [ "$kind" = message ]; then
    set -- "$@" -H 'content-type: application/json' -d "$(jq -cn --arg m "$model" \
      '{model:$m,max_tokens:2048,output_config:{effort:"low"},messages:[{role:"user",content:"Reply with exactly: connection ok"}]}')"
  fi
  key_header "$src" | curl "$@" || echo "(curl failed)"
  grep -i -E "$KEEP" "$hdrs" | tr -d '\r' || echo "(no status line received)"
  if [ "$kind" = models ]; then show=$SHOW_MODEL; else show=$SHOW_MSG; fi
  jq -c "$show" "$body" 2>/dev/null || { echo "(body is not JSON:)"; head -c 400 "$body"; echo; }
  echo
  rm -f "$hdrs" "$body"
}

pick_key() {
  if have_env; then echo env; elif have_stored; then echo stored; else
    echo "no key: set \$BERSERKER_ANTHROPIC_API_KEY, or log in to Claude Code with the Console account" >&2
    exit 1
  fi
}

matrix() {
  src=$1
  call "$src" models  ws   "$MYTHOS";  sleep 1
  call "$src" models  nows "$MYTHOS";  sleep 1
  call "$src" message ws   "$MYTHOS";  sleep 1
  call "$src" message nows "$MYTHOS";  sleep 1
  call "$src" message nows "$CONTROL"; sleep 1
}

case "${1:-}" in
  all)
    echo "probe run at $(date -u '+%Y-%m-%d %H:%M:%S') UTC"
    echo
    if have_stored; then matrix stored; else echo "### key=stored: none found in $KEYFILE"; echo; fi
    if have_env; then matrix env; else echo "### key=env: \$BERSERKER_ANTHROPIC_API_KEY is not set"; echo; fi
    ;;
  0) call "$(pick_key)" models  ws   "$MYTHOS" ;;
  1) call "$(pick_key)" message ws   "$MYTHOS" ;;
  2) call "$(pick_key)" message nows "$MYTHOS" ;;
  *) echo "usage: sh $0 all | 0 | 1 | 2" >&2; exit 2 ;;
esac
