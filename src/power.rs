use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::machine::{Machine, Readiness, SshTarget};
use crate::presets::{format_mac, Mode, Sleep, Ssh, LAN_BROADCAST, WOL_PORT};
use crate::sleep_check::{self, Observation};
use crate::ssh::{self, Outcome, SshConfig};
use crate::uptime::{self, Uptime, UptimeError};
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

/// The IPMI privilege level `wake` asks the BMC for (`ipmitool -L`).
/// `chassis power on` needs [`Operator`](IpmiPrivilege::Operator), which
/// also works for administrator accounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum IpmiPrivilege {
    Callback,
    User,
    #[default]
    Operator,
    Administrator,
}

impl IpmiPrivilege {
    /// The name `ipmitool -L` takes, like `OPERATOR`.
    pub fn as_str(self) -> &'static str {
        match self {
            IpmiPrivilege::Callback => "CALLBACK",
            IpmiPrivilege::User => "USER",
            IpmiPrivilege::Operator => "OPERATOR",
            IpmiPrivilege::Administrator => "ADMINISTRATOR",
        }
    }
}

impl fmt::Display for IpmiPrivilege {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for IpmiPrivilege {
    type Err = String;

    /// Parses a level case-insensitively; `ADMIN` means `ADMINISTRATOR`.
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_uppercase().as_str() {
            "CALLBACK" => Ok(IpmiPrivilege::Callback),
            "USER" => Ok(IpmiPrivilege::User),
            "OPERATOR" => Ok(IpmiPrivilege::Operator),
            "ADMINISTRATOR" | "ADMIN" => Ok(IpmiPrivilege::Administrator),
            _ => Err(format!(
                "unknown IPMI privilege `{s}` (use CALLBACK, USER, OPERATOR or ADMINISTRATOR)"
            )),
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
    /// The privilege level to request from the BMC. `None`, the default, uses
    /// `WAKE_IPMI_PRIVILEGE` if set, else [`IpmiPrivilege::Operator`].
    pub ipmi_privilege: Option<IpmiPrivilege>,
    /// Wait this long for the machine to answer, resending the magic packet
    /// every two seconds. `None`, the default, returns once it's sent.
    pub wait: Option<Duration>,
    /// Read the uptime of a machine that's already awake; off by default.
    pub uptime: bool,
    /// How to reach the machine over SSH for its uptime.
    pub ssh: SshConfig,
}

impl Default for WakeOptions {
    fn default() -> Self {
        WakeOptions {
            broadcast: LAN_BROADCAST,
            port: WOL_PORT,
            force: false,
            precheck_timeout: Duration::from_millis(800),
            ipmi: Ipmi::default(),
            ipmi_privilege: None,
            wait: None,
            uptime: false,
            ssh: SshConfig::default(),
        }
    }
}

/// Something [`wake_with`] can wake: a known machine, or any MAC address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeTarget {
    /// The machine's id, or the MAC address as `AA:BB:CC:DD:EE:FF`.
    pub name: String,
    /// The known machine, if it is one.
    pub machine: Option<Machine>,
    /// Each MAC gets a magic packet.
    pub macs: Vec<[u8; 6]>,
    /// The port that answers once it's awake. Without one, nothing checks
    /// whether it's already awake or waits for it.
    pub readiness: Option<Readiness>,
    /// A BMC to also ask to power it on over IPMI.
    pub bmc: Option<Ipv4Addr>,
}

impl WakeTarget {
    /// Any device, by MAC address. To wake a known machine by one of its
    /// MACs, use [`find`](crate::find) instead.
    pub fn mac(mac: [u8; 6]) -> Self {
        WakeTarget {
            name: format_mac(&mac),
            machine: None,
            macs: vec![mac],
            readiness: None,
            bmc: None,
        }
    }

