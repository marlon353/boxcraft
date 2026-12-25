//! Recent system-disk throughput for one running QEMU session.
use crate::{Activity, MachineId};
use std::{collections::VecDeque, time::Instant};

const HISTORY_INTERVALS: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskRate {
    pub read: u64,
    pub write: u64,
}

struct DiskReading {
    at: Instant,
    session: MachineId,
    totals: DiskRate,
}

#[derive(Default)]
pub struct DiskHistory {
    previous: Option<DiskReading>,
    rates: VecDeque<DiskRate>,
}

impl DiskHistory {
    pub fn rates(&self) -> &VecDeque<DiskRate> {
        &self.rates
    }

    pub fn sample(&mut self, at: Instant, activity: Option<&Activity>) {
        self.observe(activity.filter(|a| a.state == "running").and_then(|a| {
            Some(DiskReading {
                at,
                session: a.disk_session?,
                totals: DiskRate { read: a.read_bytes, write: a.written_bytes },
            })
        }));
    }

    fn observe(&mut self, reading: Option<DiskReading>) {
        let rate = self.previous.as_ref().zip(reading.as_ref()).and_then(|(old, new)| {
            if old.session != new.session {
                return None;
            }
            let elapsed = new.at.checked_duration_since(old.at)?.as_nanos();
            let rate = |before, after: u64| {
                let bytes = u128::from(after.checked_sub(before)?);
                let per_second = (bytes * 1_000_000_000).checked_div(elapsed)?;
                Some(u64::try_from(per_second).unwrap_or(u64::MAX))
            };
            Some(DiskRate {
                read: rate(old.totals.read, new.totals.read)?,
                write: rate(old.totals.write, new.totals.write)?,
            })
        });
        self.previous = reading;
        if let Some(rate) = rate {
            if self.rates.len() >= HISTORY_INTERVALS {
                self.rates.pop_front();
            }
            self.rates.push_back(rate);
        } else {
            self.rates.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn disk_history_is_bounded_and_uses_elapsed_time_for_each_direction() {
        let mut history = DiskHistory::default();
        let at = Instant::now();
        let session = MachineId::new_v4();
        for n in 0..=(HISTORY_INTERVALS + 4) as u64 {
            history.observe(Some(DiskReading {
                at: at + Duration::from_millis(n * 1500),
                session,
                totals: DiskRate { read: n * (n + 1) * 75, write: n * 450 },
            }));
        }
        assert_eq!(history.rates().len(), HISTORY_INTERVALS);
        assert_eq!(history.rates().front(), Some(&DiskRate { read: 500, write: 300 }));
        assert_eq!(history.rates().back(), Some(&DiskRate { read: 1400, write: 300 }));
    }

    #[test]
    fn disk_history_never_connects_across_missing_reads_restarts_or_resets() {
        let mut history = DiskHistory::default();
        let at = Instant::now();
        let first = MachineId::new_v4();
        let second = MachineId::new_v4();
        let observe = |history: &mut DiskHistory, session, read: u64, write| {
            let at = at + Duration::from_secs(read.min(9) + write);
            history.observe(Some(DiskReading { at, session, totals: DiskRate { read, write } }));
        };
        observe(&mut history, first, 0, 0);
        observe(&mut history, first, 9, 1);
        assert_eq!(history.rates().len(), 1);
        observe(&mut history, second, 19, 2);
        assert!(history.rates().is_empty());
        observe(&mut history, second, 29, 3);
        assert_eq!(history.rates().len(), 1);
        observe(&mut history, second, 1, 40);
        assert!(history.rates().is_empty());
        observe(&mut history, second, 1, 40);
        assert!(history.rates().is_empty());
        observe(&mut history, second, 1, 41);
        assert_eq!(history.rates().len(), 1);
        history.sample(at, None);
        observe(&mut history, second, 1, 42);
        assert!(history.rates().is_empty());
    }
}
