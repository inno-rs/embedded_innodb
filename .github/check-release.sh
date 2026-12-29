#!/usr/bin/env bash
# Checks that a release build has nothing of the simulation tests: the names of
# their events, planted bugs and hooks are not in the library, and Turmoil is
# not among its dependencies. Run it from the root of the repository, on Linux.
set -euo pipefail

names=$(
    # The events: the structs above the part about recording.
    sed '/^\/\/ Recording/,$d' src/tests/test0event.rs |
        sed -n 's/^pub(crate) struct \([A-Za-z]*\).*/\1/p'
    # The planted bugs.
    sed -n '/^pub enum Plant/,/^}/s/^    \([A-Z][A-Za-z]*\),$/\1/p' \
        src/tests/test0rules.rs
    # (The names of the test modules themselves are there: the compiler notes
    # which modules it has left out. It also notes functions and imports that
    # stand directly in a module. So `block_thread_on` isn't here.)
    echo turmoil on_suspend n_suspended
    echo between_steps says_missing latch_blocking
)

# The path of the last file in the messages of Cargo that ends in $1.
built() {
    grep -o "\"/[^\"]*$1\"" | tail -n 1 | tr -d '"'
}
# Only this package: `harness` turns on the feature `test-hooks`.
library=$(cargo build --release -p inno-rs --message-format json |
    built 'libinnodb[^/"]*\.rlib')
tests=$(cargo test -p inno-rs --lib --no-run --message-format json |
    built '/innodb-[0-9a-f]*')

failed=0
for name in $names; do
    if grep -aq "$name" "$library"; then
        echo "$name is in the release library $library"
        failed=1
    fi
    # Or the search would find nothing anywhere.
    if ! grep -aq "$name" "$tests"; then
        echo "$name is not even in the tests $tests"
        failed=1
    fi
done
if cargo tree -p inno-rs -e normal,build --target all --prefix none |
    grep -i turmoil; then
    echo "is a dependency of the release build"
    failed=1
fi
[ "$failed" = 0 ] && echo "The release library has none of:" $names
exit "$failed"
