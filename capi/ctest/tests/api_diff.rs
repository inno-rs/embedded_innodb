//! The ib_* API differential suite: `c/api_diff.c`, one C program of small
//! API scenarios, built against the ORIGINAL Embedded InnoDB 1.0.6 C
//! library and against our C ABI; every scenario runs in both, each in a
//! fresh directory, and their outputs must be identical.
//!
//! ```sh
//! git submodule update --init oracle/innodb-c/embedded_innodb
//! cargo test -p innodb-capi-ctest --features c-oracle --test api_diff
//! ```
//!
//! The program prints only what the API returns (error codes, ids, values,
//! tuple layouts), so stdout and the exit status are compared exactly;
//! stderr (engine log lines) is not. Set `INNODB_API_DIFF_OUT=<dir>` to
//! keep both outputs of every scenario there.
//!
//! Steps on which the C library crashes, hangs or has undefined behaviour
//! are wrapped in `C_UB(...)` in `c/api_diff.c` and run only with
//! `API_DIFF_UB=1`; they are listed in [`EXCLUDED`] with the reason and
//! what ours does. A scenario in [`EXPECTED_DIFF`] must differ (the list
//! only shrinks).

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use innodb_capi_ctest::refprogs;

/// Scenarios on which we knowingly differ from the C library, with why.
/// A listed scenario that matches fails its test, so that it is removed.
const EXPECTED_DIFF: &[(&str, &str)] = &[
    (
        "client_cmp",
        "ib_set_client_compare is not yet wired into the record comparison \
         (engine work in progress)",
    ),
    (
        "compressed",
        "compressed tables (page_size 1..16 KB) are not supported yet: \
         DB_UNSUPPORTED (engine work in progress)",
    ),
    (
        "drop_open",
        "dropping a table with open handles is not deferred yet: \
         DB_TABLE_NOT_FOUND on the later drop (engine work in progress)",
    ),
    (
        "idx_schema",
        "index schema columns match table columns case-insensitively; 1.0.6 \
         matches them case-sensitively (engine work in progress)",
    ),
    ("idx_upper", "as idx_schema"),
    ("idx_upper_after", "as idx_schema"),
    ("idx_upper_only", "as idx_schema"),
];

/// Behaviours of the C library that the suite does not exercise because
/// the C library crashes, hangs or has undefined behaviour there; ours is
/// documented next to the reason.
#[allow(dead_code)]
const EXCLUDED: &[(&str, &str)] = &[
    // Crashes and assertion failures of 1.0.6.
    (
        "clustered_index_create",
        "ib_index_create of a clustered index on an existing table asserts \
         (n_handles_opened == 1); ours: DB_UNSUPPORTED",
    ),
    (
        "trx",
        "ib_trx_release of an active transaction asserts; ours: rolls it \
         back and releases it (DB_SUCCESS)",
    ),
    (
        "next_unpositioned",
        "ib_cursor_next/prev on a cursor never positioned segfaults; \
         ours: DB_RECORD_NOT_FOUND",
    ),
    (
        "update_unpositioned",
        "ib_cursor_update_row on an unpositioned cursor segfaults; ours: \
         DB_RECORD_NOT_FOUND",
    ),
    (
        "moveto",
        "ib_cursor_next after an exact moveto asserts in btr0pcur; \
         ib_cursor_moveto with a row tuple asserts (TPL_KEY); ours: next \
         moves on, a row tuple is DB_DATA_MISMATCH",
    ),
    (
        "drop_open",
        "ib_table_drop of a name without '/' asserts in ddl0ddl; ours: \
         DB_TABLE_NOT_FOUND",
    ),
    (
        "lock",
        "a consistent read in a transaction rolled back by a lock wait \
         timeout asserts (trx not started); ours: reads (DB_SUCCESS)",
    ),
    ("startup_twice", "a second ib_startup asserts; ours: DB_ERROR"),
    (
        "exec_sql",
        "ib_exec_sql / ib_exec_ddl_sql assert (err == DB_SUCCESS in \
         api0sql); ours: DB_UNSUPPORTED",
    ),
    (
        "sec_update",
        "ib_cursor_update_row through a secondary index with clustered \
         access asserts (rel_pos == BTR_PCUR_ON); ours: \
         DB_RECORD_NOT_FOUND",
    ),
    (
        "index_drop, index_drop2",
        "ib_index_drop asserts in row0sel (conc_state); ours: drops the \
         index",
    ),
    (
        "cursor_truncate_nolock",
        "ib_cursor_truncate without the exclusive schema latch asserts; \
         ours: DB_SCHEMA_NOT_LOCKED",
    ),
    ("schema_lock", "ib_schema_lock_shared twice asserts; ours: DB_SUCCESS"),
    (
        "cursor_truncate, truncate",
        "ib_trx_commit after ib_cursor_truncate asserts (trx list count); \
         ours: commits",
    ),
    // Hangs.
    (
        "schema_lock, schema_lock2",
        "ib_schema_lock_exclusive twice self-deadlocks; ours: DB_SUCCESS",
    ),
    (
        "cursor_truncate, truncate",
        "ib_table_get_id under the exclusive schema latch self-deadlocks \
         (dict mutex); ours: returns the id (the scenario asks first)",
    ),
    // Undefined behaviour of 1.0.6 (memory errors).
    (
        "tuple_types, char_roundtrip",
        "ib_col_set_value of an IB_CHAR shorter than the column copies the \
         column length from the source (over-read) and pads nothing; ours \
         copies the value and pads with spaces",
    ),
    (
        "tuple_types",
        "a DATA_CLIENT / fixed binary value shorter than the column is \
         inserted as a short record (corrupt); ours zero-pads it",
    ),
    (
        "reset_attach, idx_control",
        "ib_read_tuple of a secondary-index record into a clustered row \
         tuple, or of a column past the tuple, decodes with the wrong \
         index or writes past the tuple; ours fills by column number and \
         stops at the tuple's fields",
    ),
    (
        "sec_read",
        "ib_sec_read_tuple_create gives the tuple the first n table column \
         types (n = index fields); reading a column whose number is past \
         that writes out of bounds; ours ignores such columns",
    ),
    // Not API behaviour.
    (
        "status",
        "buffer_pool_total_pages and have_atomic_builtins depend on the \
         build (C 183 / 0, ours 512 / 1)",
    ),
    (
        "names",
        "ib_table_schema_add_col with an unknown column type (7, 99) \
         succeeds and stores it as the column's mtype (undefined later); \
         ours: DB_INVALID_INPUT",
    ),
    (
        "unique_dup",
        "not excluded, but note: a unique ib_index_create over duplicate \
         rows returns DB_SUCCESS and leaves an empty index (the build error \
         is overwritten); ours does the same and logs a warning",
    ),
];

