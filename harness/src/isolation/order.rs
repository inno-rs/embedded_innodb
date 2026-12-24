//! Looks for an order of commits and snapshots that explains the reads.

use std::collections::VecDeque;

/// Moments that happened once each, somewhere in a known interval of time,
/// and what is known about their order.
#[derive(Clone)]
pub struct Moments {
    /// Start and end of the interval of each moment.
    time: Vec<(u64, u64)>,
    /// For each moment: the later ones, each with the key that shows it.
    later: Vec<Vec<(usize, i64)>>,
}

/// `from` came before `to`. A key shows it, or else the clock does.
#[derive(Clone, Debug)]
pub struct Step {
    pub from: usize,
    pub to: usize,
    pub key: Option<i64>,
}

impl Moments {
    pub fn new(time: Vec<(u64, u64)>) -> Moments {
        Moments { later: vec![Vec::new(); time.len()], time }
    }

    pub fn add(&mut self, from: usize, to: usize, key: i64) {
        self.later[from].push((to, key));
    }

    /// The interval that remains for each moment, or a contradiction: a
    /// shortest circle of steps.
    ///
    /// A moment is not earlier than any moment before it can be, so the
    /// starts are carried forward along the steps. If a start then lies
    /// after the end of an interval, there is no solution. If none does,
    /// there is one: put every moment right after its start, and those
    /// with the same start in the order of the steps.
    pub fn solve(&self) -> Result<Vec<(u64, u64)>, Vec<Step>> {
        let n = self.time.len();
        let mut missing = vec![0; n];
        for (to, _) in self.later.iter().flatten() {
            missing[*to] += 1;
        }
        let mut sorted: Vec<usize> =
            (0..n).filter(|m| missing[*m] == 0).collect();
        let mut left = self.time.clone();
        let mut i = 0;
        while let Some(&from) = sorted.get(i) {
            i += 1;
            for &(to, _) in &self.later[from] {
                left[to].0 = left[to].0.max(left[from].0);
                missing[to] -= 1;
                if missing[to] == 0 {
                    sorted.push(to);
                }
            }
        }
        let bad: Vec<usize> = if sorted.len() < n {
            (0..n).filter(|m| missing[*m] > 0).collect()
        } else {
            (0..n).filter(|m| left[*m].0 > left[*m].1).collect()
        };
        if !bad.is_empty() {
            let mut earlier = vec![Vec::new(); n];
            for (from, later) in self.later.iter().enumerate() {
                for (to, key) in later {
                    earlier[*to].push((from, *key));
                }
            }
            let circles = bad.iter().filter_map(|m| self.circle(*m, &earlier));
            return Err(circles.min_by_key(Vec::len).expect("a circle"));
        }
        for &from in sorted.iter().rev() {
            for &(to, _) in &self.later[from] {
                left[from].1 = left[from].1.min(left[to].1);
            }
        }
        Ok(left)
    }

    /// A shortest way that ends in `last` and begins there, or at a moment
    /// that is certainly later.
    fn circle(
        &self,
        last: usize,
        earlier: &[Vec<(usize, i64)>],
    ) -> Option<Vec<Step>> {
        let mut next: Vec<Option<Step>> = vec![None; self.time.len()];
        let mut queue = VecDeque::from([last]);
        while let Some(to) = queue.pop_front() {
            for &(from, key) in &earlier[to] {
                if next[from].is_some() {
                    continue;
                }
                next[from] = Some(Step { from, to, key: Some(key) });
                let is_later = self.time[from].0 > self.time[last].1;
                if from != last && !is_later {
                    queue.push_back(from);
                    continue;
                }
                let mut circle = Vec::new();
                if is_later {
                    circle.push(Step { from: last, to: from, key: None });
                }
                let mut at = from;
                loop {
                    let step = next[at].clone().expect("visited");
                    at = step.to;
                    circle.push(step);
                    if at == last {
                        return Some(circle);
                    }
                }
            }
        }
        None
    }
}
