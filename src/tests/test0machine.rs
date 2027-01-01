//! The simulated machine of [`super::test0sim`] for tests in other crates:
//! the scenarios of `harness` run on it. Everything a run does follows from
//! its seed, if the process runs nothing else, has one processor
//! ([`use_one_processor`]) and takes its random bytes from [`getrandom`].

use std::{io::Read, path::Path};

use parking_lot::Mutex;

pub use super::test0rules::Plant;
use super::{
    test0rules,
    test0sim::{Disk, Options, Rng, seed_thread, simulated_getrandom},
};
use crate::{
    api::{Config, Engine, Error},
    buf::pool::{BufPool, PoolImpl},
    srv::{PageFormat, PageSplit},
};

/// Starts an engine on `disk` with the given buffer pool, or else with the one
/// that `INNODB_POOL_IMPL` names, or else with the hash pool. Checks that this
/// is the pool it has, and that it has the page format and the split that the
/// environment asks for.
pub(super) async fn start_engine(
    config: Config,
    pool: Option<PoolImpl>,
    disk: &Disk,
) -> Result<Engine, Error> {
    let format = Some("Barracuda");
    let e = Engine::startup_with_backend(config, format, pool, disk.backend())
        .await?;
    let named = std::env::var("INNODB_POOL_IMPL");
    let asked = pool.unwrap_or(match named.as_deref() {
        Ok("vmcache" | "vm") => PoolImpl::VmCache,
        Ok("array") => PoolImpl::Array,
        _ => PoolImpl::Hash,
    });
    let has = match e.srv().expect("a started engine").stack.pool {
        BufPool::Hash(_) | BufPool::HashClock(_) => PoolImpl::Hash,
        BufPool::Vm(_) | BufPool::VmLru(_) => PoolImpl::VmCache,
        BufPool::Array(_) | BufPool::ArrayClock(_) => PoolImpl::Array,
        BufPool::Custom(_) => PoolImpl::Auto,
    };
    assert_eq!(has, asked, "the simulation runs with another buffer pool");
    let cfg = &e.srv().expect("a started engine").cfg;
    if let Ok(s) = std::env::var("INNODB_PAGE_FORMAT") {
        assert_eq!(Some(cfg.page_format), PageFormat::parse(&s));
    }
    if let Ok(s) = std::env::var("INNODB_PAGE_SPLIT") {
        assert_eq!(Some(cfg.page_split), PageSplit::parse(&s));
    }
    Ok(e)
}

/// A machine whose power can fail.
pub struct Machine {
    disk: Disk,
    rng: Mutex<Rng>,
}

impl Machine {
    /// Where the files of the engine have to be.
    pub const HOME: &str = "/data";

    /// A machine with an empty disk, for this thread, which must be new.
    /// `bug` is switched on in the engine.
    pub fn new(seed: u64, bug: Option<Plant>) -> Machine {
        seed_thread(seed);
        test0rules::plant(bug);
        let disk = Disk::new(seed, Path::new(Self::HOME), Options::default());
        Machine { disk, rng: Mutex::new(Rng::new(seed)) }
    }

    /// A random number below `n`.
    pub fn below(&self, n: u64) -> u64 {
        self.rng.lock().below(n)
    }

    /// Starts an engine on the disk.
    pub async fn start(&self, config: Config) -> Result<Engine, Error> {
        start_engine(config, None, &self.disk).await
    }

    /// Fails the power `steps` steps of the disk from now. The start and the
    /// end of an operation are one step each.
    pub fn fail_after(&self, steps: u64) {
        self.disk.fail_after(steps);
    }

    /// Runs `work` and everything it starts until it ends, or until the power
    /// fails, which gives `None`. Then all of it stops where it is, and
    /// [`Machine::power_off`] or [`Machine::kill`] must follow.
    pub fn live<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.disk.live(work).ok()
    }

    /// Takes from the disk what was not synced, except for a random part.
    pub fn power_off(&self) {
        self.disk.power_off();
    }

    /// Ends only the process: all that it wrote is still there.
    pub fn kill(&self) {
        self.disk.kill();
    }

    /// A hash of all that the disk did so far, to compare runs.
    pub fn hash(&self) -> u64 {
        self.disk.hash()
    }
}

/// Binds this process to one processor. The engine sizes some of its
/// tables by their number, and a run must be the same on any machine.
///
/// It is a random one: if the seed decided, all tests that run the same few
/// seeds at once would share a processor, and get almost no time. The bytes
/// don't come from [`getrandom`], which can be simulated.
pub fn use_one_processor() {
    let mut random = [0; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .unwrap();
    let random = usize::from_ne_bytes(random);
    let size = size_of::<libc::cpu_set_t>();
    // SAFETY: the set is plain bytes and `size` is its size.
    unsafe {
        let mut all: libc::cpu_set_t = std::mem::zeroed();
        assert_eq!(libc::sched_getaffinity(0, size, &mut all), 0);
        let ours: Vec<_> = (0..libc::CPU_SETSIZE as usize)
            .filter(|c| libc::CPU_ISSET(*c, &all))
            .collect();
        let mut one: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(ours[random % ours.len()], &mut one);
        assert_eq!(libc::sched_setaffinity(0, size, &one), 0);
    }
    assert_eq!(std::thread::available_parallelism().unwrap().get(), 1);
}

/// What `getrandom` of the C library does in a test binary that runs
/// simulations. On the thread of a [`Machine`] the bytes come from its seed.
///
/// # Safety
///
/// As `getrandom(2)`: `buf` must be valid for writes of `len` bytes.
pub unsafe fn getrandom(
    buf: *mut libc::c_void,
    len: libc::size_t,
    flags: libc::c_uint,
) -> libc::ssize_t {
    // SAFETY: the caller's contract is the same.
    unsafe { simulated_getrandom(buf, len, flags) }
}
