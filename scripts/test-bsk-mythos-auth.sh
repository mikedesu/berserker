#!/usr/bin/env bash

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
helper="${repo_root}/scripts/bsk-mythos-auth"
test_root="$(mktemp -d "${TMPDIR:-/tmp}/bsk-mythos-auth-test.XXXXXX")"

cleanup() {
    case "${test_root}" in
        "${TMPDIR:-/tmp}"/bsk-mythos-auth-test.*) rm -rf -- "${test_root}" ;;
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

jq -e '.marker == "source" and .primaryApiKey == "sk-ant-api03-fresh-test"' \
    "${profile_dir}/.claude.json" >/dev/null
[[ "$(stat -c %a "${profile_dir}/.claude.json")" == 600 ]]

backup_state="$(find "${profile_dir}/backups" -maxdepth 1 -type f \
    -name '.claude.json.before-bsk-sync.*' -print -quit)"
[[ -n "${backup_state}" ]]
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
