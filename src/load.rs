//! Sustained CPU-bound load hysteresis for promoting/demoting hidden units in `balanced`.

use std::collections::BTreeMap;

use crate::topology::{ENTER_CORES, ENTER_HOLD_S, EXIT_HOLD_S, HOLD_EPSILON_S, MAX_CREDIT_S};

#[derive(Debug, Clone, Copy, PartialEq)]
struct UnitLoad {
    last_time: f64,
    last_usec: Option<u64>,
    hot_s: f64,
    cool_s: f64,
    promoted: bool,
}

/// Decides which capped units have earned full speed under sustained CPU-bound work.
#[derive(Debug, Clone)]
pub struct LoadTracker {
    pub exit_cores: f64,
    units: BTreeMap<String, UnitLoad>,
}

impl LoadTracker {
    pub fn new(exit_cores: f64) -> Self {
        Self {
            exit_cores,
            units: BTreeMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.units.clear();
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Follow exactly these units, starting newly tracked units from a fresh baseline.
    pub fn track<'a, I, F>(&mut self, units: I, now: f64, mut usage: F)
    where
        I: IntoIterator<Item = &'a str>,
        F: FnMut(&str) -> Option<u64>,
    {
        let mut next = BTreeMap::new();
        for unit in units {
            if let Some(existing) = self.units.remove(unit) {
                next.insert(unit.to_owned(), existing);
            } else {
                next.insert(
                    unit.to_owned(),
                    UnitLoad {
                        last_time: now,
                        last_usec: usage(unit),
                        hot_s: 0.0,
                        cool_s: 0.0,
                        promoted: false,
                    },
                );
            }
        }
        self.units = next;
    }

    pub fn is_promoted(&self, unit: &str) -> bool {
        self.units.get(unit).is_some_and(|s| s.promoted)
    }

    /// Take one sample of every tracked unit; returns units whose promoted state flipped.
    pub fn sample<F>(&mut self, now: f64, mut usage: F) -> Vec<String>
    where
        F: FnMut(&str) -> Option<u64>,
    {
        let mut changed = Vec::new();
        for (unit, s) in &mut self.units {
            let dt = now - s.last_time;
            if dt <= 0.0 {
                continue;
            }
            let usec = usage(unit);
            let last_usec = s.last_usec;
            s.last_time = now;
            s.last_usec = usec;
            let (Some(usec), Some(last_usec)) = (usec, last_usec) else {
                s.hot_s = 0.0;
                s.cool_s = 0.0;
                continue;
            };
            if usec < last_usec {
                s.hot_s = 0.0;
                s.cool_s = 0.0;
                continue;
            }
            let cores = (usec - last_usec) as f64 / 1e6 / dt;
            let credit = dt.min(MAX_CREDIT_S);
            s.hot_s = if cores >= ENTER_CORES {
                s.hot_s + credit
            } else {
                0.0
            };
            s.cool_s = if cores < self.exit_cores {
                s.cool_s + credit
            } else {
                0.0
            };
            let flip = if s.promoted {
                s.cool_s >= EXIT_HOLD_S - HOLD_EPSILON_S
            } else {
                s.hot_s >= ENTER_HOLD_S - HOLD_EPSILON_S
            };
            if flip {
                s.promoted = !s.promoted;
                s.hot_s = 0.0;
                s.cool_s = 0.0;
                changed.push(unit.clone());
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_non_positive_dt_and_counter_rollback() {
        let mut lt = LoadTracker::new(0.2);
        lt.track(["u1"], 10.0, |_| Some(1_000_000));
        // dt <= 0 ignored
        assert!(lt.sample(10.0, |_| Some(5_000_000)).is_empty());
        assert!(lt.sample(9.5, |_| Some(5_000_000)).is_empty());
        // Rollback resets streak
        assert!(lt.sample(11.0, |_| Some(2_000_000)).is_empty());
        assert!(lt.sample(12.0, |_| Some(100_000)).is_empty());
        assert!(!lt.is_promoted("u1"));
        // Two fresh 1 s hot samples promote it
        assert!(lt.sample(13.0, |_| Some(1_100_000)).is_empty());
        assert_eq!(lt.sample(14.0, |_| Some(2_100_000)), vec!["u1"]);
        assert!(lt.is_promoted("u1"));
    }

    #[test]
    fn hold_epsilon_allows_slightly_short_timer_intervals() {
        let mut lt = LoadTracker::new(0.2);
        lt.track(["u1"], 0.0, |_| Some(0));
        // Two ticks of 0.98 s = 1.96 s >= 2.0 - 0.05 = 1.95 s
        assert!(lt.sample(0.98, |_| Some(980_000)).is_empty());
        assert_eq!(lt.sample(1.96, |_| Some(1_960_000)), vec!["u1"]);
        assert!(lt.is_promoted("u1"));
    }
}
