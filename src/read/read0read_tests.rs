//! Tests of read views and version building.

#[cfg(test)]
pub(crate) mod tests {
    #[allow(unused_imports)]
    use crate::fut::fut0fut::FilePages;
    use crate::mtr::mtr0stop::failure;
    use std::sync::Arc;

    use pretty_assertions::assert_eq;

    use crate::{
        fsp::{fsp0io::MemSpaces, fsp0sys::create_system_tablespace},
        fut::fut0fut::waiting,
        innodb::innodb0types::DbErr,
        lock::{lock0lock::LockSys, lock0trx::IsolationLevel},
        read::{
            read0read::{ReadView, ReadViewType},
            row0vers::{
                VersionBuilder, prev_version_build,
                row_vers_build_for_consistent_read,
            },
        },
        trx::{
            trx0rec::{
                ModifyOp, ModifyRec, NoExtern, RollPtr,
                UPD_NODE_NO_ORD_CHANGE, UndoField, UndoRec,
            },
            trx0sys::TrxSys,
            trx0trx::Trx,
        },
    };

    async fn sys() -> TrxSys {
        let mut io = MemSpaces::new();
        io.create_space(0, 640);
        waiting(&mut io, |io| create_system_tablespace(io, 640))
            .await
            .unwrap();
        TrxSys::open(io.into(), LockSys::new()).await.unwrap().0
    }

    fn view(up: u64, low: u64, ids: &[u64], creator: u64) -> ReadView {
        ReadView {
            view_type: ReadViewType::Normal,
            undo_no: 0,
            low_limit_no: low,
            low_limit_id: low,
            up_limit_id: up,
            trx_ids: ids.to_vec(),
            creator_trx_id: creator,
        }
    }

    #[tokio::test]
    async fn sees_trx_id_matrix() {
        // Active at open: 12, 15 (descending); creator 13; next id 20.
        let v = view(12, 20, &[15, 12], 13);
        let expect = [
            (0, true),
            (11, true),
            (12, false),
            (13, true), // the creator's own changes (not in the list)
            (14, true),
            (15, false),
            (16, true),
            (19, true),
            (20, false),
            (21, false),
            (u64::MAX, false),
        ];
        for (id, sees) in expect {
            assert_eq!(v.sees_trx_id(id), sees, "trx id {id}");
            assert_eq!(v.changes_visible(id), sees, "trx id {id}");
        }
        // No active transactions.
        let v = view(20, 20, &[], 0);
        assert!(v.sees_trx_id(19) && !v.sees_trx_id(20));
        // Secondary index pages: visible when all changes predate up_limit.
        let v = view(12, 20, &[15, 12], 13);
        assert!(v.sec_rec_visible(11));
        assert!(!v.sec_rec_visible(12));
    }

    proptest::proptest! {
        /// sees_trx_id agrees with the definition: committed before the
        /// view opened, i.e. below low_limit_id and not active then.
        #[test]
        fn sees_trx_id_matches_model(
            active in proptest::collection::btree_set(0u64..200, 0..20),
            low in 0u64..220,
            probe in proptest::collection::vec(0u64..240, 1..40),
        ) {
            let ids: Vec<u64> = active.iter().copied().filter(|&i| i < low).rev().collect();
            let v = view(ids.last().copied().unwrap_or(low), low, &ids, 0);
            for p in probe {
                proptest::prop_assert_eq!(v.sees_trx_id(p), p < low && !ids.contains(&p));
            }
        }
    }