    /// Checks and waits for this port instead.
    pub fn with_readiness(mut self, readiness: Readiness) -> Self {
        self.readiness = Some(readiness);
        self
    }
}

impl From<Machine> for WakeTarget {
    fn from(machine: Machine) -> Self {
        WakeTarget {
            name: machine.id().into(),
            machine: Some(machine),
            macs: machine.macs().to_vec(),
            readiness: Some(machine.readiness()),
            bmc: machine.bmc(),
        }
    }
}

/// What [`wake_with`] is doing, as it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WakeEvent {
    /// Checking whether it's already awake.
    Checking(Readiness),
    /// It's already awake; reading its uptime.
    ReadingUptime(SshTarget),
    /// The magic packets went out.
    Sent { dest: SocketAddrV4 },
    /// Running `ipmitool` to ask the BMC to power it on.
    RequestingIpmi { bmc: Ipv4Addr },
    /// What became of the BMC request, for targets with a BMC.
    Ipmi(IpmiOutcome),
    /// Waiting for it to answer.
    Waiting(Readiness),
    /// Still waiting; the magic packets went out again.
    Resent { elapsed: Duration },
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
    /// The known machine; `None` for a [`WakeTarget::mac`].
    pub machine: Option<Machine>,
    /// It answered before anything was sent, so nothing was.
    pub already_awake: bool,
    /// Its uptime, when it was already awake and [`WakeOptions::uptime`] is on.
    pub uptime: Option<Result<Uptime, UptimeError>>,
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
    wake_with(&machine.into(), options, |_| {})
}

/// Like [`wake`], for any target, calling `progress` as it goes.
pub fn wake_with(
    target: &WakeTarget,
    options: &WakeOptions,
    mut progress: impl FnMut(WakeEvent),
) -> Result<WakeReport, WakeError> {
    if let Some(machine) = target.machine.filter(|m| m.is_this_machine()) {
        return Err(WakeError::ThisMachine(machine));
    }
    if let (Some(readiness), false) = (target.readiness, options.force) {
        progress(WakeEvent::Checking(readiness));
        if net::probe(readiness.addr, options.precheck_timeout).is_ok() {
            let uptime = match target.machine {
                Some(m) if options.uptime => m.preset.ssh.as_ref().map(|ssh| {
                    progress(WakeEvent::ReadingUptime(SshTarget::of(ssh)));
                    let endpoint = options.ssh.endpoint(ssh, m.ip());
                    uptime::remote_with(&options.ssh, m.id(), ssh, endpoint, uptime::TIMEOUT)
                }),
                _ => None,
            };
            return Ok(WakeReport {
                machine: target.machine,
                already_awake: true,
                uptime,
                sent_to: None,
                ipmi: IpmiOutcome::NotAttempted,
                awake_after: None,
            });
        }
    }
    let dest = SocketAddrV4::new(options.broadcast, options.port);
    for mac in &target.macs {
        net::send_magic_packet(mac, dest).map_err(|error| WakeError::Send { dest, error })?;
    }
    progress(WakeEvent::Sent { dest });
    let ipmi = match target.bmc {
        Some(bmc) => {
            let outcome = ipmi_power_on(bmc, &options.ipmi, options.ipmi_privilege, &mut progress);
            progress(WakeEvent::Ipmi(outcome.clone()));
            outcome
        }
        None => IpmiOutcome::NotAttempted,
    };
    let awake_after = match (target.readiness, options.wait) {
        (Some(readiness), Some(wait)) => {
            progress(WakeEvent::Waiting(readiness));
            let start = Instant::now();
            let answered = net::wait_until_up(readiness.addr, wait, || {
                for mac in &target.macs {
                    // The first burst went out; retries are best-effort for each MAC.
                    let _ = net::send_magic_packet(mac, dest);
                }
                progress(WakeEvent::Resent {
                    elapsed: start.elapsed(),
                });
            });
            Some(answered.map_err(|last_error| WakeError::NoAnswer {
                readiness,
                waited: wait,
                last_error,
                ipmi: ipmi.clone(),
            })?)
        }
        _ => None,
    };
    Ok(WakeReport {
        machine: target.machine,
        already_awake: false,
        uptime: None,
        sent_to: Some(dest),
        ipmi,
        awake_after,
    })
}

/// `privilege`, else `WAKE_IPMI_PRIVILEGE` (`env`), else Operator.
fn ipmi_privilege(
    privilege: Option<IpmiPrivilege>,
    env: Option<std::ffi::OsString>,
) -> Result<IpmiPrivilege, String> {
    match (privilege, env) {
        (Some(p), _) => Ok(p),
        (None, Some(v)) => v
            .to_str()
            .ok_or_else(|| "WAKE_IPMI_PRIVILEGE isn't valid UTF-8".to_string())?
            .parse()
            .map_err(|e| format!("WAKE_IPMI_PRIVILEGE: {e}")),
        (None, None) => Ok(IpmiPrivilege::default()),
    }
}

fn ipmitool_args(bmc: Ipv4Addr, user: &str, privilege: IpmiPrivilege) -> Vec<String> {
    // -E reads the password from IPMI_PASSWORD, keeping it off the command line.
    [
        "-I",
        "lanplus",
        "-H",
        &bmc.to_string(),
        "-U",
        user,
        "-E",
        "-L",
        privilege.as_str(),
        "chassis",
        "power",
        "on",
    ]
    .map(String::from)
    .to_vec()
}

