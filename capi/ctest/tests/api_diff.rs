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
//! tuple layouts), so stdout and the exit status are compared, except for
//! the bytes that [`comparable`] leaves out; stderr (engine log lines) is
//! not. Set `INNODB_API_DIFF_OUT=<dir>` to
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
        "compressed",
        "compressed tables (page_size 1..16 KB) are not supported yet: \
         DB_UNSUPPORTED (engine work in progress)",
    ),
    (
        "drop_open",
        "a table that a cursor has open can be found until the cursor is \
         closed, and is dropped only then; ours: it is gone at the commit of \
         the DROP, and the open cursor can still read it",
    ),
    (
        "truncate_next",
        "ib_cursor_next from a position of before a TRUNCATE gives \
         DB_END_OF_INDEX, or reads on in freed pages if the table is in the \
         system tablespace; ours: DB_RECORD_NOT_FOUND",
    ),
    (
        "scan_end",
        "ib_cursor_next after a search with IB_EXACT_MATCH that takes no \
         locks and finds one row skips the row after it; ours: goes to it",
    ),
    (
        "read_undone",
        "ib_cursor_read_row of a row whose insert the transaction has rolled \
         back returns the long value of the row that has got its pages; ours: \
         DB_RECORD_NOT_FOUND",
    ),
    (
        "read_undone_dirty",
        "the same with READ UNCOMMITTED, when another transaction has rolled \
         its insert back",
    ),
];

/// Scenarios that differ on purpose in one line, and agree in all others:
/// the name, the call, its result with the C library and with ours, and why.
const ONE_LINE_DIFFERS: &[(&str, &str, &str, &str, &str)] = &[
    (
        "delete_found",
        "delete after exact",
        "1500 Record not found",
        "10 Success",
        "an exact search without a lock stores no position, so the C library \
         doesn't find the row that the cursor has just read; ours locks and \
         deletes it",
    ),
    (
        "delete_found_sec",
        "delete via sec",
        "1500 Record not found",
        "10 Success",
        "the same for a row that was read through a secondary index",
    ),
    (
        "delete_twice",
        "delete again",
        "10 Success",
        "1500 Record not found",
        "the C library doesn't notice that the transaction itself has \
         deleted the row; ours: a deleted row isn't found",
    ),
    (
        "update_deleted",
        "update deleted row",
        "10 Success",
        "1500 Record not found",
        "the same for an update, which would bring the row back without its \
         index entries",
    ),
];

/// Behaviours of the C library that the suite does not exercise because
/// the C library crashes, hangs or has undefined behaviour there; ours is
/// documented next to the reason.
#[allow(dead_code)]
const EXCLUDED: &[(&str, &str)] = &[
    // Crashes and assertion failures of 1.0.6.
    (
        "scan_end",
        "ib_cursor_next after a search with IB_EXACT_MATCH that takes no \
         locks and finds several rows aborts; ours: goes to the next row",
    ),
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

/// `out` without the bytes in which the engines differ on purpose, or in
/// which the C library is undefined.
fn comparable(test: &str, out: &str) -> String {
    out.lines().map(|l| comparable_line(test, l) + "\n").collect()
}

fn comparable_line(test: &str, line: &str) -> String {
    let Some((column, val)) = line.split_once(" val=") else {
        return line.to_owned();
    };
    // DB_ROLL_PTR: the insert flag with the number of the rollback segment,
    // the undo page, and the offset on it. 1.0.6 has one rollback segment,
    // and we have 64, so the segment and the page differ.
    if column.contains(" type=8 len=7 ") && val.len() == 14 {
        let insert = u8::from_str_radix(&val[..2], 16).unwrap() >> 7;
        return format!("{column} insert={insert} offset={}", &val[10..]);
    }
    // The scenario sets 3 of the 6 bytes. The C library stores a record
    // that is too short, and reads whatever comes after it. We store zeros.
    if test == "char_any_insert" && column.contains("col2 type=13 len=6 ") {
        return format!("{column} val={}", val.get(..6).unwrap_or(val));
    }
    line.to_owned()
}

/// Only the parts of a line that must differ are left out.
#[test]
fn roll_pointers_keep_flag_and_offset() {
    let line = |val| format!("  col5 type=8 len=7 attr=1 val={val}");
    let masked = |val| comparable_line("ids", &line(val));
    assert_eq!(masked("800000002d0084"), masked("83000000f30084"));
    assert_ne!(masked("800000002d0084"), masked("03000000f30084"));
    assert_ne!(masked("800000002d0084"), masked("83000000f30085"));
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
    let (c, r) = (comparable(test, &c), comparable(test, &r));
    let one = ONE_LINE_DIFFERS.iter().find(|(n, ..)| *n == test);
    if let Some((_, call, in_c, in_ours, why)) = one {
        let line = |result| format!("{call:<48} = {result}\n");
        let (in_c, in_ours) = (line(in_c), line(in_ours));
        assert_eq!(c.matches(&in_c).count(), 1, "C library ({why}):\n{c}");
        let r_as_c = r.replace(&in_ours, &in_c);
        assert_ne!(r, r_as_c, "ours ({why}):\n{r}");
        assert!(c == r_as_c, "{test}: {}", first_diff(&c, &r_as_c));
        return;
    }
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
    idx_after_open,
    idx_upper_only,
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
    truncate_cursor,
    truncate_next,
    truncate_tuples,
    truncate_others,
    truncate_locked,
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
    scan_end,
    delete_found,
    delete_found_sec,
    delete_twice,
    update_deleted,
    read_undone,
    read_undone_dirty,
);
