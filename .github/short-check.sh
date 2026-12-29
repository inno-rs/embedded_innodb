#!/usr/bin/env bash
# Whether the engine works at all, in a few minutes with a debug build: basic
# work with a crash (tests/short_check.rs), a C program linked with the static
# and the dynamic library, and the two C examples, YCSB and TPC-C. Run it from
# the root of the repository.
#
# It goes on after a failure, and says at the end what has failed.
set -uo pipefail

target=${CARGO_TARGET_DIR:-target}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
failed=()

# Runs a command, for at most $2 seconds. Shows the end of its output if it
# fails.
step() {
    local name=$1 limit=$2
    shift 2
    if timeout "$limit" "$@" > "$dir/log" 2>&1; then
        echo "ok      $name"
    else
        echo "FAILED  $name (exit status $?)"
        tail -n 40 "$dir/log" | sed 's/^/        /'
        failed+=("$name")
    fi
}

link() {
    local libs
    libs=$(cargo rustc -q --color never -p innodb-capi --crate-type staticlib \
        -- --print native-static-libs 2>&1 |
        sed -n 's/.*native-static-libs: //p')
    cargo build -p innodb-capi &&
        cc -I capi/include capi/ctest/c/link_check.c "$target/debug/libinnodb.a" \
            $libs -o "$dir/static" &&
        cc -I capi/include capi/ctest/c/link_check.c -L "$target/debug" \
            -linnodb -o "$dir/dynamic"
}

# The builds have no limit, so that a slow machine doesn't count as a failure.
build() {
    cargo test -p inno-rs --test short_check --no-run &&
        cargo build -p innodb-capi-ctest --bins && link
}
if ! build > "$dir/log" 2>&1; then
    tail -n 40 "$dir/log"
    echo "It doesn't build."
    exit 1
fi

step "create, insert, split, read, update, delete, rollback, crash, start" 500 \
    cargo test -p inno-rs --test short_check -- --nocapture --test-threads=1
step "C program with the static library" 60 "$dir/static"
step "C program with the dynamic library" 60 \
    env LD_LIBRARY_PATH="$target/debug" DYLD_LIBRARY_PATH="$target/debug" \
    "$dir/dynamic"
step "C example YCSB" 120 "$target/debug/ycsb" both \
    --records 5000 --ops 5000 --threads 4 --workload a
step "C example TPC-C" 120 env TPCC_LOAD_SCALE=0.02 "$target/debug/tpcc" \
    --warehouses 1 --threads 2 --duration 5

if [ ${#failed[@]} -gt 0 ]; then
    echo "${#failed[@]} failed."
    exit 1
fi
echo "The short check has passed."
