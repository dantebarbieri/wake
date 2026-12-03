use std::cmp::Reverse;
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use crate::machine::{machines, Machine, Readiness, SshTarget};
use crate::ssh::SshConfig;
use crate::uptime::{self, Uptime, UptimeError};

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
    pub uptime: Option<Result<Uptime, UptimeError>>,
}

impl Status {
    pub fn awake(&self) -> bool {
        self.latency.is_some()
    }
}

/// What [`status_with`] and [`status_all_with`] are doing, as it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StatusEvent {
    /// Checking whether the readiness port answers (not sent for this machine).
    Checking(Readiness),
    /// The machine is up; reading its uptime over SSH, or locally (`None`)
    /// for this machine.
    ReadingUptime(Option<SshTarget>),
    /// The check is done.
    Checked(Status),
}

/// Checks one machine. Blocks for up to `probe_timeout` plus `uptime_timeout`.
pub fn status(machine: Machine, options: &StatusOptions) -> Status {
    status_with(machine, options, |_| {})
}

/// Like [`status`], calling `progress` as the check goes.
pub fn status_with(
    machine: Machine,
    options: &StatusOptions,
    mut progress: impl FnMut(StatusEvent),
) -> Status {
    check(machine, machine.is_this_machine(), options, &mut progress)
}

/// Checks every machine at once and sorts them with [`sort_statuses`]. Blocks
/// for about as long as the slowest machine.
pub fn status_all(options: &StatusOptions) -> Vec<Status> {
    status_all_with(options, |_, _| {})
}

/// Like [`status_all`], calling `progress` from each machine's thread as its
/// check goes.
pub fn status_all_with(
    options: &StatusOptions,
    progress: impl Fn(Machine, StatusEvent) + Sync,
) -> Vec<Status> {
    let local = crate::net::local_macs();
    let mut statuses = check_all(&local, options, &progress);
    sort_statuses(&mut statuses);
    statuses
}

fn check_all(
    local: &HashSet<[u8; 6]>,
    options: &StatusOptions,
    progress: &(impl Fn(Machine, StatusEvent) + Sync),
) -> Vec<Status> {
    thread::scope(|s| {
        let handles: Vec<_> = machines()
            .map(|m| s.spawn(move || check(m, m.is_local(local), options, &mut |e| progress(m, e))))
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

fn check(
    machine: Machine,
    this_machine: bool,
    options: &StatusOptions,
    progress: &mut dyn FnMut(StatusEvent),
) -> Status {
    let latency = if this_machine {
        Some(Duration::ZERO)
    } else {
        let readiness = machine.readiness();
        progress(StatusEvent::Checking(readiness));
        let start = Instant::now();
        crate::net::probe(readiness.addr, options.probe_timeout)
            .ok()
            .map(|()| start.elapsed())
    };
    let uptime = match &machine.preset.ssh {
        Some(ssh) if latency.is_some() && options.uptime => Some(if this_machine {
            progress(StatusEvent::ReadingUptime(None));
            uptime::local_within(ssh.uptime, options.uptime_timeout)
        } else {
            progress(StatusEvent::ReadingUptime(machine.ssh()));
            uptime::remote_with(
                &options.ssh,
                machine.id(),
                ssh,
                options.ssh.endpoint(ssh, machine.ip()),
                options.uptime_timeout,
            )
        }),
        _ => None,
    };
    let status = Status {
        machine,
        this_machine,
        latency,
        uptime,
    };
    progress(StatusEvent::Checked(status.clone()));
    status
}

/// The `wake status` order: machines that are up, longest awake since their
/// last wake first, counting an uptime that's missing or unread as zero, with
/// the quicker answer to the readiness check breaking ties (so without
/// uptimes, they're in the order they answered); then machines that are down.
/// Remaining ties keep the order of [`machines`](crate::machines), so sorting
/// any subset of statuses as they arrive agrees with the final order.
pub fn sort_statuses(statuses: &mut [Status]) {
    statuses.sort_by_cached_key(|s| {
        (
            s.latency.is_none(),
            Reverse(
                s.uptime
                    .as_ref()
                    .and_then(|u| u.as_ref().ok())
                    .map_or(Duration::ZERO, |u| u.awake),
            ),
            s.latency,
            machines().position(|m| m == s.machine),
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_like_wake_status() {
        let row = |id, latency: Option<u64>, uptime: Option<(u64, u64)>| Status {
            machine: crate::find(id).unwrap(),
            this_machine: false,
            latency: latency.map(Duration::from_millis),
            uptime: uptime.map(|(total, awake): (u64, u64)| {
                Ok(Uptime {
                    total: Duration::from_secs(total * 3_600),
                    awake: Duration::from_secs(awake * 3_600),
                    woke_from: Some(uptime::WokeFrom::Resume),
                })
            }),
        };
        let mut rows = [
            row("totoro", None, None),
            row("no-face", Some(1), Some((500, 2))),
            Status {
                uptime: Some(Err(UptimeError::TimedOut)),
                ..row("calcifer", Some(0), None)
            },
            row("jiji", Some(40), Some((240, 240))),
        ];
        sort_statuses(&mut rows);
        assert_eq!(
            rows.map(|r| r.machine.id()),
            ["jiji", "no-face", "calcifer", "totoro"]
        );
    }

    #[test]
    fn missing_uptime_counts_as_zero_and_ties_go_to_the_quicker_answer() {
        let row = |id, latency: Option<u64>, awake: Option<u64>| Status {
            machine: crate::find(id).unwrap(),
            this_machine: false,
            latency: latency.map(Duration::from_millis),
            uptime: awake.map(|awake| {
                Ok(Uptime {
                    total: Duration::from_secs(9_999),
                    awake: Duration::from_secs(awake),
                    woke_from: Some(uptime::WokeFrom::Boot),
                })
            }),
        };
        let mut rows = [
            row("jiji", None, None),
            row("calcifer", Some(30), None),
            row("totoro", None, None),
            row("no-face", Some(10), Some(0)),
        ];
        sort_statuses(&mut rows);
        assert_eq!(
            rows.map(|r| r.machine.id()),
            ["no-face", "calcifer", "totoro", "jiji"]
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
        let mut events = Vec::new();
        let status = check(crate::find(id).unwrap(), true, &options, &mut |e| {
            events.push(e)
        });
        assert_eq!(status.latency, Some(Duration::ZERO));
        assert_eq!(
            events,
            [
                StatusEvent::ReadingUptime(None),
                StatusEvent::Checked(status.clone())
            ]
        );
        assert!(status.uptime.unwrap().unwrap().total > Duration::ZERO);

        let quiet = StatusOptions {
            uptime: false,
            ..options
        };
        let status = check(crate::find(id).unwrap(), true, &quiet, &mut |_| {});
        assert_eq!(status.uptime, None);
    }
}
