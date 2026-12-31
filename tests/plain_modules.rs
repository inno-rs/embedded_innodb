//! The modules that `docs/design/synchronous-core.md` calls plain don't wait.
//! Only the functions in [`WAIT`] may have `async`, `.await` or a `Future` in
//! them, and each entry there says why. Of all other modules, only those of the
//! outer layer ([`OUTER`]) wait.

use std::{collections::BTreeSet, fs, path::Path};

/// Directories, and single modules of those that also have loops.
const PLAIN: &[&str] = &[
    "btr",
    "data",
    "fsp",
    "fut",
    "ibuf/ibuf0bitmap.rs",
    "ibuf/ibuf0rec.rs",
    "mach",
    "mtr/mtr0latch.rs",
    "mtr/mtr0mtr.rs",
    "mtr/mtr0stop.rs",
    "page",
    "rem",
    "row/row0ext.rs",
    "row/row0key.rs",
    "row/row0lock.rs",
    "row/row0row.rs",
    "row/row0upd.rs",
    "row/row0vers.rs",
    "trx/trx0rec.rs",
    "trx/trx0undo.rs",
];

/// A module, its functions that wait, and why they may.
const WAIT: &[(&str, &[&str], &str)] = &[
    ("btr/btr0blink.rs", &["btr_blink_finish_all"], "a loop around a step"),
    (
        "btr/btr0btr.rs",
        &[
            "btr_block_get",
            "btr_root_block_get",
            "btr_get_size",
            "btr_validate_index",
            "btr_validate_level",
            "btr_print_index",
        ],
        "the check of a whole tree, its size and its output",
    ),
    (
        "btr/btr0io.rs",
        &["lock_index", "commit_to_savepoint"],
        "`BtrIo` for the callers that wait",
    ),
    (
        "btr/btr0io.rs",
        &["latch_page", "page", "page_mut", "commit"],
        "`FilePages` in memory",
    ),
    ("btr/btr0merge.rs", &["btr_merge_in_steps"], "a loop around a step"),
    (
        "fsp/fsp0ahead.rs",
        &["latch_page", "page", "page_mut", "commit"],
        "`FilePages` of the dry run",
    ),
    (
        "fsp/fsp0io.rs",
        &["latch_page", "page", "page_mut", "commit"],
        "`FilePages` in memory",
    ),
    ("fsp/fsp0io.rs", &["grow"], "a file grows between two tries"),
    (
        "fut/fut0fut.rs",
        &[
            "latch_page",
            "page",
            "page_mut",
            "commit",
            "commit_after",
            "wait_for",
        ],
        "`FilePages` for the callers that wait",
    ),
    (
        "fut/fut0fut.rs",
        &["waiting", "try_until_done"],
        "the loop around a step in an async caller",
    ),
    ("mtr/mtr0latch.rs", &["lock", "wait"], "the wait between two steps"),
    (
        "mtr/mtr0mtr.rs",
        &["log_room", "write_if_overfull", "flush_to_end", "commit_write"],
        "the log, between two steps",
    ),
    (
        "mtr/mtr0mtr.rs",
        &[
            "reserve_room",
            "wait_for",
            "get_s",
            "get_x",
            "lock_index",
            "commit",
            "commit_to_savepoint",
        ],
        "a mini-transaction of a caller that waits",
    ),
    (
        "mtr/mtr0stop.rs",
        &["wait_for_stop", "wait_keeping"],
        "the wait between two steps",
    ),
];

/// The outer layer: directories, and single modules of those that also have
/// steps.
const OUTER: &[&str] = &[
    "api",
    "buf",
    "dict",
    "fil",
    "ibuf/ibuf0ibuf.rs",
    "ibuf/ibuf0merge.rs",
    "ibuf/mod.rs",
    "lock/lock0lock.rs",
    "log",
    "mtr/mtr0env.rs",
    "os",
    "read/read0read.rs",
    "row/row0env.rs",
    "row/row0ins.rs",
    "row/row0purge.rs",
    "row/row0rea.rs",
    "row/row0sel.rs",
    "row/row0test.rs",
    "row/row0undo.rs",
    "row/row0updn.rs",
    "srv",
    "tests",
    "trx/trx0finish.rs",
    "trx/trx0purge.rs",
    "trx/trx0roll.rs",
    "trx/trx0rseg.rs",
    "trx/trx0sys.rs",
    "trx/trx0trx.rs",
    "ut/ut0ut.rs",
];

/// The lines of `source` without comments and without what exists only in
/// tests.
fn code(source: &str) -> Vec<&str> {
    let mut lines = source.lines();
    let mut found = Vec::new();
    let mut is_test = false;
    while let Some(line) = lines.next() {
        let text = line.trim_start();
        if text.starts_with("//") {
            continue;
        }
        if text.starts_with("#[") {
            is_test |= text.starts_with("#[cfg(") && {
                text.contains("test") && !text.contains("not(test")
            };
            continue;
        }
        if !std::mem::take(&mut is_test) {
            found.push(line.split("//").next().unwrap());
        } else if !text.ends_with([';', ',']) {
            // To the end of the item or block, which has the same indentation.
            let end = format!("{}}}", &line[..line.len() - text.len()]);
            lines.find(|l| l.trim_end_matches([',', ';', ')']) == end);
        }
    }
    found
}

