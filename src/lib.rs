//! Wake the machines in the house, check whether they're up, and put them to
//! sleep, from Rust.
//!
//! This is the library behind the `wake` command line tool. Build it without
//! the tool's terminal and self-update dependencies with
//! `default-features = false`:
//!
//! ```toml
//! [dependencies]
//! wake = { git = "https://github.com/dantebarbieri/wake", tag = "v0.2.0", default-features = false }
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
//!     let uptime = uptime.map(|u| wake::format_uptime(*u));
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

#[doc(hidden)]
pub mod net;
#[doc(hidden)]
pub mod presets;
#[doc(hidden)]
pub mod sleep_check;
#[doc(hidden)]
pub mod ssh;
#[doc(hidden)]
pub mod uptime;

mod machine;
mod power;
mod status;

use std::time::Duration;

pub use machine::{find, machines, this_machine, Machine, Readiness, SshTarget};
#[doc(hidden)]
pub use power::{confirm_sleep, dispatch_sleep};
pub use power::{
    sleep, wake, Ipmi, IpmiOutcome, SleepError, SleepOptions, SleepReport, WakeError, WakeOptions,
    WakeReport,
};
pub use presets::{format_mac, parse_mac, Mode as SleepMode, Os, LAN_BROADCAST, WOL_PORT};
pub use ssh::SshConfig;
pub use status::{sort_statuses, status, status_all, Status, StatusOptions};
pub use uptime::UptimeError;

/// An uptime in its two largest units, like `3d 2h`, `5h 12m` or `42s`.
pub fn format_uptime(uptime: Duration) -> String {
    uptime::format(uptime)
}

/// Seconds to one decimal below ten, like `4.2s` or `31s`.
#[doc(hidden)]
pub fn format_secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else {
        format!("{s:.0}s")
    }
}