fn ipmi_power_on(
    bmc: Ipv4Addr,
    ipmi: &Ipmi,
    privilege: Option<IpmiPrivilege>,
    progress: &mut impl FnMut(WakeEvent),
) -> IpmiOutcome {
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
    let privilege = match ipmi_privilege(privilege, std::env::var_os("WAKE_IPMI_PRIVILEGE")) {
        Ok(p) => p,
        Err(e) => return IpmiOutcome::Failed(e),
    };
    progress(WakeEvent::RequestingIpmi { bmc });
    let mut command = Command::new("ipmitool");
    command.args(ipmitool_args(bmc, &user, privilege));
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

/// What [`sleep_with`] is doing, as it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SleepEvent {
    /// Sending the request over SSH.
    Requesting {
        ssh: SshTarget,
        mode: Mode,
        /// It's the machine running the library, so nothing will verify it.
        this_machine: bool,
    },
    /// The request was accepted; watching SSH on `addr` stay offline.
    Verifying { addr: SocketAddr, mode: Mode },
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
    sleep_with(machine, options, |_| {})
}

/// Like [`sleep`], calling `progress` as it goes.
pub fn sleep_with(
    machine: Machine,
    options: &SleepOptions,
    mut progress: impl FnMut(SleepEvent),
) -> Result<SleepReport, SleepError> {
    let preset = machine.preset;
    let (Some(ssh), Some(sleep)) = (&preset.ssh, &preset.sleep) else {
        return Err(SleepError::NotSupported(machine));
    };
    let confirmed = request(
        machine.id(),
        ssh,
        sleep,
        machine.ip(),
        machine.is_this_machine(),
        options,
        &mut progress,
    )?;
    Ok(SleepReport {
        machine,
        mode: sleep.mode,
        confirmed,
    })
}

