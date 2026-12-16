Patches applied by `oracle/innodb-oracle-sys/build.rs`, in lexical order, to a
*copy* of the `embedded_innodb` submodule in `OUT_DIR` (`patch -p1`). The
submodule itself is never modified.

Keep patches minimal: only what modern compilers or 64-bit macOS/Linux need
to build the library. Never change engine behaviour here; the point of the
oracle is to behave exactly like upstream 1.0.6.

There are currently no patches: the sources build as-is with the flags set
in `build.rs` (`-std=gnu89 -fcommon -w`, implicit-declaration and
pointer/int conversion errors downgraded) and our generated
`include/ib0config.h`.
