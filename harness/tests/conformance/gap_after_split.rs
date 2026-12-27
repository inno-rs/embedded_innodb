//! A lock on a row can become a lock on the gap before it, without a locking
//! read. If a page split makes the row the first one of its page, the end of
//! the page before inherits its lock (`lock_update_split_right`). The lock
//! stays there until its transaction ends, also if the pages are merged again.
//! Until then, no other transaction can insert a row into the gap.

use std::time::Duration;

use harness::{
    ColAttr, ColType, DbErr, IndexDef, Row, SchemaSpec, SharedEngine,
    TrxLevel, Value,
};

use crate::common::i;

const STEP: i64 = 1000;
/// The row that is locked.
const ID: i64 = 50 * STEP;

fn body(b: u8) -> Value {
    Value::Bytes(vec![b; 400])
}

fn row(id: i64) -> Row {
    vec![i(id), body(b'x')]
}

pub fn run(shared: &dyn SharedEngine) {
    if let Some(locks) = shared.lock_sys() {
        locks.set_lock_wait_timeout(Some(Duration::from_secs(3)));
    }
    let timeout = Err(DbErr::LockWaitTimeout);
    assert_eq!(insert_before(shared, "test/no_split", false), Ok(()));
    assert_eq!(insert_before(shared, "test/split", true), timeout);
}

/// Inserts a row right before one that another transaction has changed. If
/// `splits`, a third one has inserted rows there before, and is rolled back.
fn insert_before(
    shared: &dyn SharedEngine,
    t: &str,
    splits: bool,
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
    if splits {
        filler.begin(TrxLevel::RepeatableRead).unwrap();
        for n in 1..100 {
            filler.insert(t, &row(ID - STEP + n)).unwrap();
        }
        filler.rollback().unwrap();
    }
    last.begin(TrxLevel::RepeatableRead).unwrap();
    let r = last.insert(t, &row(ID - 1));
    last.rollback().unwrap();
    owner.rollback().unwrap();
    r
}
