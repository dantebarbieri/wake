use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::process::Command;
use std::time::Duration;

use crate::machine::{Machine, Readiness};
use crate::presets::{Mode, Sleep, Ssh, LAN_BROADCAST, WOL_PORT};
use crate::sleep_check::{self, Observation};
use crate::ssh::{self, Outcome, SshConfig};
use crate::{format_secs, net};

/// Whether and how [`wake`] asks a machine's BMC to power it on.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum Ipmi {
    /// Like the `wake` tool: use `WAKE_IPMI_USER` and `IPMI_PASSWORD` if set.
    #[default]
    FromEnv,
    Credentials {
        user: String,
        password: String,
    },
    Off,
}

impl fmt::Debug for Ipmi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ipmi::FromEnv => f.write_str("FromEnv"),
            Ipmi::Credentials { user, .. } => f
                .debug_struct("Credentials")
                .field("user", user)
                .field("password", &"<redacted>")
                .finish(),
            Ipmi::Off => f.write_str("Off"),
        }
    }
}

/// How [`wake`] wakes a machine. The defaults match `wake <name> -W`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeOptions {
    /// Where to send the magic packet; the LAN broadcast address by default.
    pub broadcast: Ipv4Addr,
    pub port: u16,
    /// Send even if the machine already answers.
    pub force: bool,
    /// How long to check whether it's already awake; 800 ms by default.
    pub precheck_timeout: Duration,
    pub ipmi: Ipmi,
    /// Wait this long for the machine to answer, resending the magic packet
    /// every two seconds. `None`, the default, returns once it's sent.
    pub wait: Option<Duration>,
}

impl Default for WakeOptions {
    fn default() -> Self {
        WakeOptions {
            broadcast: LAN_BROADCAST,
            port: WOL_PORT,
            force: false,
            precheck_timeout: Duration::from_millis(800),
            ipmi: Ipmi::default(),
            wait: None,
        }
    }
}

/// What became of a BMC power-on request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpmiOutcome {
    /// The machine has no BMC, IPMI is off, or the machine was already awake.
    NotAttempted,
    /// `WAKE_IPMI_USER` isn't set.
    NotConfigured,
    /// `WAKE_IPMI_USER` is set but `IPMI_PASSWORD` isn't.
    MissingPassword,
    /// `ipmitool` isn't installed.
    NotInstalled,
    Requested,
    /// `ipmitool` failed; its error.
    Failed(String),
}

/// A machine that was awake or was sent a magic packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeReport {
    pub machine: Machine,
    /// It answered before anything was sent, so nothing was.
    pub already_awake: bool,
    /// Where the magic packets went, unless it was already awake.
    pub sent_to: Option<SocketAddrV4>,
    pub ipmi: IpmiOutcome,
    /// How long it took to answer, when [`WakeOptions::wait`] is set.
    pub awake_after: Option<Duration>,
}

/// Why [`wake`] failed.
#[derive(Debug)]
pub enum WakeError {
    /// The machine is the one running the library, so it's already awake.
    ThisMachine(Machine),
    /// A magic packet couldn't be sent.
    Send {
        dest: SocketAddrV4,
        error: io::Error,
    },
    /// The machine didn't answer within [`WakeOptions::wait`].
    NoAnswer {
        readiness: Readiness,
        waited: Duration,
        /// The last connection error, such as `connection refused`.
        last_error: String,
        ipmi: IpmiOutcome,
    },
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WakeError::ThisMachine(m) => write!(f, "{} is this machine", m.id()),
            WakeError::Send { dest, error } => write!(f, "couldn't send to {dest}: {error}"),
            WakeError::NoAnswer {
                readiness,
                waited,
                last_error,
                ..
            } => write!(
                f,
                "no answer from {} on {} within {} ({last_error})",
                readiness.service,
                readiness.addr,
                format_secs(*waited)
            ),
        }
    }
}