const TIMEOUT: Duration = Duration::from_secs(180);

/// Runs `exe test` in a fresh directory: stdout plus the exit status.
fn run(exe: &Path, test: &str) -> String {
    let dir = tempfile::Builder::new()
        .prefix(&format!("apidiff-{test}-"))
        .tempdir()
        .expect("temp dir");
    let out = dir.path().join("stdout");
    let mut child = Command::new(exe)
        .arg(test)
        .current_dir(dir.path())
        .env("INNODB_LOG", "off")
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break format!("{s}");
        }
        if start.elapsed() >= TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break "timed out".to_owned();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut s = String::from_utf8_lossy(&fs::read(&out).unwrap()).into_owned();
    s.push_str(&format!("[{status}]\n"));
    s
}

fn first_diff(a: &str, b: &str) -> String {
    let (al, bl): (Vec<&str>, Vec<&str>) =
        (a.lines().collect(), b.lines().collect());
    let i = al.iter().zip(&bl).take_while(|(x, y)| x == y).count();
    format!(
        "first difference at line {}:\n  C library: {}\n  ours:      {}",
        i + 1,
        al.get(i).unwrap_or(&"<end>"),
        bl.get(i).unwrap_or(&"<end>")
    )
}

fn api_diff(test: &str) {
    if cfg!(refprogs_missing) {
        panic!(
            "the oracle submodule is missing: git submodule update --init \
             oracle/innodb-c/embedded_innodb"
        );
    }
    let c_exe = Path::new(refprogs::ORACLE_API_DIFF.expect("built"));
    let ours = Path::new(env!("CARGO_BIN_EXE_apidiff"));
    let c = run(c_exe, test);
    let r = run(ours, test);
    if let Some(dir) = std::env::var_os("INNODB_API_DIFF_OUT") {
        let dir = Path::new(&dir);
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{test}.c")), &c).unwrap();
        fs::write(dir.join(format!("{test}.rs")), &r).unwrap();
    }
    assert!(c.ends_with("END\n[exit status: 0]\n"), "C run of {test}:\n{c}");
    let expected = EXPECTED_DIFF.iter().find(|(n, _)| *n == test);
    match expected {
        None => assert!(c == r, "{test}: {}", first_diff(&c, &r)),
        Some((_, why)) => assert!(
            c != r,
            "{test} now matches the C library: remove it from \
             EXPECTED_DIFF ({why})"
        ),
    }
}

/// Every scenario of `c/api_diff.c` has a test here.
#[test]
fn every_scenario_is_listed() {
    let Some(c_exe) = refprogs::ORACLE_API_DIFF else {
        return;
    };
    let o = Command::new(c_exe).output().expect("list scenarios");
    let mut listed: Vec<&str> = SCENARIOS.to_vec();
    listed.sort_unstable();
    let s = String::from_utf8(o.stdout).unwrap();
    let mut all: Vec<&str> = s.lines().collect();
    all.sort_unstable();
    assert_eq!(all, listed);
}

macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        const SCENARIOS: &[&str] = &[$(stringify!($name)),*];
        $(#[test] fn $name() { api_diff(stringify!($name)); })*
    };
}

scenarios!(
    misc,
    idx_control,
    idx_upper_only,
    client_cmp,
    idx_upper_after,
    idx_upper,
    idx_prefix,
    idx_prefix_small,
    sec_update_locked,
    schema_lock2,
    moveto2,
    lock2,
    cursor_truncate,
    cursor_truncate_nolock,
    index_drop2,
    file_format,
    file_format_antelope,
    sec_read,
    tuple_types,
    char_roundtrip,
    char_any_insert,
    gen_clust,
    idx_schema,
    unique_dup,
    clustered_index_create,
    reset_attach,
    table_create,
    compressed,
    names,
    visit,
    schema_lock,
    trx,
    savepoint_undo,
    unpositioned,
    next_unpositioned,
    update_unpositioned,
    moveto,
    moveto_sec,
    empty,
    upd_del,
    drop_open,
    drop_nolock,
    rename_open,
    ids,
    lock,
    row_lock,
    truncate,
    truncate_open,
    db,
    status,
    cfg_pre,
    cfg_post,
    startup,
    startup_twice,
    exec_sql,
    tuple_misc,
    sec_update,
    index_drop,
    blob,
    signed_order,
    cursor_no_trx,
    isolation,
);
