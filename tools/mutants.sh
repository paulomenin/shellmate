#!/bin/sh
# Mutation testing: change the code on purpose and check that a test fails.
#
#   tools/mutants.sh                 the security modules (about 30 minutes)
#   tools/mutants.sh ARGS...         anything else, passed to cargo-mutants:
#       tools/mutants.sh -p shellmate-core -f 'crates/shellmate-core/src/command/*.rs'
#       tools/mutants.sh --list      only list the mutants
#
# Results are in target/mutants*/mutants.out/ (missed.txt is the list to work through).
# MUTANTS_JOBS sets how many mutants are built at once (default 1).
# The whole body is one { } block, so the shell reads it all before it starts. A run takes an hour,
# and a shell that reads the file as it goes breaks when the script is edited meanwhile.
{
set -eu
cd "$(dirname "$0")/.."

jobs=${MUTANTS_JOBS:-1}   # build copies at once; each takes 1 to 1.5 GB in $TMPDIR
timeout=240

if ! cargo mutants --version >/dev/null 2>&1; then
    echo "cargo-mutants is not installed. Run:" >&2
    echo "  mise install" >&2
    exit 1
fi

# instrumented-speed builds are slow: stretch the helper-program time limits
export SHELLMATE_TIME_SCALE="${SHELLMATE_TIME_SCALE:-5}"

# Every mutant is an incremental build, so link time adds up: link with mold (pinned in
# mise.toml) when it is installed. Only this script uses it; plain cargo keeps the default.
mold=$(mise which mold 2>/dev/null || command -v mold || true)
if [ -n "$mold" ] && [ "$(uname -s)" = Linux ]; then
    host=$(rustc -vV | sed -n 's/^host: //p' | tr 'a-z-' 'A-Z_')
    export "CARGO_TARGET_${host}_RUSTFLAGS=-C link-arg=-fuse-ld=mold -C link-arg=-B$(dirname "$mold")"
    echo "linking with $mold"
fi

if [ $# -gt 0 ]; then
  exec cargo mutants -j $jobs --timeout $timeout "$@"
fi

# cargo-mutants exits 2 for missed mutants and 3 for timeouts: results, not failures, so the next set
# still runs. Anything else (the tree did not build or pass unmutated, a bad option) fails the script.
failed=0
broke() { rc=$?; [ $rc -eq 2 ] || [ $rc -eq 3 ] || failed=$rc; }
mkdir -p target   # cargo-mutants does not create the parent of -o (a fresh checkout has no target/)

cargo mutants -j $jobs --timeout $timeout -o target/mutants-core -p shellmate-core \
    -f 'crates/shellmate-core/src/command/*.rs' \
    -f 'crates/shellmate-core/src/tools/*.rs' \
    -f 'crates/shellmate-core/src/engine/tool_calls/*.rs' \
    -f 'crates/shellmate-core/src/present/*.rs' \
    -f 'crates/shellmate-core/src/present/rich/*.rs' \
    -f 'crates/shellmate-core/src/render.rs' \
    -f 'crates/shellmate-core/src/sanitize.rs' \
    -f 'crates/shellmate-core/src/secret_cmd.rs' \
    -f 'crates/shellmate-core/src/secrets.rs' \
    -f 'crates/shellmate-core/src/validate/*.rs' || broke
cargo mutants -j $jobs --timeout $timeout -o target/mutants-builtin -p shellmate-builtin \
    -f 'crates/shellmate-builtin/src/middleware_redact/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_man/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_help/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_exec/*.rs' \
    -f 'crates/shellmate-builtin/src/tool_read/*.rs' || broke

echo
echo "== summary =="
for d in core builtin; do
    f="target/mutants-$d/mutants.out"
    [ -f "$f/caught.txt" ] || { echo "$d: no results (see the errors above)"; continue; }
    printf '%s: caught %s, missed %s, timeouts %s\n' "$d" \
        "$(wc -l < "$f/caught.txt")" "$(wc -l < "$f/missed.txt")" "$(wc -l < "$f/timeout.txt")"
done
echo "missed mutants are listed in target/mutants-*/mutants.out/missed.txt"
exit $failed
}