/// The functions of `source` that wait.
fn waiting_functions(source: &str) -> BTreeSet<&str> {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    let mut name = "";
    let mut found = BTreeSet::new();
    for line in code(source) {
        if let Some((_, rest)) = line.split_once("fn ") {
            name = rest.split(|c| !is_name(c)).next().unwrap();
        }
        let mut words = line.split(|c| !is_name(c));
        // Before the first function there are only imports.
        if !name.is_empty()
            && words.any(|w| {
                matches!(w, "async" | "await" | "Future" | "BoxFuture")
            })
        {
            found.insert(name);
        }
    }
    found
}

/// The modules at `path` below `src`, without those of tests.
fn modules(src: &Path, path: &str) -> Vec<String> {
    if path.ends_with(".rs") {
        return vec![path.to_owned()];
    }
    let mut all: Vec<_> = fs::read_dir(src.join(path))
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .filter(|f| f.ends_with(".rs"))
        .filter(|f| !f.ends_with("_tests.rs") && !f.ends_with("_test.rs"))
        .map(|f| format!("{path}/{f}"))
        .collect();
    all.sort();
    all
}

#[test]
fn plain_modules_do_not_wait() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut wrong = Vec::new();
    let mut known: BTreeSet<_> = WAIT.iter().map(|w| w.0).collect();
    for module in PLAIN.iter().flat_map(|path| modules(&src, path)) {
        known.remove(module.as_str());
        let source = fs::read_to_string(src.join(&module)).unwrap();
        let waits = waiting_functions(&source);
        let of_module = WAIT.iter().filter(|w| w.0 == module);
        let may: BTreeSet<_> = of_module.flat_map(|w| w.1).copied().collect();
        for name in waits.difference(&may) {
            wrong.push(format!("{module}: `{name}` waits"));
        }
        for name in may.difference(&waits) {
            wrong.push(format!("{module}: `{name}` is plain: strike it out"));
        }
    }
    wrong.extend(known.iter().map(|m| format!("{m} is not a plain module")));
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A new module is a plain one, until it is entered in [`OUTER`].
#[test]
fn only_the_outer_layer_waits() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let is_in = |module: &str, paths: &[&str]| {
        let dir = module.split('/').next().unwrap();
        paths.iter().any(|p| *p == module || *p == dir)
    };
    let mut wrong = Vec::new();
    let mut unknown: BTreeSet<_> =
        OUTER.iter().filter(|p| p.ends_with(".rs")).copied().collect();
    let paths = fs::read_dir(&src).unwrap().map(|f| f.unwrap());
    let dirs = paths.filter(|f| f.file_type().unwrap().is_dir());
    for dir in dirs.map(|f| f.file_name().into_string().unwrap()) {
        for module in modules(&src, &dir) {
            let source = fs::read_to_string(src.join(&module)).unwrap();
            let waits = waiting_functions(&source);
            unknown.remove(module.as_str());
            if !is_in(&module, OUTER) {
                // `plain_modules_do_not_wait` checks the others.
                if !waits.is_empty() && !is_in(&module, PLAIN) {
                    wrong.push(format!("{module} waits: {waits:?}"));
                }
            } else if is_in(&module, PLAIN) {
                wrong.push(format!("{module} is in both lists"));
            } else if OUTER.contains(&module.as_str()) && waits.is_empty() {
                wrong.push(format!("{module} is plain: strike it out"));
            }
        }
    }
    wrong.extend(unknown.iter().map(|m| format!("{m} doesn't exist")));
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Output for debugging that was forgotten often names a file of one machine.
#[test]
fn no_module_names_a_local_file() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut wrong = Vec::new();
    let paths = fs::read_dir(&src).unwrap().map(|f| f.unwrap());
    let dirs = paths.filter(|f| f.file_type().unwrap().is_dir());
    for dir in dirs.map(|f| f.file_name().into_string().unwrap()) {
        for module in modules(&src, &dir) {
            let source = fs::read_to_string(src.join(&module)).unwrap();
            for line in code(&source) {
                if line.contains("\"/mnt/") || line.contains("\"/home/") {
                    wrong.push(format!("{module}: {}", line.trim()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The search finds each way to wait, and nothing in comments and tests.
#[test]
fn waiting_functions_are_found() {
    let source = "
use std::future::Future;
fn plain() {
    // async and .await
    let await_nothing = 1; // .await
    #[cfg(test)]
    if a() {
        b().await;
    }
}
pub(crate) async fn an_async_one() {}
fn a_block() {
    let f = async move {};
}
fn a_type(
    a: u8,
) -> impl Future<Output = ()> {
}
impl A {
    fn awaits(&self) {
        a().await
    }

    #[cfg(all(test, innodb_shuttle))]
    async fn only_in_tests(&self) {
        a().await
    }

    fn plain_again(&self) {}
}
#[cfg(any(test, feature = \"test-hooks\"))]
impl A {
    async fn also_in_tests(&self) {}
}
#[cfg(not(test))]
async fn not_in_tests() {}
#[cfg(all(test, not(innodb_shuttle)))]
mod tests {
    async fn one_of_the_module() {}
}
";
    let names =
        ["a_block", "a_type", "an_async_one", "awaits", "not_in_tests"];
    assert_eq!(waiting_functions(source), BTreeSet::from(names));
}
