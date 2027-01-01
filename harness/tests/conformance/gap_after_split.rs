//! A lock on a row can become a lock on a gap, without a locking read. If a
//! page split makes the row the first one of its page, the end of the page
//! before inherits its lock (`lock_update_split_right`). The lock stays there
//! until its transaction ends. Until then, no other transaction can insert a
//! row at the end of that page.
//!
//! The split locks nothing between the start of the new page and the row. If
//! the pages are merged again, the row itself inherits the lock, and it covers
//! that part too. 1.0.6 merges pages until one is full. We leave an eighth of a
//! page free, so there the two differ: an insert that waits in 1.0.6 can go on.

use std::time::Duration;

use harness::{
    ColAttr, ColType, DbErr, IndexDef, Row, SchemaSpec, SharedEngine,
    TrxLevel, Value,
    formats::{PREFIX, TRUNCATED},
};
use innodb::btr::btr0btr::MERGES_FILL_PAGES;

use crate::common::i;

const STEP: i64 = 1000;
/// The row that is locked.
const ID: i64 = 50 * STEP;
/// The row before it.
const BEFORE: i64 = ID - STEP;

/// A transaction that inserts rows right before the locked one.
#[derive(PartialEq)]
enum Filler {
    No,
    Active,
    RolledBack,
}

fn body(b: u8) -> Value {
    Value::Bytes(vec![b; 400])
}

fn row(id: i64) -> Row {
    vec![i(id), body(b'x')]
}

pub fn run(shared: &dyn SharedEngine) {
    check(shared, "c", Err(DbErr::LockWaitTimeout));
}

/// With the merges of 1.0.6, and with ours.
pub fn run_on_innodb(shared: &dyn SharedEngine) {
    MERGES_FILL_PAGES.set(true);
    run(shared);
    MERGES_FILL_PAGES.set(false);
    // Pages with prefixes have a rule of their own, which merges them here.
    let merged = PREFIX.is_current() || TRUNCATED.is_current();
    let end = if merged { Err(DbErr::LockWaitTimeout) } else { Ok(()) };
    check(shared, "ours", end);
}

/// `end`: what an insert at the end of the gap gives after the rollback.
fn check(shared: &dyn SharedEngine, rule: &str, end: Result<(), DbErr>) {
    if let Some(locks) = shared.lock_sys() {
        locks.set_lock_wait_timeout(Some(Duration::from_secs(3)));
    }
    let insert = |t: &str, id, filler| {
        insert_before(shared, &format!("test/{rule}_{t}"), id, filler)
    };
    assert_eq!(insert("no_split", ID - 1, Filler::No), Ok(()));
    assert_eq!(insert("split", ID - 1, Filler::Active), Ok(()));
    let timeout = Err(DbErr::LockWaitTimeout);
    assert_eq!(insert("start", BEFORE + 1, Filler::RolledBack), timeout);
    assert_eq!(insert("end", ID - 1, Filler::RolledBack), end);
}

/// Inserts the row `id` before one that another transaction has changed.
fn insert_before(
    shared: &dyn SharedEngine,
    t: &str,
    id: i64,
    with: Filler,
) -> Result<(), DbErr> {
    let [mut owner, mut filler, mut last] = [(); 3].map(|_| shared.connect());
    let spec = SchemaSpec::new(t)
        .col("id", ColType::Int, ColAttr::NONE, 4)
        .col("body", ColType::Varbinary, ColAttr::NONE, 400)
        .index(IndexDef::primary(&["id"]));
    owner.define_table(&spec).unwrap();
    owner.begin(TrxLevel::RepeatableRead).unwrap();
    for n in 1..100 {
        owner.insert(t, &row(n * STEP)).unwrap();
    }
    owner.commit().unwrap();

    owner.begin(TrxLevel::RepeatableRead).unwrap();
    // The second change gives the transaction a lock in the lock table.
    owner.update(t, &vec![i(ID)], &vec![i(ID), body(b'y')]).unwrap();
    owner.update(t, &vec![i(ID)], &vec![i(ID), body(b'z')]).unwrap();
    if with != Filler::No {
        filler.begin(TrxLevel::RepeatableRead).unwrap();
        for n in 1..100 {
            filler.insert(t, &row(BEFORE + n)).unwrap();
        }
    }
    if with == Filler::RolledBack {
        filler.rollback().unwrap();
    }
    last.begin(TrxLevel::RepeatableRead).unwrap();
    let r = last.insert(t, &row(id));
    last.rollback().unwrap();
    if with == Filler::Active {
        filler.rollback().unwrap();
    }
    owner.rollback().unwrap();
    r
}
