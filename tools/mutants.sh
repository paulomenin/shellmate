#!/bin/sh
# Mutation testing: change the code on purpose and check that a test fails.
#
#   tools/mutants.sh                 the security modules (about 30 minutes)
#   tools/mutants.sh ARGS...         anything else, passed to cargo-mutants:
#       tools/mutants.sh -p shellmate-core -f 'crates/shellmate-core/src/command/*.rs'
#       tools/mutants.sh --list      only list the mutants
#
# Results are in target/mutants*/mutants.out/ (missed.txt is the list to work through).
set -eu
cd "$(dirname "$0")/.."

jobs=2
timeout=240

if ! cargo mutants --version >/dev/null 2>&1; then
    echo "cargo-mutants is not installed. Run:" >&2
    echo "  mise install" >&2
    exit 1
fi

# instrumented-speed builds are slow: stretch the helper-program time limits
export SHELLMATE_TIME_SCALE="${SHELLMATE_TIME_SCALE:-5}"

# Each job builds a copy of the workspace (about 1.5 GB). Build them here, not in /tmp,
# which is often a small tmpfs with a quota. The tests still get the usual temp folder:
# under the repo, the tests that expect "no project" or "no git repo" would find this one.
# --gitignore keeps the copies from copying this folder (and earlier copies) again.
test_tmp="${TMPDIR:-/tmp}"
export TMPDIR="$PWD/.mutants-tmp"
mkdir -p "$TMPDIR"
set -- --gitignore=true \
    --cargo-test-arg="--config=env.TMPDIR.value=\"$test_tmp\"" \
    --cargo-test-arg=--config=env.TMPDIR.force=true "$@"

if [ $# -gt 3 ]; then
  exec cargo mutants -j $jobs --timeout $timeout "$@"
fi

cargo mutants -j $jobs --timeout $timeout "$@" -o target/mutants-core -p shellmate-core \
    -f 'crates/shellmate-core/src/command/*.rs' \
    -f 'crates/shellmate-core/src/tools/*.rs' \
    -f 'crates/shellmate-core/src/engine/tool_calls/*.rs' \
    -f 'crates/shellmate-core/src/present/*.rs' \
    -f 'crates/shellmate-core/src/present/rich/*.rs' \
    -f 'crates/shellmate-core/src/render.rs' \
    -f 'crates/shellmate-core/src/sanitize.rs' \
    -f 'crates/shellmate-core/src/secret_cmd.rs' \
    -f 'crates/shellmate-core/src/secrets.rs' \
    -f 'crates/shellmate-core/src/validate/*.rs' || true
cargo mutants -j $jobs --timeout $timeout "$@" -o target/mutants-builtin -p shellmate-builtin \
    -f 'crates/shellmate-builtin/src/middleware_redact/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_man/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_help/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_exec/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_read/*.rs' || true

echo
echo "== summary =="
for d in core builtin; do
    f="target/mutants-$d/mutants.out"
    printf '%s: caught %s, missed %s, timeouts %s\n' "$d" \
        "$(wc -l < "$f/caught.txt")" "$(wc -l < "$f/missed.txt")" "$(wc -l < "$f/timeout.txt")"
done
echo "missed mutants are listed in target/mutants-*/mutants.out/missed.txt"
