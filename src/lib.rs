//! Wake the machines in the house, check whether they're up, and put them to
//! sleep, from Rust.
//!
//! This is the library behind the `wake` command line tool. Build it without
//! the tool's terminal and self-update dependencies with
//! `default-features = false`:
//!
//! ```toml
//! [dependencies]
//! wake = { git = "https://github.com/dantebarbieri/wake", tag = "v0.4.0", default-features = false }
//! ```
//!
//! The library never prints. Every call blocks, for up to the timeouts it
//! documents, and every type is `Send + Sync`; from async code, run calls with
//! something like `tokio::task::spawn_blocking`.
//!
//! ```no_run
//! use wake::{StatusOptions, WakeOptions};
//!
//! for status in wake::status_all(&StatusOptions::default()) {
//!     let uptime = status.uptime.as_ref().and_then(|u| u.as_ref().ok());
//!     let uptime = uptime.map(|u| wake::format_uptime(u.awake));
//!     println!("{} awake={} up={uptime:?}", status.machine.id(), status.awake());
//! }
//! let totoro = wake::find("totoro").unwrap();
//! wake::wake(totoro, &WakeOptions::default())?;
//! # Ok::<(), wake::WakeError>(())
//! ```
//!
//! # SSH
//!
//! Uptime and sleep run the system's OpenSSH client without a terminal and
//! without prompts (`BatchMode=yes`), so the account running the library needs
//! a passphrase-less key (or an agent) authorized on each machine. By default
//! ssh trusts only the host key pinned in wake, through a temporary
//! known_hosts file; [`SshConfig`] can point at another key, SSH config,
//! known_hosts file or temporary directory. If a machine's SSH host name
//! (`*.home.arpa`) doesn't resolve, the library connects to its LAN address
//! instead, still checking the pinned key.
//!
//! # Progress
//!
//! [`wake_with`], [`status_with`], [`status_all_with`] and [`sleep_with`] call
//! a closure with each step ([`WakeEvent`], [`StatusEvent`], [`SleepEvent`]) as
//! it happens, which is how the `wake` tool draws its spinners. [`WakeTarget`]
//! wakes any MAC address, not just a known machine.

mod machine;
mod net;
mod power;
mod presets;
mod sleep_check;
mod ssh;
mod status;
mod uptime;

use std::time::Duration;

pub use machine::{find, machines, this_machine, Machine, Readiness, SshTarget};
pub use net::local_macs;
pub use power::{
    sleep, sleep_with, wake, wake_with, Ipmi, IpmiOutcome, IpmiPrivilege, SleepError, SleepEvent,
    SleepOptions, SleepReport, WakeError, WakeEvent, WakeOptions, WakeReport, WakeTarget,
};
pub use presets::{format_mac, parse_mac, Kind, Mode as SleepMode, Os, LAN_BROADCAST, WOL_PORT};
pub use ssh::SshConfig;
pub use status::{
    sort_statuses, status, status_all, status_all_with, status_with, Status, StatusEvent,
    StatusOptions,
};
pub use uptime::{Uptime, UptimeError, WokeFrom};

/// An uptime in its two largest units, like `3d 2h`, `5h 12m` or `42s`.
pub fn format_uptime(uptime: Duration) -> String {
    uptime::format(uptime)
}

/// Seconds to one decimal below ten, like `4.2s` or `31s`.
pub fn format_secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else {
        format!("{s:.0}s")
    }
}
