use std::cmp::Reverse;
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use crate::machine::{machines, Machine};
use crate::ssh::{self, SshConfig};
use crate::uptime::{self, UptimeError};

/// How [`status`] checks a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusOptions {
    /// How long to wait for the readiness port; 2 s by default.
    pub probe_timeout: Duration,
    /// Whether to read the uptime of machines that are up; on by default.
    pub uptime: bool,
    /// How long to wait for the uptime command; 3 s by default.
    pub uptime_timeout: Duration,
    pub ssh: SshConfig,
}

impl Default for StatusOptions {
    fn default() -> Self {
        StatusOptions {
            probe_timeout: Duration::from_secs(2),
            uptime: true,
            uptime_timeout: uptime::TIMEOUT,
            ssh: SshConfig::default(),
        }
    }
}

/// Whether a machine is up, and since when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub machine: Machine,
    /// It's the machine running the library, so it's up without a check.
    pub this_machine: bool,
    /// How long the readiness port took to answer (zero for this machine),
    /// or `None` if it didn't: the machine is asleep, off or unreachable.
    pub latency: Option<Duration>,
    /// Time since the machine booted, which includes any time asleep. `None`
    /// when the machine is down, has no SSH, or uptime is turned off.
    pub uptime: Option<Result<Duration, UptimeError>>,
}

impl Status {
    pub fn awake(&self) -> bool {
        self.latency.is_some()
    }
}

/// Checks one machine. Blocks for up to `probe_timeout` plus `uptime_timeout`.
pub fn status(machine: Machine, options: &StatusOptions) -> Status {
    check(machine, machine.is_this_machine(), options)
}

/// Checks every machine at once and sorts them with [`sort_statuses`]. Blocks
/// for about as long as the slowest machine.
pub fn status_all(options: &StatusOptions) -> Vec<Status> {
    let local = crate::net::local_macs();
    let mut statuses = check_all(&local, options);
    sort_statuses(&mut statuses);
    statuses
}

fn check_all(local: &HashSet<[u8; 6]>, options: &StatusOptions) -> Vec<Status> {
    thread::scope(|s| {
        let handles: Vec<_> = machines()
            .map(|m| s.spawn(move || check(m, m.is_local(local), options)))
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

fn check(machine: Machine, this_machine: bool, options: &StatusOptions) -> Status {
    let latency = if this_machine {
        Some(Duration::ZERO)
    } else {
        let start = Instant::now();
        crate::net::probe(machine.readiness().addr, options.probe_timeout)
            .ok()
            .map(|()| start.elapsed())
    };
    let uptime = match &machine.preset.ssh {
        Some(ssh) if latency.is_some() && options.uptime => Some(if this_machine {
            uptime::local_within(ssh.uptime, options.uptime_timeout)
        } else {
            uptime::remote_with(
                &options.ssh,
                machine.id(),
                ssh,
                ssh::fallback_endpoint(ssh, machine.ip()),
                options.uptime_timeout,
            )
        }),
        _ => None,
    };
    Status {
        machine,
        this_machine,
        latency,
        uptime,
    }
}

/// The `wake status` order: longest uptime first, then machines that are up
/// without one, with the quicker answer breaking ties; machines that are down
/// keep their order at the end.
pub fn sort_statuses(statuses: &mut [Status]) {
    statuses.sort_by_key(|s| {
        (
            s.latency.is_none(),
            Reverse(s.uptime.as_ref().and_then(|u| u.as_ref().ok()).copied()),
            s.latency,
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_like_wake_status() {
        let row = |id, latency: Option<u64>, uptime: Option<u64>| Status {
            machine: crate::find(id).unwrap(),
            this_machine: false,
            latency: latency.map(Duration::from_millis),
            uptime: uptime.map(|h| Ok(Duration::from_secs(h * 3_600))),
        };
        let mut rows = [
            row("totoro", None, None),
            row("no-face", Some(1), None),
            Status {
                uptime: Some(Err(UptimeError::TimedOut)),
                ..row("calcifer", Some(0), None)
            },
            row("jiji", Some(40), Some(240)),
        ];
        sort_statuses(&mut rows);
        assert_eq!(
            rows.map(|r| r.machine.id()),
            ["jiji", "calcifer", "no-face", "totoro"]
        );
    }

    #[test]
    fn this_machine_is_up_and_reads_its_own_uptime() {
        let id = if cfg!(windows) {
            "totoro"
        } else if cfg!(target_os = "macos") {
            "no-face"
        } else {
            "calcifer"
        };
        let options = StatusOptions {
            uptime_timeout: Duration::from_secs(60),
            ..StatusOptions::default()
        };
        let status = check(crate::find(id).unwrap(), true, &options);
        assert_eq!(status.latency, Some(Duration::ZERO));
        assert!(status.uptime.unwrap().unwrap() > Duration::ZERO);

        let quiet = StatusOptions {
            uptime: false,
            ..options
        };
        assert_eq!(check(crate::find(id).unwrap(), true, &quiet).uptime, None);
    }
}
