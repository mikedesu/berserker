#!/usr/bin/env bash

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
helper="${repo_root}/scripts/bsk-mythos-auth"
tmpdir="${TMPDIR:-/tmp}"
tmpdir="${tmpdir%/}"
test_root="$(mktemp -d "${tmpdir}/bsk-mythos-auth-test.XXXXXX")"

cleanup() {
    case "${test_root}" in
        "${tmpdir}"/bsk-mythos-auth-test.*) rm -rf -- "${test_root}" ;;
        *) echo "refusing to remove unexpected test path: ${test_root}" >&2 ;;
    esac
}
trap cleanup EXIT HUP INT TERM

source_state="${test_root}/source.json"
profile_dir="${test_root}/profile"
mkdir -p "${profile_dir}"

jq -n '{primaryApiKey:"sk-ant-api03-fresh-test",marker:"source"}' >"${source_state}"
jq -n '{primaryApiKey:"sk-ant-api03-stale-test",marker:"target"}' \
    >"${profile_dir}/.claude.json"

BERSERKER_CLAUDE_SOURCE_STATE="${source_state}" \
BERSERKER_MYTHOS_CLAUDE_CONFIG_DIR="${profile_dir}" \
    "${helper}" --copy-only >/dev/null

file_mode() {
    if stat -c %a "$1" >/dev/null 2>&1; then
        stat -c %a "$1"
    else
        stat -f %Lp "$1"
    fi
}

jq -e '.marker == "source" and .primaryApiKey == "sk-ant-api03-fresh-test"' \
    "${profile_dir}/.claude.json" >/dev/null
[[ "$(file_mode "${profile_dir}/.claude.json")" == 600 ]]

shopt -s nullglob
backups=("${profile_dir}/backups"/.claude.json.before-bsk-sync.*)
shopt -u nullglob
(( ${#backups[@]} >= 1 ))
backup_state="${backups[0]}"
[[ -f "${backup_state}" ]]
jq -e '.marker == "target" and .primaryApiKey == "sk-ant-api03-stale-test"' \
    "${backup_state}" >/dev/null

jq -n '{oauthAccount:{accountUuid:"subscription-only-test"}}' >"${source_state}"
if BERSERKER_CLAUDE_SOURCE_STATE="${source_state}" \
    BERSERKER_MYTHOS_CLAUDE_CONFIG_DIR="${profile_dir}" \
    "${helper}" --copy-only >/dev/null 2>&1; then
    echo "subscription-only source was accepted" >&2
    exit 1
fi

jq -e '.marker == "source" and .primaryApiKey == "sk-ant-api03-fresh-test"' \
    "${profile_dir}/.claude.json" >/dev/null
