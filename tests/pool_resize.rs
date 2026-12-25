//! `Engine::resize_buffer_pool` returns memory to the system: the process
//! itself becomes smaller. That counts the memory of every thread, so this is
//! the only test in its program.
#![cfg(target_os = "linux")]

use innodb::{
    api::{Config, Engine, ShutdownMode},
    buf::pool::{
        BufferPool, GetMode, LatchMode, vm_bench::PageId,
        vm_ops::process_rss_bytes,
    },
};

const MB: u64 = 1 << 20;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shrink_makes_the_process_smaller() {
    let dir = tempfile::tempdir().unwrap();
    let home = format!("{}/", dir.path().display());
    let mut c = Config::new();
    c.set_text("data_home_dir", &home).unwrap();
    c.set_text("log_group_home_dir", &home).unwrap();
    c.set_text("data_file_path", "ibdata1:160M").unwrap();
    c.set_int("log_file_size", 4 * MB).unwrap();
    c.set_text("buffer_pool_impl", "vmcache").unwrap();
    c.set_int("buffer_pool_size_max", 128 * MB).unwrap();
    let e = Engine::startup(c, None).await.unwrap();
    let rss = || process_rss_bytes().unwrap();

    let small = rss();
    e.resize_buffer_pool(128 * MB).await.unwrap();
    let pool = &e.srv().unwrap().stack.pool;
    for page_no in 2000..10_000 {
        let id = PageId { space_id: 0, page_no };
        drop(pool.get(id, LatchMode::Shared, GetMode::Always).await.unwrap());
    }
    // 125 MB were read.
    let large = rss();
    assert!(large > small + 110 * MB, "{small} to {large}");
    e.resize_buffer_pool(8 * MB).await.unwrap();
    let after = rss();
    assert!(after + 100 * MB < large, "{large} to {after}");
    e.shutdown(ShutdownMode::Normal).await.unwrap();
}