    #[tokio::test]
    async fn open_now_snapshots_the_trx_list() {
        let sys = sys().await;
        let t1 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let t2 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let t3 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        t2.commit().await.unwrap();
        let v = t3.assign_read_view().unwrap();
        // The same view on every call.
        assert!(Arc::ptr_eq(&v, &t3.assign_read_view().unwrap()));
        assert_eq!(v.trx_ids, vec![t1.id()]);
        assert_eq!(v.creator_trx_id, t3.id());
        assert_eq!(v.up_limit_id, t1.id());
        assert_eq!(v.low_limit_id, sys.max_trx_id());
        assert_eq!(v.low_limit_no, sys.max_trx_id());
        let t4 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // Matrix over the four transactions.
        assert!(!v.changes_visible(t1.id())); // active at open
        assert!(v.changes_visible(t2.id())); // committed before open
        assert!(v.changes_visible(t3.id())); // own
        assert!(!v.changes_visible(t4.id())); // started after open
        t1.commit().await.unwrap();
        // Committing later does not change the snapshot.
        assert!(!v.changes_visible(t1.id()));
        assert_eq!(sys.n_read_views(), 1);
        t3.commit().await.unwrap();
        assert_eq!(sys.n_read_views(), 0);
        assert!(t3.read_view().is_none());
        t4.commit().await.unwrap();
    }

    /// A transaction that only reads doesn't change the transaction system.
    /// With its first other statement it gets an id, which its view learns.
    #[tokio::test]
    async fn a_reader_has_no_id() {
        let sys = sys().await;
        let max = sys.max_trx_id();
        let reader = sys.trx_allocate();
        reader.start_to_read().unwrap();
        let old = reader.assign_read_view().unwrap();
        reader.commit().await.unwrap();
        assert_eq!((reader.id(), sys.max_trx_id()), (0, max));
        let t = sys.trx_allocate();
        t.start_to_read().unwrap();
        t.assign_read_view().unwrap();
        assert!(sys.trx_list().is_empty());
        let other = sys.trx_begin(IsolationLevel::RepeatableRead).await;
        let other = other.unwrap();
        t.start_if_not_started().await.unwrap();
        t.start_if_not_started().await.unwrap();
        assert_eq!((t.id(), sys.max_trx_id()), (max + 1, max + 2));
        assert_eq!(sys.trx_list().len(), 2);
        let v = t.assign_read_view().unwrap();
        assert!(v.changes_visible(t.id()));
        assert!(!v.changes_visible(other.id()));
        assert!(!old.changes_visible(t.id()));
        let p = sys.purge_view_open();
        assert!(!p.sees_trx_id(t.id()));
        t.commit().await.unwrap();
        other.commit().await.unwrap();
    }

    /// A transaction that has an id opens a view, and others copy it. They
    /// don't see its changes, nor does it see theirs.
    #[tokio::test]
    async fn a_copied_view_does_not_see_its_first_creator() {
        let sys = sys().await;
        let level = IsolationLevel::RepeatableRead;
        let a = sys.trx_begin(level).await.unwrap();
        let b = sys.trx_begin(level).await.unwrap();
        let va = a.assign_read_view().unwrap();
        let vb = b.assign_read_view().unwrap();
        let v = sys.read_view_open_now(0);
        let sees = |v: &ReadView| {
            (v.changes_visible(a.id()), v.changes_visible(b.id()))
        };
        assert_eq!(
            (sees(&va), sees(&vb), sees(&v)),
            ((true, false), (false, true), (false, false))
        );
        assert!(!v.sec_rec_visible(a.id()) && !vb.sec_rec_visible(a.id()));
        a.commit().await.unwrap();
        assert_eq!(sees(&sys.read_view_open_now(0)), (true, false));
        b.commit().await.unwrap();
    }

    #[tokio::test]
    async fn low_limit_no_covers_committing_trx() {
        let sys = sys().await;
        let t = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // Simulate a transaction in the middle of its commit: it has a
        // number but is still listed as active.
        sys.state().trx_list.get_mut(&t.id()).unwrap().no = 3;
        let v = sys.read_view_open_now(0);
        assert_eq!(v.low_limit_no, 3);
        drop(v);
        t.commit().await.unwrap();
    }

