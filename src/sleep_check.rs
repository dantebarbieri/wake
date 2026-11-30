use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::thread;
use std::time::{Duration, Instant};

use crate::net::probe;

const WINDOW: Duration = Duration::from_secs(15);
const OFFLINE: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Establish a baseline before asking for sleep; never re-resolve during observation.
pub fn reachable_endpoint(host: &str, port: u16) -> io::Result<SocketAddr> {
    let mut last_error = io::Error::other("no addresses found");
    for addr in (host, port).to_socket_addrs()? {
        match probe(addr, Duration::from_secs(1)) {
            Ok(()) => return Ok(addr),
            Err(err) => last_error = err,
        }
    }
    Err(last_error)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Observation {
    SustainedLoss,
    StillReachable,
    BriefLoss,
}

pub fn observe(addr: SocketAddr) -> Observation {
    let start = Instant::now();
    poll(
        || start.elapsed(),
        |budget| probe(addr, budget).is_ok(),
        thread::sleep,
    )
}

fn poll(
    elapsed: impl Fn() -> Duration,
    mut reachable: impl FnMut(Duration) -> bool,
    mut pause: impl FnMut(Duration),
) -> Observation {
    let mut down_since = None;
    let mut last_sample = Duration::ZERO;
    loop {
        let before = elapsed();
        let remaining = WINDOW.saturating_sub(before);
        if remaining.is_zero() {
            break;
        }
        let up = reachable(PROBE_TIMEOUT.min(remaining));
        let now = elapsed();
        // A paused client didn't observe what happened during the sampling gap.
        if now - last_sample > INTERVAL * 2 {
            down_since = None;
        }
        last_sample = now;
        if up {
            down_since = None;
        } else {
            let first = *down_since.get_or_insert(now);
            if now <= WINDOW && now - first >= OFFLINE {
                return Observation::SustainedLoss;
            }
        }
        pause(
            INTERVAL
                .saturating_sub(now - before)
                .min(WINDOW.saturating_sub(now)),
        );
    }

    if down_since.is_some() {
        Observation::BriefLoss
    } else {
        Observation::StillReachable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn trace(up: impl Fn(u64) -> bool) -> (Observation, Duration) {
        let now = Cell::new(Duration::ZERO);
        let result = poll(
            || now.get(),
            |budget| {
                assert!(budget > Duration::ZERO && budget <= WINDOW - now.get());
                let answers = up(now.get().as_secs());
                if !answers {
                    now.set(now.get() + budget);
                }
                answers
            },
            |pause| now.set(now.get() + pause),
        );
        (result, now.get())
    }

    #[test]
    fn delayed_sleep_needs_a_full_streak_after_the_first_miss() {
        assert_eq!(
            trace(|s| s < 4),
            (Observation::SustainedLoss, Duration::from_millis(9500))
        );
        // A brief outage before the real transition must not count towards it.
        assert_eq!(
            trace(|s| (2..7).contains(&s)),
            (Observation::SustainedLoss, Duration::from_millis(12500))
        );
    }

    #[test]
    fn awake_bounced_and_late_loss_are_unconfirmed_at_deadline() {
        assert_eq!(trace(|_| true), (Observation::StillReachable, WINDOW));
        assert_eq!(trace(|s| s >= 2), (Observation::StillReachable, WINDOW));
        assert_eq!(trace(|s| s < 14), (Observation::BriefLoss, WINDOW));
    }

    #[test]
    fn a_gap_in_sampling_does_not_count_as_time_offline() {
        let now = Cell::new(Duration::ZERO);
        let result = poll(
            || now.get(),
            |_| false,
            |pause| {
                now.set(if now.get().is_zero() {
                    Duration::from_secs(12)
                } else {
                    now.get() + pause
                })
            },
        );
        assert_eq!(result, Observation::BriefLoss);
    }
}
