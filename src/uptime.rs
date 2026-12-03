//! How long a machine has been up since it booted, read over SSH or, for the
//! machine running `wake`, directly.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use crate::presets::{Remote, Ssh};
use crate::ssh::{self, CaptureError, SshConfig};

/// Enough for SSH and Windows PowerShell to start; `wake status` waits for the slowest machine.
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// Why a machine's uptime couldn't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UptimeError {
    /// The command didn't finish in time.
    TimedOut,
    /// The command printed something other than whole seconds.
    UnexpectedOutput,
    /// ssh or the command failed; a brief reason, such as an unauthorized key.
    Failed(String),
}

impl fmt::Display for UptimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UptimeError::TimedOut => f.write_str("timed out"),
            UptimeError::UnexpectedOutput => f.write_str("unexpected output"),
            UptimeError::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for UptimeError {}

impl From<CaptureError> for UptimeError {
    fn from(e: CaptureError) -> Self {
        match e {
            CaptureError::TimedOut => UptimeError::TimedOut,
            CaptureError::Failed(reason) => UptimeError::Failed(reason),
        }
    }
}

pub fn remote(program: &str, alias: &str, ssh: &Ssh) -> Result<Duration, UptimeError> {
    remote_with(
        &SshConfig::default().with_program(program),
        alias,
        ssh,
        None,
        TIMEOUT,
    )
}

/// Reads the uptime over SSH, connecting to `endpoint` if given.
pub fn remote_with(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    endpoint: Option<SocketAddr>,
    timeout: Duration,
) -> Result<Duration, UptimeError> {
    parse(&ssh::capture(
        config, alias, ssh, ssh.uptime, endpoint, timeout,
    )?)
}

pub fn local(command: Remote) -> Result<Duration, UptimeError> {
    local_within(command, TIMEOUT)
}

pub fn local_within(command: Remote, timeout: Duration) -> Result<Duration, UptimeError> {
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

/// Whole seconds on the last line, after any login banner.
fn parse(stdout: &str) -> Result<Duration, UptimeError> {
    last_line(stdout)
        .and_then(|line| line.parse().ok())
        .map(Duration::from_secs)
        .ok_or(UptimeError::UnexpectedOutput)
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
    fn parses_whole_seconds_after_any_banner() {
        assert_eq!(parse("269015\n"), Ok(Duration::from_secs(269_015)));
        assert_eq!(
            parse("Welcome to calcifer\r\n272574\r\n\r\n"),
            Ok(Duration::from_secs(272_574))
        );
        for bad in ["", "269015.84 7403240.31", "up 3 days"] {
            assert_eq!(parse(bad), Err(UptimeError::UnexpectedOutput), "{bad:?}");
        }
    }

    /// Runs the shipped command for this OS: PowerShell on Windows, the
    /// sysctl/awk pipeline on macOS and /proc/uptime on Linux.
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
            up > Duration::ZERO && up < Duration::from_secs(10 * 365 * 86_400),
            "{up:?}"
        );
    }
}
