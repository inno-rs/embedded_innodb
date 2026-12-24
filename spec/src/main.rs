//! Runs the larger configurations: `cargo run --release -p spec -- [NAME]...`

use std::time::Instant;

use spec::{
    latches::{Latches, Program},
    runs,
    tree::Tree,
};
use stateright::{Checker, HasDiscoveries, Model};

fn main() {
    let names: Vec<String> = std::env::args().skip(1).collect();
    let wanted = |n: &str| names.is_empty() || names.iter().any(|m| m == n);
    let threads =
        std::thread::available_parallelism().map_or(4, |n| n.get()).min(12);
    let mut failed = false;
    for (name, config) in runs::large().into_iter().chain(runs::lazy_large()) {
        if wanted(name) {
            failed |= !run(name, Tree::new(config), threads);
        }
    }
    if wanted("latches") {
        let programs = Program::DESIGN.to_vec();
        failed |= !run("latches", Latches { threads: 4, programs }, threads);
    }
    std::process::exit(failed.into());
}

/// Checks all states, prints the numbers, and returns whether every property
/// holds.
fn run<M>(name: &str, model: M, threads: usize) -> bool
where
    M: Model + Send + Sync + 'static,
    M::State:
        Clone + PartialEq + std::fmt::Debug + std::hash::Hash + Send + Sync,
    M::Action: Clone + PartialEq + std::fmt::Debug,
{
    let start = Instant::now();
    let c = model
        .checker()
        .threads(threads)
        .finish_when(HasDiscoveries::AnyFailures)
        .spawn_bfs()
        .join();
    println!(
        "{name}: {} states, {} steps, {:.0} s",
        c.unique_state_count(),
        c.state_count(),
        start.elapsed().as_secs_f64(),
    );
    let broken = c.discoveries();
    for (property, path) in &broken {
        println!("  {property}: broken after");
        for action in path.clone().into_actions() {
            println!("    {action:?}");
        }
    }
    broken.is_empty()
}
