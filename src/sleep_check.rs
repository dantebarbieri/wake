use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs};
use std::thread;
use std::time::{Duration, Instant};

use crate::net::probe;

const OFFLINE: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Establish a baseline before asking for sleep; never re-resolve during observation.
/// If `host` doesn't resolve, tries `fallback` (the LAN address) instead.
pub fn reachable_endpoint(
    host: &str,
    port: u16,
    fallback: Option<Ipv4Addr>,
) -> Result<SocketAddr, String> {
    let unresolved = || format!("can't resolve {host}");
    let mut addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    if addrs.is_empty() {
        addrs.push(SocketAddrV4::new(fallback.ok_or_else(unresolved)?, port).into());
    }
    let mut last_error = unresolved();
    for addr in addrs {
        match probe(addr, Duration::from_secs(1)) {
            Ok(()) => return Ok(addr),
            Err(err) => last_error = format!("couldn't connect to {host}:{port} ({})", brief(&err)),
        }
    }
    Err(last_error)
}

/// The OS's wording without the error number, or a short name for the usual cases.
fn brief(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timed out".into(),
        io::ErrorKind::ConnectionRefused => "connection refused".into(),
        _ => {
            let text = err.to_string();
            match text.rfind(" (os error ") {
                Some(i) => text[..i].trim_end_matches('.').to_string(),
                None => text,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Observation {
    SustainedLoss,
    StillReachable,
    BriefLoss,
}

pub fn observe(addr: SocketAddr, window: Duration) -> Observation {
    let start = Instant::now();
    poll(
        window,
        || start.elapsed(),
        |budget| probe(addr, budget).is_ok(),
        thread::sleep,
    )
}

fn poll(
    window: Duration,
    elapsed: impl Fn() -> Duration,
    mut reachable: impl FnMut(Duration) -> bool,
    mut pause: impl FnMut(Duration),
) -> Observation {
    let mut down_since = None;
    let mut last_sample = Duration::ZERO;
    loop {
        let before = elapsed();
        let remaining = window.saturating_sub(before);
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
            if now <= window && now - first >= OFFLINE {
                return Observation::SustainedLoss;
            }
        }
        pause(
            INTERVAL
                .saturating_sub(now - before)
                .min(window.saturating_sub(now)),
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

    const WINDOW: Duration = Duration::from_secs(15);

    #[test]
    fn an_unresolvable_host_is_reached_at_its_fallback_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            reachable_endpoint("jiji.invalid", port, Some(Ipv4Addr::LOCALHOST)),
            Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        );
        assert_eq!(
            reachable_endpoint("jiji.invalid", port, None),
            Err("can't resolve jiji.invalid".into())
        );
    }

    fn trace(up: impl Fn(u64) -> bool) -> (Observation, Duration) {
        trace_in(WINDOW, up)
    }

    fn trace_in(window: Duration, up: impl Fn(u64) -> bool) -> (Observation, Duration) {
        let now = Cell::new(Duration::ZERO);
        let result = poll(
            window,
            || now.get(),
            |budget| {
                assert!(budget > Duration::ZERO && budget <= window - now.get());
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
    fn hibernation_waits_longer_for_late_loss() {
        let window = crate::presets::Mode::Hibernate.window();
        assert_eq!(
            trace_in(window, |s| s < 14),
            (Observation::SustainedLoss, Duration::from_millis(19500))
        );
        assert_eq!(
            trace_in(window, |s| s < 26),
            (Observation::BriefLoss, window)
        );
    }

    #[test]
    fn a_gap_in_sampling_does_not_count_as_time_offline() {
        let now = Cell::new(Duration::ZERO);
        let result = poll(
            WINDOW,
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