impl std::error::Error for WakeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WakeError::Send { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Wakes a machine: checks whether it's already up, sends a magic packet to
/// each of its MACs, asks its BMC to power it on if it has one, and waits if
/// asked to.
pub fn wake(machine: Machine, options: &WakeOptions) -> Result<WakeReport, WakeError> {
    if machine.is_this_machine() {
        return Err(WakeError::ThisMachine(machine));
    }
    let readiness = machine.readiness();
    if !options.force && net::probe(readiness.addr, options.precheck_timeout).is_ok() {
        return Ok(WakeReport {
            machine,
            already_awake: true,
            sent_to: None,
            ipmi: IpmiOutcome::NotAttempted,
            awake_after: None,
        });
    }
    let dest = SocketAddrV4::new(options.broadcast, options.port);
    for mac in machine.macs() {
        net::send_magic_packet(mac, dest).map_err(|error| WakeError::Send { dest, error })?;
    }
    let ipmi = match machine.bmc() {
        Some(bmc) => ipmi_power_on(bmc, &options.ipmi),
        None => IpmiOutcome::NotAttempted,
    };
    let awake_after = match options.wait {
        None => None,
        Some(wait) => Some(
            net::wait_until_up(readiness.addr, wait, || {
                for mac in machine.macs() {
                    let _ = net::send_magic_packet(mac, dest);
                }
            })
            .map_err(|last_error| WakeError::NoAnswer {
                readiness,
                waited: wait,
                last_error,
                ipmi: ipmi.clone(),
            })?,
        ),
    };
    Ok(WakeReport {
        machine,
        already_awake: false,
        sent_to: Some(dest),
        ipmi,
        awake_after,
    })
}

fn ipmi_power_on(bmc: Ipv4Addr, ipmi: &Ipmi) -> IpmiOutcome {
    let (user, password) = match ipmi {
        Ipmi::Off => return IpmiOutcome::NotAttempted,
        Ipmi::FromEnv => {
            let Ok(user) = std::env::var("WAKE_IPMI_USER") else {
                return IpmiOutcome::NotConfigured;
            };
            if std::env::var_os("IPMI_PASSWORD").is_none() {
                return IpmiOutcome::MissingPassword;
            }
            (user, None)
        }
        Ipmi::Credentials { user, password } => (user.clone(), Some(password)),
    };
    let mut command = Command::new("ipmitool");
    // -E reads the password from IPMI_PASSWORD, keeping it off the command line.
    command.args([
        "-I",
        "lanplus",
        "-H",
        &bmc.to_string(),
        "-U",
        &user,
        "-E",
        "chassis",
        "power",
        "on",
    ]);
    if let Some(password) = password {
        command.env("IPMI_PASSWORD", password);
    }
    match command.output() {
        Ok(o) if o.status.success() => IpmiOutcome::Requested,
        Ok(o) => IpmiOutcome::Failed(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => IpmiOutcome::NotInstalled,
        Err(e) => IpmiOutcome::Failed(e.to_string()),
    }
}

/// How [`sleep`] asks a machine to sleep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepOptions {
    /// After the request is accepted, watch for SSH to stay unreachable for
    /// 5 s, for up to 15 s (30 s for hibernation). On by default; skipped for
    /// the machine running the library.
    pub verify: bool,
    pub ssh: SshConfig,
}

impl Default for SleepOptions {
    fn default() -> Self {
        SleepOptions {
            verify: true,
            ssh: SshConfig::default(),
        }
    }
}

/// A sleep request the machine accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepReport {
    pub machine: Machine,
    pub mode: Mode,
    /// SSH stayed unreachable afterwards, as sleep would make it. `false`
    /// when verification was skipped.
    pub confirmed: bool,
}

/// Why [`sleep`] failed. Its message matches `wake <name> --sleep`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SleepError {
    /// wake can't put this machine to sleep; see [`Machine::can_sleep`].
    NotSupported(Machine),
    /// The command never ran: ssh is missing, the machine is unreachable,
    /// the key isn't authorized, or similar.
    NotSent { mode: Mode, reason: String },
    /// The command ran and refused, such as when Steam isn't running.
    Failed { mode: Mode, reason: Option<String> },
    /// ssh ended without the command's exit status.
    Unconfirmed { mode: Mode, reason: Option<String> },
    /// The request was accepted but SSH still answered at the end.
    StillReachable { mode: Mode, waited: Duration },
    /// The request was accepted but SSH didn't stay unreachable for 5 s.
    BriefLoss { mode: Mode },
}

impl fmt::Display for SleepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = |f: &mut fmt::Formatter<'_>, mode: &Mode, what, reason: Option<&String>| {
            write!(f, "{} request {what}", mode.verb())?;
            match reason {
                Some(reason) => write!(f, " · {reason}"),
                None => Ok(()),
            }
        };
        match self {
            SleepError::NotSupported(m) => {
                write!(f, "`{}` can't be put to sleep by wake", m.id())
            }
            SleepError::NotSent { mode, reason } => request(f, mode, "not sent", Some(reason)),
            SleepError::Failed { mode, reason } => request(f, mode, "failed", reason.as_ref()),
            SleepError::Unconfirmed { mode, reason } => {
                request(f, mode, "unconfirmed", reason.as_ref())
            }
            SleepError::StillReachable { mode, waited } => write!(
                f,
                "{} not confirmed · SSH still answers after {}",
                mode.noun(),
                format_secs(*waited)
            ),
            SleepError::BriefLoss { mode } => write!(
                f,
                "{} not confirmed · SSH didn't stay unreachable for 5s",
                mode.noun()
            ),
        }
    }
}

impl std::error::Error for SleepError {}

