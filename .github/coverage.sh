#!/usr/bin/env bash
# Which code of the engine and of the C ABI do the tests reach? Needs
# `rustup component add llvm-tools` and Python. Run it from the root of the
# repository, on Linux; more in book/reference/contributing/testing.md.
#
# The C oracle is not used. A process that a test kills leaves no counts.
# Fails if a test fails, but only after the report.
set -uo pipefail

export CARGO_TARGET_DIR=${COVERAGE_DIR:-target/coverage}
out=$(mkdir -p "$CARGO_TARGET_DIR/report" && cd "$CARGO_TARGET_DIR/report" && pwd)
jobs=${COVERAGE_JOBS:-$(nproc)}
tools=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin
[ -x "$tools/llvm-cov" ] || { echo "rustup component add llvm-tools"; exit 1; }
packages=(-p inno-rs -p book -p harness -p innodb-capi-abi -p innodb-capi-ctest)

export RUSTFLAGS="-C instrument-coverage"
# Build scripts and proc macros are instrumented too.
export LLVM_PROFILE_FILE=$out/build-%4m.profraw
cargo test "${packages[@]}" --lib --bins --tests --no-run \
    --message-format json >"$out/build.json" || exit 1

# Each test runs in a process of its own: threads that count in the same
# memory slow each other down ten times. The processes share 32 files for each
# program.
rm -f "$out"/*.profraw
export LLVM_PROFILE_FILE=$out/%32m.profraw
python3 - "$out/build.json" <<'EOF' >"$out/tests.txt"
import json, os, subprocess, sys
for line in open(sys.argv[1]):
    m = json.loads(line) if line.startswith("{") else {}
    if m.get("executable") and m["profile"]["test"]:
        program, home = m["executable"], os.path.dirname(m["manifest_path"])
        tests = subprocess.run([program, "--list", "--format", "terse"],
                               cwd=home, capture_output=True, text=True)
        for test in tests.stdout.splitlines():
            if test.endswith(": test"):
                print(home, program, test.removesuffix(": test"))
EOF
# As in .cargo/config.toml, because Cargo doesn't start them.
export RUST_MIN_STACK=16777216
one_test() {
    cd "$1" && export CARGO_MANIFEST_DIR=$1
    log=$("$2" --exact "$3" --nocapture 2>&1) || printf 'FAILED %s\n%s\n' "$3" "$log"
}
export -f one_test
xargs -P "$jobs" -L 1 bash -c 'one_test "$@"' _ <"$out/tests.txt" \
    >"$out/failed.log"
echo "$(wc -l <"$out/tests.txt") tests, $(grep -c '^FAILED ' "$out/failed.log")" \
    "failed, see $out/failed.log"

"$tools/llvm-profdata" merge --failure-mode=all -sparse "$out"/*.profraw \
    -o "$out/all.profdata" || exit 1
objects=()
while read -r program; do objects+=(-object "$program"); done < <(
    grep -o '"executable":"[^"]*"' "$out/build.json" | cut -d'"' -f4 | sort -u
)
"$tools/llvm-cov" export --instr-profile "$out/all.profdata" \
    --num-threads="$jobs" "${objects[@]:1}" -- src capi \
    >"$out/coverage.json" || exit 1
python3 .github/coverage.py "$out/coverage.json" "$out/lcov.info" \
    >"$out/gaps.txt" || exit 1
sed '/^# /,$d' "$out/gaps.txt"
echo "What no test reaches: $out/gaps.txt"
if [ -s "$out/failed.log" ]; then
    cat "$out/failed.log"
    exit 1
fi