/// Sends the request and, if verifying, confirms it; whether it confirmed.
fn request(
    alias: &str,
    ssh: &Ssh,
    sleep: &Sleep,
    ip: Ipv4Addr,
    this_machine: bool,
    options: &SleepOptions,
    progress: &mut dyn FnMut(SleepEvent),
) -> Result<bool, SleepError> {
    let mode = sleep.mode;
    progress(SleepEvent::Requesting {
        ssh: SshTarget::of(ssh),
        mode,
        this_machine,
    });
    // A machine can't watch itself go offline.
    let verify = options.verify && !this_machine;
    match dispatch(&options.ssh, alias, ssh, sleep, verify, ip)? {
        Some(addr) => {
            progress(SleepEvent::Verifying { addr, mode });
            confirm(addr, mode)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Sends the sleep request. With `verify`, first finds the endpoint that
/// answers, connects to exactly it and returns it for [`confirm`].
fn dispatch(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    sleep: &Sleep,
    verify: bool,
    ip: Ipv4Addr,
) -> Result<Option<SocketAddr>, SleepError> {
    let mode = sleep.mode;
    let not_sent = |reason| SleepError::NotSent { mode, reason };
    let endpoint = if verify {
        // Local before remote, so a missing ssh isn't reported as a network problem.
        ssh::installed(&config.program).map_err(not_sent)?;
        let fallback = config.lan_fallback.then_some(ip);
        Some(sleep_check::reachable_endpoint(ssh.host, ssh.port, fallback).map_err(not_sent)?)
    } else {
        config.endpoint(ssh, ip)
    };
    match ssh::run(config, alias, ssh, sleep.command, endpoint) {
        Outcome::Accepted => Ok(endpoint.filter(|_| verify)),
        Outcome::NotSent(reason) => Err(not_sent(reason)),
        Outcome::Failed(reason) => Err(SleepError::Failed { mode, reason }),
        // No remote exit status: later loss of connectivity cannot prove dispatch.
        Outcome::Unconfirmed(reason) => Err(SleepError::Unconfirmed { mode, reason }),
    }
}

/// Watches `addr` after an accepted request until SSH stays offline for 5 s.
fn confirm(addr: SocketAddr, mode: Mode) -> Result<(), SleepError> {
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
    fn ipmitool_asks_for_operator_unless_told_otherwise() {
        let bmc = Ipv4Addr::new(192, 168, 50, 50);
        let level = |p, env: Option<&str>| ipmi_privilege(p, env.map(Into::into));
        assert_eq!(level(None, None), Ok(IpmiPrivilege::Operator));
        assert_eq!(level(None, Some("admin")), Ok(IpmiPrivilege::Administrator));
        assert_eq!(
            level(Some(IpmiPrivilege::User), Some("ADMINISTRATOR")),
            Ok(IpmiPrivilege::User)
        );
        assert!(level(None, Some("root"))
            .unwrap_err()
            .starts_with("WAKE_IPMI_PRIVILEGE: "));
        let args = ipmitool_args(bmc, "wake", IpmiPrivilege::Operator);
        assert_eq!(
            args.join(" "),
            "-I lanplus -H 192.168.50.50 -U wake -E -L OPERATOR chassis power on"
        );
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

    #[test]
    fn a_mac_target_is_sent_its_packets_without_checks() {
        use std::net::UdpSocket;

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let target = WakeTarget::mac(mac);
        assert_eq!(target.name, "02:11:22:33:44:55");
        let options = WakeOptions {
            broadcast: Ipv4Addr::LOCALHOST,
            port: receiver.local_addr().unwrap().port(),
            wait: Some(Duration::from_secs(1)),
            ..WakeOptions::default()
        };
        let mut events = Vec::new();
        let report = wake_with(&target, &options, |e| events.push(e)).unwrap();
        let dest = SocketAddrV4::new(options.broadcast, options.port);
        assert_eq!(events, [WakeEvent::Sent { dest }]);
        assert_eq!(report.machine, None);
        assert_eq!(report.sent_to, Some(dest));
        assert_eq!(report.awake_after, None);
        let mut buf = [0u8; 200];
        let (len, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..len], &net::magic_packet(&mac));
    }

    #[test]
    fn wake_reports_its_steps_and_waits_for_the_readiness_port() {
        use std::net::{TcpListener, UdpSocket};

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let readiness = Readiness {
            addr,
            service: "port",
        };
        let target = WakeTarget::mac([0x02, 0, 0, 0, 0, 1]).with_readiness(readiness);
        let options = WakeOptions {
            broadcast: Ipv4Addr::LOCALHOST,
            port: receiver.local_addr().unwrap().port(),
            wait: Some(Duration::from_secs(2)),
            ..WakeOptions::default()
        };
        let mut events = Vec::new();
        let report = wake_with(&target, &options, |e| events.push(e)).unwrap();
        assert!(report.already_awake && report.sent_to.is_none());
        assert_eq!(events, [WakeEvent::Checking(readiness)]);

        events.clear();
        let forced = WakeOptions {
            force: true,
            ..options
        };
        let report = wake_with(&target, &forced, |e| events.push(e)).unwrap();
        let dest = SocketAddrV4::new(forced.broadcast, forced.port);
        assert_eq!(
            events,
            [WakeEvent::Sent { dest }, WakeEvent::Waiting(readiness)]
        );
        assert!(report.awake_after.is_some());

        drop(listener);
        let err = wake_with(
            &target,
            &WakeOptions {
                wait: Some(Duration::from_millis(500)),
                ..forced
            },
            |_| {},
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with(&format!("no answer from port on {addr} within 0.5s (")),
            "{err}"
        );
    }

    #[cfg(unix)]
    /// Runs `request` for Jiji's sleep command against `ssh`, the way the
    /// `wake` tool does: prompts allowed and no LAN fallback.
    fn request_sleep(program: &str, ssh: &Ssh, verify: bool) -> Result<bool, SleepError> {
        let jiji = crate::find("jiji").unwrap().preset;
        let options = SleepOptions {
            verify,
            ssh: SshConfig::default()
                .with_program(program)
                .with_batch_mode(false)
                .with_lan_fallback(false),
        };
        request(
            "jiji",
            ssh,
            jiji.sleep.as_ref().unwrap(),
            jiji.ip,
            false,
            &options,
            &mut |_| {},
        )
    }

    #[cfg(unix)]
    fn jiji_ssh(host: &'static str, port: u16) -> Ssh {
        Ssh {
            host,
            port,
            ..*crate::find("jiji").unwrap().preset.ssh.as_ref().unwrap()
        }
    }

    /// An executable shell script standing in for ssh, which `ssh -V` finds.
    #[cfg(unix)]
    fn fake_ssh(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = -V ] && exit 0\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn unverified_sleep_names_only_the_dispatch_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let unreachable = jiji_ssh("jiji.invalid", 22);
        let lost = fake_ssh(
            tmp.path(),
            "lost",
            "echo 'ssh: connection lost' >&2; exit 255",
        );
        let denied = fake_ssh(
            tmp.path(),
            "denied",
            "echo 'deck@jiji.invalid: Permission denied (publickey).' >&2; exit 255",
        );
        let steam = fake_ssh(
            tmp.path(),
            "steam",
            "echo 'Steam is not running or ready for deck' >&2; exit 1",
        );
        let killed = fake_ssh(tmp.path(), "killed", "kill -TERM $$");
        for (ssh, want) in [
            ("true", Ok(())),
            ("false", Err("sleep request failed")),
            (
                steam.as_str(),
                Err("sleep request failed · Steam is not running or ready for deck"),
            ),
            (lost.as_str(), Err("sleep request unconfirmed · connection lost")),
            (
                denied.as_str(),
                Err("sleep request not sent · this machine's SSH key isn't authorized for deck@jiji.invalid"),
            ),
            (killed.as_str(), Err("sleep request unconfirmed")),
            (
                "/nonexistent/ssh",
                Err("sleep request not sent · ssh isn't installed (install an OpenSSH client)"),
            ),
        ] {
            assert_eq!(
                request_sleep(ssh, &unreachable, false).map_err(|e| e.to_string()),
                want.map(|()| false).map_err(String::from),
                "{ssh}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn verified_sleep_reports_a_missing_ssh_before_the_network() {
        let unreachable = jiji_ssh("jiji.invalid", 22);
        assert_eq!(
            request_sleep("/nonexistent/ssh", &unreachable, true)
                .unwrap_err()
                .to_string(),
            "sleep request not sent · ssh isn't installed (install an OpenSSH client)"
        );
        assert_eq!(
            request_sleep("true", &unreachable, true)
                .unwrap_err()
                .to_string(),
            "sleep request not sent · can't resolve jiji.invalid"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verified_sleep_requires_a_baseline_and_dispatches_once_to_that_endpoint() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ssh = jiji_ssh("127.0.0.1", port);
        let jiji = crate::find("jiji").unwrap().preset;
        let command = ssh::command_line(jiji.sleep.as_ref().unwrap().command);
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args");
        let run = |status| {
            let program = fake_ssh(
                tmp.path(),
                "verify",
                &format!(
                    "printf '%s\\n' \"$@\" >> '{}'; exit {status}",
                    log.display()
                ),
            );
            request_sleep(&program, &ssh, true).unwrap_err().to_string()
        };
        for (status, error) in [
            (1, "sleep request failed"),
            (255, "sleep request unconfirmed"),
        ] {
            assert_eq!(run(status), error);
            let args = std::fs::read_to_string(&log).unwrap();
            let args: Vec<_> = args.lines().collect();
            assert!(args.contains(&"Hostname=127.0.0.1"));
            assert!(args.contains(&"HostKeyAlias=jiji"));
            assert!(!args.contains(&"BatchMode=yes"));
            assert!(args.windows(2).any(|w| w == ["-p", &port.to_string()]));
            assert_eq!(args.iter().filter(|a| **a == command).count(), 1);
            std::fs::remove_file(&log).unwrap();
        }
        drop(listener);
        assert!(run(0).starts_with("sleep request not sent · couldn't connect to 127.0.0.1:"));
        assert!(!log.exists());
    }

    #[test]
    #[cfg(unix)]
    fn accepted_sleep_checks_the_same_listener_until_it_stays_down() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ssh = jiji_ssh("127.0.0.1", listener.local_addr().unwrap().port());
        // Answer the baseline and one post-dispatch probe before going offline.
        let server = std::thread::spawn(move || {
            listener.accept().unwrap();
            listener.accept().unwrap();
        });
        assert_eq!(request_sleep("true", &ssh, true), Ok(true));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unresolvable_hosts_fall_back_to_the_lan_address_with_the_pinned_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args");
        let program = fake_ssh(
            tmp.path(),
            "ssh",
            &format!("printf '%s\\n' \"$@\" > '{}'", log.display()),
        );
        let jiji = crate::find("jiji").unwrap().preset;
        let ssh = jiji_ssh("jiji.invalid", 22);
        let config = SshConfig::default()
            .with_program(&program)
            .with_identity_file("/srv/wake/id_ed25519");
        let ip = Ipv4Addr::new(192, 0, 2, 9);
        let sent = dispatch(
            &config,
            "jiji",
            &ssh,
            jiji.sleep.as_ref().unwrap(),
            false,
            ip,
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