    #[tokio::test]
    async fn read_committed_view_is_reopened() {
        let sys = sys().await;
        let w = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let r = sys.trx_begin(IsolationLevel::ReadCommitted).await.unwrap();
        let v1 = r.assign_read_view().unwrap();
        assert!(!v1.changes_visible(w.id()));
        w.commit().await.unwrap();
        r.close_read_view_for_read_committed();
        assert_eq!(sys.n_read_views(), 0);
        let v2 = r.assign_read_view().unwrap();
        assert!(v2.changes_visible(w.id()));
        r.commit().await.unwrap();
        // Not active: no view.
        assert_eq!(r.assign_read_view(), Err(DbErr::Error));
    }

    #[tokio::test]
    async fn purge_view_with_views_in_age_order() {
        let sys = sys().await;
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let b = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let c = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // b's view: a and c active.
        let vb = b.assign_read_view().unwrap();
        assert_eq!(vb.trx_ids, vec![c.id(), a.id()]);
        let d = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let _vd = d.assign_read_view().unwrap();
        // The purge view sees what the oldest (b's) sees, without b itself.
        let p = sys.purge_view_open();
        assert_eq!(p.trx_ids, vec![c.id(), b.id(), a.id()]);
        assert_eq!(p.creator_trx_id, 0);
        assert_eq!(p.low_limit_id, vb.low_limit_id);
        assert_eq!(p.up_limit_id, a.id());
        assert!(!p.sees_trx_id(b.id()));
        assert!(!p.sees_trx_id(d.id()));
        drop(p);
        for t in [a, b, c, d] {
            t.commit().await.unwrap();
        }
        // No view open: a fresh one.
        let p = sys.purge_view_open();
        assert!(p.trx_ids.is_empty());
        assert_eq!(p.up_limit_id, sys.max_trx_id());
        // A view whose creator is the largest id goes first.
        drop(p);
        let e = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let f = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let _ve = f.assign_read_view().unwrap();
        let p = sys.purge_view_open();
        assert_eq!(p.trx_ids, vec![f.id(), e.id()]);
        drop(p);
        e.commit().await.unwrap();
        f.commit().await.unwrap();
    }

    /// A view that sees less may be opened after one that sees more (a
    /// read as of a past LSN): purge must respect both.
    #[tokio::test]
    async fn purge_view_with_views_out_of_age_order() {
        let sys = sys().await;
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let b = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        // Before b started, with c still to come.
        let past = view(a.id(), b.id(), &[a.id()], 0);
        a.commit().await.unwrap();
        b.commit().await.unwrap();
        let c = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let _vc = c.assign_read_view().unwrap();
        let _past = sys.register_view(&sys.state(), past.clone());
        let p = sys.purge_view_open();
        assert!(Arc::ptr_eq(&p, sys.state().purge_view.as_ref().unwrap()));
        for id in 0..sys.max_trx_id() + 2 {
            assert_eq!(p.sees_trx_id(id), past.sees_trx_id(id), "{id}");
        }
        assert_eq!(p.low_limit_no, past.low_limit_no);
        // Neither view contains the other.
        let other = view(1, c.id() + 5, &[b.id(), 1], 0);
        let _other = sys.register_view(&sys.state(), other);
        let p = sys.purge_view_open();
        assert_eq!(p.trx_ids, vec![a.id(), 1]);
        assert_eq!((p.up_limit_id, p.low_limit_id), (1, b.id()));
        c.commit().await.unwrap();
    }

    /// A transaction gets into the commit log when it leaves the list. So a
    /// view as of its LSN, an ordinary view and purge agree about it.
    #[tokio::test]
    async fn views_agree_about_a_commit() {
        let sys = sys().await;
        let a = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        assert!(!sys.purge_view_open().sees_trx_id(a.id()));
        assert_eq!(sys.state().history_floor, 0);
        a.leave_list(&sys, a.id() + 1, Some(100));
        assert!(sys.trx_list().is_empty());
        let (_, before) = sys.history_hold(99);
        assert!(!before.sees_trx_id(a.id()));
        assert!(!sys.purge_view_open().sees_trx_id(a.id()));
        assert_eq!(sys.state().history_floor, 0);
        drop(before);
        let (_, past) = sys.history_hold(100);
        assert!(past.sees_trx_id(a.id()));
        assert!(sys.read_view_open_now(0).sees_trx_id(a.id()));
        assert!(sys.purge_view_open().sees_trx_id(a.id()));
        assert_eq!(sys.state().history_floor, 100);
    }