/// Asks a machine to sleep (Totoro hibernates) over SSH, then, unless
/// [`SleepOptions::verify`] is off, checks that SSH goes and stays offline.
/// Blocks for up to about 45 s.
pub fn sleep(machine: Machine, options: &SleepOptions) -> Result<SleepReport, SleepError> {
    let preset = machine.preset;
    let (Some(ssh), Some(sleep)) = (&preset.ssh, &preset.sleep) else {
        return Err(SleepError::NotSupported(machine));
    };
    // A machine can't watch itself go offline.
    let verify = options.verify && !machine.is_this_machine();
    let endpoint = dispatch_sleep(
        &options.ssh,
        machine.id(),
        ssh,
        sleep,
        verify,
        true,
        Some(machine.ip()),
    )?;
    let confirmed = match endpoint {
        Some(addr) => {
            confirm_sleep(addr, sleep.mode)?;
            true
        }
        None => false,
    };
    Ok(SleepReport {
        machine,
        mode: sleep.mode,
        confirmed,
    })
}

/// Sends the sleep request. With `verify`, first finds the endpoint that
/// answers, connects to exactly it and returns it for [`confirm_sleep`].
/// `fallback` is the LAN address to use when the SSH host name doesn't resolve.
pub fn dispatch_sleep(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    sleep: &Sleep,
    verify: bool,
    batch: bool,
    fallback: Option<Ipv4Addr>,
) -> Result<Option<SocketAddr>, SleepError> {
    let mode = sleep.mode;
    let not_sent = |reason| SleepError::NotSent { mode, reason };
    let endpoint = if verify {
        // Local before remote, so a missing ssh isn't reported as a network problem.
        ssh::installed(&config.program).map_err(not_sent)?;
        Some(sleep_check::reachable_endpoint(ssh.host, ssh.port, fallback).map_err(not_sent)?)
    } else {
        fallback.and_then(|ip| ssh::fallback_endpoint(ssh, ip))
    };
    match ssh::run(config, alias, ssh, sleep.command, endpoint, batch) {
        Outcome::Accepted => Ok(endpoint.filter(|_| verify)),
        Outcome::NotSent(reason) => Err(not_sent(reason)),
        Outcome::Failed(reason) => Err(SleepError::Failed { mode, reason }),
        // No remote exit status: later loss of connectivity cannot prove dispatch.
        Outcome::Unconfirmed(reason) => Err(SleepError::Unconfirmed { mode, reason }),
    }
}

/// Watches `addr` after an accepted request until SSH stays offline for 5 s.
pub fn confirm_sleep(addr: SocketAddr, mode: Mode) -> Result<(), SleepError> {
    let window = mode.window();
    match sleep_check::observe(addr, window) {
        Observation::SustainedLoss => Ok(()),
        Observation::StillReachable => Err(SleepError::StillReachable {
            mode,
            waited: window,
        }),
        Observation::BriefLoss => Err(SleepError::BriefLoss { mode }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_without_sleep_are_refused_before_ssh() {
        for id in ["no-face", "calcifer"] {
            let machine = crate::find(id).unwrap();
            let err = sleep(machine, &SleepOptions::default()).unwrap_err();
            assert_eq!(err, SleepError::NotSupported(machine));
            assert_eq!(
                err.to_string(),
                format!("`{id}` can't be put to sleep by wake")
            );
        }
    }

    #[test]
    fn ipmi_credentials_stay_out_of_debug_output() {
        let ipmi = Ipmi::Credentials {
            user: "admin".into(),
            password: "hunter2".into(),
        };
        let debug = format!("{ipmi:?}");
        assert!(
            debug.contains("admin") && !debug.contains("hunter2"),
            "{debug}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unresolvable_hosts_fall_back_to_the_lan_address_with_the_pinned_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args");
        let program = tmp.path().join("ssh");
        std::fs::write(
            &program,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let jiji = crate::find("jiji").unwrap().preset;
        let ssh = Ssh {
            host: "jiji.invalid",
            ..*jiji.ssh.as_ref().unwrap()
        };
        let config = SshConfig::default()
            .with_program(&program)
            .with_identity_file("/srv/wake/id_ed25519");
        let ip = Ipv4Addr::new(192, 0, 2, 9);
        let sent = dispatch_sleep(
            &config,
            "jiji",
            &ssh,
            jiji.sleep.as_ref().unwrap(),
            false,
            true,
            Some(ip),
        );
        assert_eq!(sent, Ok(None));
        let args = std::fs::read_to_string(&log).unwrap();
        let args: Vec<_> = args.lines().collect();
        for pair in [
            ["-o", "BatchMode=yes"],
            ["-o", "Hostname=192.0.2.9"],
            ["-o", "HostKeyAlias=jiji"],
            ["-i", "/srv/wake/id_ed25519"],
            ["-o", "IdentitiesOnly=yes"],
        ] {
            assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
        }
        assert_eq!(args[args.len() - 2], "jiji.invalid");
    }
}
