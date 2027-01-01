#!/usr/bin/env bash
# Builds the fastest C library: the compiler learns from a run of YCSB and
# TPC-C which code runs often (profile-guided optimisation). More in
# "The fastest build" of book/reference/api/c-abi.md. Needs a C compiler and
# `rustup component add llvm-tools`, on Linux.
#
#   capi/build-with-profile.sh [FOLDER]      (the folder: target/profile)
set -euo pipefail

mkdir -p "${1:-target/profile}"
out=$(cd "${1:-target/profile}" && pwd)
cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
merge=$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata
if [ ! -x "$merge" ]; then
    echo "llvm-profdata is missing. Install it with: rustup component add llvm-tools" >&2
    exit 1
fi

# With `--target`, the flags aren't for the build scripts.
build() {
    RUSTFLAGS="$1" cargo build -p innodb-capi --profile release-lto \
        --target "$host" --target-dir "$out/$2"
}

echo "1. A library that counts what it does"
build -Cprofile-generate count
counting=$out/count/$host/release-lto

# The drivers of `innodb-capi-ctest` don't fit here: they turn on code for
# tests, and the compiler ignores the counts of a function that differs.
run=$(mktemp -d "$out/run-XXXXXX")
trap 'rm -rf "$run"' EXIT
export LLVM_PROFILE_FILE=$run/%p.profraw INNODB_LOG=off
export WL_FLUSH_LOG_AT_COMMIT=0 WL_BUFFER_POOL_MB=512
drive() {
    local name=$1 data
    shift
    data=$(mktemp -d "$run/data-XXXXXX")
    "$run/$name" "$data/" "$@"
    rm -rf "$data"
}
for name in ycsb tpcc; do
    cc -O2 -Icapi/include -o "$run/$name" capi/ctest/c/$name.c -x c - -x none \
        "$counting/libinnodb.so" -Wl,-rpath,"$counting" -lm -lpthread <<EOF
int ${name}_run(const char *, int, char **);
int main(int n, char **args) { return ${name}_run(args[1], n - 1, args + 1); }
EOF
done

echo "2. Typical work: inserts, updates, deletes, reads and scans"
for workload in a d e f; do
    drive ycsb both --workload $workload --threads 1 \
        --fields 2 --fieldlen 50 --records 100000 --ops 200000
done
drive tpcc both --threads 1 --txns 20000
"$merge" merge -o "$out/engine.profdata" "$run"/*.profraw

echo "3. The library that knows what is done often"
build "-Cprofile-use=$out/engine.profdata" use
echo "Built: $out/use/$host/release-lto/libinnodb.a and libinnodb.so"
