//! When each request is due. The schedule depends only on the rate, never on
//! the replies.

use std::time::Duration;

/// Due times of one connection, counted from the start. Connection `c` of `n`
/// takes requests `c`, `c + n`, `c + 2n`... of the single global schedule, so
/// the requests of all connections are evenly spaced.
#[derive(Debug, Clone)]
pub struct Schedule {
    rate: u64,
    ramp_step: u64,
    ramp_every: u64,
    stride: u64,
    /// Global index of the next request.
    next: u64,
    /// Current ramp step and the global index of its first request.
    step: u64,
    step_first: u64,
}

impl Schedule {
    /// `rate` is in requests per second and must not be 0.
    pub fn new(
        rate: u64,
        ramp_step: u64,
        ramp_every_secs: u64,
        connection: u64,
        connections: u64,
    ) -> Self {
        Self {
            rate,
            ramp_step,
            ramp_every: ramp_every_secs.max(1),
            stride: connections,
            next: connection,
            step: 0,
            step_first: 0,
        }
    }
}

impl Iterator for Schedule {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        let mut rate = self.rate + self.step * self.ramp_step;
        while self.ramp_step > 0 && self.next - self.step_first >= rate * self.ramp_every {
            self.step_first += rate * self.ramp_every;
            self.step += 1;
            rate += self.ramp_step;
        }
        let into_step = u128::from(self.next - self.step_first) * 1_000_000_000 / u128::from(rate);
        let step_start = if self.ramp_step > 0 {
            Duration::from_secs(self.step * self.ramp_every)
        } else {
            Duration::ZERO
        };
        self.next += self.stride;
        Some(step_start + Duration::from_nanos(into_step as u64))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn due_before(schedule: Schedule, end: Duration) -> Vec<Duration> {
        schedule.take_while(|due| *due < end).collect()
    }

    #[test]
    fn connections_interleave_at_the_total_rate() {
        let first: Vec<_> = Schedule::new(1000, 0, 30, 0, 4).take(3).collect();
        let second: Vec<_> = Schedule::new(1000, 0, 30, 1, 4).take(2).collect();
        assert_eq!(first, [0, 4, 8].map(Duration::from_millis));
        assert_eq!(second, [1, 5].map(Duration::from_millis));
    }

    proptest! {
        #[test]
        fn every_second_holds_the_rate_of_its_step(
            rate in 1u64..5000, step in 0u64..5000, connections in 1u64..32,
        ) {
            let mut due = Vec::new();
            for c in 0..connections {
                due.extend(due_before(
                    Schedule::new(rate, step, 2, c, connections),
                    Duration::from_secs(6),
                ));
            }
            for second in 0..6 {
                let count = due.iter().filter(|d| d.as_secs() == second).count() as u64;
                prop_assert_eq!(count, rate + second / 2 * step);
            }
        }
    }
}
