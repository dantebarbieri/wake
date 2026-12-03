//! How long a machine has been up since it booted and since it last woke, read
//! over SSH or, for the machine running `wake`, directly.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use crate::presets::{Remote, Ssh};
use crate::ssh::{self, CaptureError, SshConfig};

/// Enough for SSH and Windows PowerShell to start; `wake status` waits for the slowest machine.
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// How long a machine has been up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Uptime {
    /// Time since it booted, including any time asleep. On Windows a Fast
    /// Startup boot counts as a boot.
    pub total: Duration,
    /// Time since it last woke: since it booted or resumed from sleep or
    /// hibernation, whichever is later. Equals `total` when `woke_from` is
    /// `None`.
    pub awake: Duration,
    /// How it last woke, or `None` if it couldn't tell, as when a Linux
    /// machine has suspended but its journal isn't readable.
    pub woke_from: Option<WokeFrom>,
}

/// How a machine last woke.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WokeFrom {
    Boot,
    /// Resumed from sleep or hibernation.
    Resume,
}

/// Why a machine's uptime couldn't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UptimeError {
    /// The command didn't finish in time.
    TimedOut,
    /// The machine refused this machine's SSH keys for `user@host`.
    Unauthorized { user: String, host: String },
    /// The command printed something other than the expected seconds.
    UnexpectedOutput,
    /// ssh or the command failed; a brief reason, such as an unauthorized key.
    Failed(String),
}

impl fmt::Display for UptimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UptimeError::TimedOut => f.write_str("timed out"),
            UptimeError::Unauthorized { user, host } => {
                write!(
                    f,
                    "this machine's SSH key isn't authorized for {user}@{host}"
                )
            }
            UptimeError::UnexpectedOutput => f.write_str("unexpected output"),
            UptimeError::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for UptimeError {}

/// Reads the uptime over SSH, connecting to `endpoint` if given.
pub fn remote_with(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    endpoint: Option<SocketAddr>,
    timeout: Duration,
) -> Result<Uptime, UptimeError> {
    let out =
        ssh::capture(config, alias, ssh, ssh.uptime, endpoint, timeout).map_err(|e| match e {
            CaptureError::TimedOut => UptimeError::TimedOut,
            CaptureError::Unauthorized => UptimeError::Unauthorized {
                user: ssh.user.to_string(),
                host: ssh.host.to_string(),
            },
            CaptureError::Failed(reason) => UptimeError::Failed(reason),
        })?;
    parse(&out)
}

pub fn local_within(command: Remote, timeout: Duration) -> Result<Uptime, UptimeError> {
    let mut command = ssh::local(command);
    let out = ssh::output_within(&mut command, timeout)
        .map_err(|e| {
            UptimeError::Failed(format!(
                "couldn't run {}: {e}",
                command.get_program().to_string_lossy()
            ))
        })?
        .ok_or(UptimeError::TimedOut)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(UptimeError::Failed(
            last_line(&stderr)
                .unwrap_or("the command failed")
                .to_string(),
        ));
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

/// The last line, after any login banner: whole seconds since boot, then
/// optionally seconds since waking and `boot` or `resume`.
fn parse(stdout: &str) -> Result<Uptime, UptimeError> {
    let line = last_line(stdout).ok_or(UptimeError::UnexpectedOutput)?;
    let secs = |s: &str| s.parse().map(Duration::from_secs).ok();
    let uptime = match line.split_whitespace().collect::<Vec<_>>()[..] {
        [total] => secs(total).map(|total| Uptime {
            total,
            awake: total,
            woke_from: None,
        }),
        [total, awake, from] => {
            let woke_from = match from {
                "boot" => WokeFrom::Boot,
                "resume" => WokeFrom::Resume,
                _ => return Err(UptimeError::UnexpectedOutput),
            };
            secs(total).zip(secs(awake)).map(|(total, awake)| Uptime {
                total,
                // A clock change can't make it awake longer than it's been up.
                awake: awake.min(total),
                woke_from: Some(woke_from),
            })
        }
        _ => None,
    };
    uptime.ok_or(UptimeError::UnexpectedOutput)
}

fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rev().find(|l| !l.is_empty())
}

/// The two largest units, like `3d 2h` or `5h 12m`.
pub fn format(uptime: Duration) -> String {
    let s = uptime.as_secs();
    let (days, hours, minutes) = (s / 86_400, s / 3_600 % 24, s / 60 % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_the_two_largest_units() {
        for (secs, want) in [
            (42, "42s"),
            (14 * 60 + 59, "14m"),
            (5 * 3_600 + 12 * 60 + 30, "5h 12m"),
            (86_400, "1d 0h"),
            (3 * 86_400 + 2 * 3_600 + 59 * 60, "3d 2h"),
        ] {
            assert_eq!(format(Duration::from_secs(secs)), want);
        }
    }

    #[test]
    fn parses_both_uptimes_after_any_banner() {
        let up = |total, awake, woke_from| Uptime {
            total: Duration::from_secs(total),
            awake: Duration::from_secs(awake),
            woke_from,
        };
        assert_eq!(
            parse("Welcome to calcifer\r\n272574 272574 boot\r\n\r\n"),
            Ok(up(272_574, 272_574, Some(WokeFrom::Boot)))
        );
        assert_eq!(
            parse("78211 296 resume\n"),
            Ok(up(78_211, 296, Some(WokeFrom::Resume)))
        );
        assert_eq!(parse("269015\n"), Ok(up(269_015, 269_015, None)));
        assert_eq!(
            parse("60 90 resume"),
            Ok(up(60, 60, Some(WokeFrom::Resume)))
        );
        for bad in [
            "",
            "269015.84 7403240.31",
            "up 3 days",
            "5 3 nap",
            "5 3",
            "-5 3 boot",
        ] {
            assert_eq!(parse(bad), Err(UptimeError::UnexpectedOutput), "{bad:?}");
        }
    }

    /// Runs the shipped command for this OS: PowerShell on Windows, the
    /// sysctl/awk pipeline on macOS and /proc/uptime with the journal on Linux,
    /// with a minimal PATH like a service's.
    #[test]
    fn this_platforms_uptime_command_runs_here() {
        let name = if cfg!(windows) {
            "totoro"
        } else if cfg!(target_os = "macos") {
            "no-face"
        } else {
            "calcifer"
        };
        let ssh = crate::presets::find(name).unwrap().ssh.as_ref().unwrap();
        // Generous: a cold PowerShell start on CI can take seconds.
        let up = local_within(ssh.uptime, Duration::from_secs(60)).unwrap();
        assert!(
            up.total > Duration::ZERO && up.total < Duration::from_secs(10 * 365 * 86_400),
            "{up:?}"
        );
        assert!(up.awake <= up.total && up.woke_from.is_some(), "{up:?}");
    }
}