    // -------------------------------------------------------------------
    // Version building with synthetic records.

    /// A synthetic clustered index record: key, DB_TRX_ID, DB_ROLL_PTR,
    /// value.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Row {
        pub(crate) key: Vec<u8>,
        pub(crate) trx_id: u64,
        pub(crate) roll_ptr: u64,
        pub(crate) val: Vec<u8>,
        pub(crate) deleted: bool,
    }

    pub(crate) struct Rows;

    impl VersionBuilder for Rows {
        type Rec = Row;
        fn table_id(&self) -> u64 {
            42
        }
        fn n_unique(&self) -> usize {
            1
        }
        fn trx_id(&self, r: &Row) -> u64 {
            r.trx_id
        }
        fn roll_ptr(&self, r: &Row) -> u64 {
            r.roll_ptr
        }
        fn apply_undo(
            &mut self,
            r: &Row,
            u: &UndoRec<'_>,
        ) -> Result<Row, DbErr> {
            assert_eq!(u.row_ref[0].data, Some(&r.key[..]));
            let mut p = r.clone();
            for (pos, f) in &u.update {
                assert_eq!(*pos, 3);
                p.val = f.data.unwrap().to_vec();
            }
            p.trx_id = u.trx_id;
            p.roll_ptr = u.roll_ptr;
            p.deleted = u.info_bits & 0x20 != 0;
            Ok(p)
        }
    }

    pub(crate) async fn insert(t: &Trx, key: &[u8], val: &[u8]) -> Row {
        let rp = t.report_insert(42, &[UndoField::new(key)]).await.unwrap();
        Row {
            key: key.to_vec(),
            trx_id: t.id(),
            roll_ptr: rp.to_u64(),
            val: val.to_vec(),
            deleted: false,
        }
    }

    pub(crate) async fn modify(
        t: &Trx,
        r: &Row,
        new_val: Option<&[u8]>,
    ) -> Row {
        let trx_id = r.trx_id.to_be_bytes()[2..].to_vec();
        let roll = r.roll_ptr.to_be_bytes()[1..].to_vec();
        let rec = ModifyRec {
            fields: vec![
                UndoField::new(&r.key),
                UndoField::new(&trx_id),
                UndoField::new(&roll),
                UndoField::new(&r.val),
            ],
            n_unique: 1,
            info_bits: if r.deleted { 0x20 } else { 0 },
            trx_id: r.trx_id,
            roll_ptr: r.roll_ptr,
            ord_part: vec![true, false, false, false],
            ord_fields: vec![0],
        };
        let upd = [3usize];
        let (op, cmpl) = match new_val {
            Some(_) => (ModifyOp::Update(&upd), UPD_NODE_NO_ORD_CHANGE),
            None => (ModifyOp::DelMark, 0),
        };
        let rp =
            t.report_modify(42, &rec, op, cmpl, &mut NoExtern).await.unwrap();
        let mut n = r.clone();
        n.trx_id = t.id();
        n.roll_ptr = rp.to_u64();
        match new_val {
            Some(v) => n.val = v.to_vec(),
            None => n.deleted = true,
        }
        n
    }

    #[tokio::test]
    async fn version_chain_for_consistent_read() {
        let sys = sys().await;
        // v0: inserted by t0 and committed.
        let t0 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let v0 = insert(&t0, b"k", b"zero").await;
        t0.commit().await.unwrap();
        let r_after_v0 =
            sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let view0 = r_after_v0.assign_read_view().unwrap();
        // v1: t1 updates, commits.
        let t1 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let v1 = modify(&t1, &v0, Some(b"one")).await;
        t1.commit().await.unwrap();
        let r_after_v1 =
            sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let view1 = r_after_v1.assign_read_view().unwrap();
        // v2: t2 updates twice, v3: then delete marks; not committed.
        let t2 = sys.trx_begin(IsolationLevel::RepeatableRead).await.unwrap();
        let v2a = modify(&t2, &v1, Some(b"two-a")).await;
        let v2 = modify(&t2, &v2a, Some(b"two")).await;
        let v3 = modify(&t2, &v2, None).await;
        assert!(v3.deleted);

        let mut b = Rows;
        // view0 sees v0 (t1 had not started).
        assert!(!view0.changes_visible(v3.trx_id));
        assert_eq!(
            row_vers_build_for_consistent_read(
                &sys,
                &mut b,
                v3.clone(),
                &view0
            )
            .await
            .unwrap(),
            Some(v0.clone())
        );
        // view1 sees v1.
        assert_eq!(
            row_vers_build_for_consistent_read(
                &sys,
                &mut b,
                v3.clone(),
                &view1
            )
            .await
            .unwrap(),
            Some(v1.clone())
        );
        // t2 sees its own latest version without building.
        let own = t2.assign_read_view().unwrap();
        assert!(own.changes_visible(v3.trx_id));
        // A view opened before the insert does not see the row at all.
        let early = ReadView {
            up_limit_id: v0.trx_id,
            low_limit_id: v0.trx_id,
            ..(*view0).clone()
        };
        assert_eq!(
            row_vers_build_for_consistent_read(
                &sys,
                &mut b,
                v3.clone(),
                &early
            )
            .await
            .unwrap(),
            None
        );
        // The chain one step at a time.
        assert_eq!(
            prev_version_build(&sys, &mut b, &v3).unwrap(),
            Some(v2.clone())
        );
        assert_eq!(
            prev_version_build(&sys, &mut b, &v2).unwrap(),
            Some(v2a.clone())
        );
        assert_eq!(
            prev_version_build(&sys, &mut b, &v2a).unwrap(),
            Some(v1.clone())
        );
        assert_eq!(prev_version_build(&sys, &mut b, &v0).unwrap(), None);

        // A cursor view of t2 created now sees t2's changes so far, not
        // later ones.
        let cv = sys.read_cursor_view_create(&t2);
        assert_eq!(cv.view_type, ReadViewType::HighGranularity);
        let v4 = modify(&t2, &v3, Some(b"four")).await;
        assert_eq!(
            row_vers_build_for_consistent_read(&sys, &mut b, v4.clone(), &cv)
                .await
                .unwrap(),
            Some(v3.clone())
        );
        drop(cv);

        // A wrong table id in the undo record is corruption.
        struct Other;
        impl VersionBuilder for Other {
            type Rec = Row;
            fn table_id(&self) -> u64 {
                7
            }
            fn n_unique(&self) -> usize {
                1
            }
            fn trx_id(&self, r: &Row) -> u64 {
                r.trx_id
            }
            fn roll_ptr(&self, r: &Row) -> u64 {
                r.roll_ptr
            }
            fn apply_undo(
                &mut self,
                _: &Row,
                _: &UndoRec<'_>,
            ) -> Result<Row, DbErr> {
                unreachable!()
            }
        }
        assert_eq!(
            prev_version_build(&sys, &mut Other, &v3).map_err(failure),
            Err(DbErr::Corruption)
        );

        // Once the purge view sees t1, its undo may be gone.
        let pv = Arc::new(ReadView {
            up_limit_id: t2.id(),
            low_limit_id: t2.id(),
            ..(*view1).clone()
        });
        sys.state().purge_view = Some(pv);
        assert_eq!(
            prev_version_build(&sys, &mut b, &v1).map_err(failure),
            Err(DbErr::MissingHistory)
        );
        // t2's undo must still exist.
        assert_eq!(prev_version_build(&sys, &mut b, &v2).unwrap(), Some(v2a));
        assert!(RollPtr::u64_is_insert(v0.roll_ptr));
    }
}
