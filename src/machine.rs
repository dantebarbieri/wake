use std::collections::HashSet;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};

use crate::presets::{self, Kind, Mode, Os, Preset, Ssh, PRESETS};

/// A machine wake knows about. Cheap to copy; it refers to a built-in preset.
#[derive(Clone, Copy)]
pub struct Machine {
    pub(crate) preset: &'static Preset,
}

/// The TCP port that answers once a machine is usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Readiness {
    pub addr: SocketAddrV4,
    /// What answers there, such as `SSH` or `RDP`.
    pub service: &'static str,
}

/// Where wake reaches a machine over SSH, for its uptime and sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SshTarget {
    /// A name that resolves both at home and over Tailscale.
    pub host: &'static str,
    pub user: &'static str,
    pub port: u16,
}

impl SshTarget {
    pub(crate) fn of(ssh: &Ssh) -> Self {
        SshTarget {
            host: ssh.host,
            user: ssh.user,
            port: ssh.port,
        }
    }
}

impl Machine {
    /// The stable, lowercase id, such as `totoro` or `no-face`.
    pub fn id(&self) -> &'static str {
        self.preset.name
    }

    /// The name to show people, such as `Totoro` or `No-Face`.
    pub fn display_name(&self) -> &'static str {
        self.preset.display_name
    }

    /// A one-line description with caveats, as `wake list` shows it, such as
    /// `Windows desktop (wired Ethernet must be plugged in)`.
    pub fn description(&self) -> &'static str {
        self.preset.description
    }

    /// A few words, such as `Windows desktop` or `Mac Studio`.
    pub fn short_description(&self) -> &'static str {
        self.preset.short_description
    }

    /// What sort of machine it is, for choosing an icon.
    pub fn kind(&self) -> Kind {
        self.preset.kind
    }

    /// Other names [`find`] accepts.
    pub fn aliases(&self) -> &'static [&'static str] {
        self.preset.aliases
    }

    /// The MAC of every interface that receives a magic packet.
    pub fn macs(&self) -> &'static [[u8; 6]] {
        self.preset.macs
    }

    /// The machine's LAN address.
    pub fn ip(&self) -> Ipv4Addr {
        self.preset.ip
    }

    pub fn os(&self) -> Os {
        self.preset.os
    }

    /// How [`status`](crate::status) decides the machine is awake.
    pub fn readiness(&self) -> Readiness {
        Readiness {
            addr: SocketAddrV4::new(self.preset.ip, self.preset.check.0),
            service: self.preset.check.1,
        }
    }

    /// Where the machine is reached over SSH, if it is.
    pub fn ssh(&self) -> Option<SshTarget> {
        self.preset.ssh.as_ref().map(SshTarget::of)
    }

    /// Whether [`status`](crate::status) can read its uptime.
    pub fn has_uptime(&self) -> bool {
        self.preset.ssh.is_some()
    }

    /// What [`sleep`](crate::sleep) asks for, or `None` if it can't.
    pub fn sleep_mode(&self) -> Option<Mode> {
        self.preset.ssh.as_ref()?;
        self.preset.sleep.as_ref().map(|s| s.mode)
    }

    pub fn can_sleep(&self) -> bool {
        self.sleep_mode().is_some()
    }

    /// The BMC that [`wake`](crate::wake) also asks to power it on over IPMI.
    pub fn bmc(&self) -> Option<Ipv4Addr> {
        self.preset.bmc
    }

    /// What to check when the machine doesn't wake.
    pub fn hint(&self) -> &'static str {
        self.preset.hint
    }

    /// Whether this is the machine running the library.
    pub fn is_this_machine(&self) -> bool {
        self.is_local(&crate::net::local_macs())
    }

    pub(crate) fn is_local(&self, local: &HashSet<[u8; 6]>) -> bool {
        self.preset.macs.iter().any(|m| local.contains(m))
    }
}

impl fmt::Debug for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Machine").field(&self.id()).finish()
    }
}

impl fmt::Display for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

impl PartialEq for Machine {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl Eq for Machine {}

impl std::hash::Hash for Machine {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id().hash(state);
    }
}

/// Every machine, in wake's order: Totoro, No-Face, Calcifer, Jiji.
pub fn machines() -> impl ExactSizeIterator<Item = Machine> + Clone {
    PRESETS.iter().map(|preset| Machine { preset })
}

/// The machine with this id, alias or MAC address, ignoring case.
pub fn find(name: &str) -> Option<Machine> {
    presets::find(name)
        .or_else(|| {
            let mac = presets::parse_mac(name).ok()?;
            PRESETS.iter().find(|p| p.macs.contains(&mac))
        })
        .map(|preset| Machine { preset })
}

/// The machine running the library, if it's one wake knows.
pub fn this_machine() -> Option<Machine> {
    let local = crate::net::local_macs();
    machines().find(|m| m.is_local(&local))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_machines_by_id_alias_or_mac() {
        for name in ["totoro", "PC", "74-56-3c-b4-f5-4e"] {
            assert_eq!(find(name).unwrap().id(), "totoro", "{name}");
        }
        assert_eq!(find("9C:6B:00:45:2B:C1").unwrap().id(), "calcifer");
        assert!(find("02:11:22:33:44:55").is_none());
        assert!(find("toaster").is_none());
    }

    #[test]
    fn describes_each_machine() {
        let summary: Vec<_> = machines()
            .map(|m| {
                (
                    m.id(),
                    m.display_name(),
                    m.short_description(),
                    m.kind(),
                    m.os(),
                    m.readiness().service,
                    m.sleep_mode(),
                    m.bmc().is_some(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "totoro",
                    "Totoro",
                    "Windows desktop",
                    Kind::Desktop,
                    Os::Windows,
                    "RDP",
                    Some(Mode::Hibernate),
                    false
                ),
                (
                    "no-face",
                    "No-Face",
                    "Mac Studio",
                    Kind::Mac,
                    Os::MacOs,
                    "SSH",
                    None,
                    false
                ),
                (
                    "calcifer",
                    "Calcifer",
                    "Home server",
                    Kind::Server,
                    Os::Linux,
                    "SSH",
                    None,
                    true
                ),
                (
                    "jiji",
                    "Jiji",
                    "Steam Machine",
                    Kind::Console,
                    Os::Linux,
                    "SSH",
                    Some(Mode::Sleep),
                    false
                ),
            ]
        );
        let calcifer = find("calcifer").unwrap();
        assert_eq!(
            calcifer.ssh(),
            Some(SshTarget {
                host: "calcifer.home.arpa",
                user: "danteb",
                port: 28
            })
        );
        assert_eq!(calcifer.readiness().addr.to_string(), "192.168.50.100:28");
    }

    #[test]
    fn library_types_are_thread_safe() {
        fn send_sync<T: Send + Sync + 'static>() {}
        send_sync::<Machine>();
        send_sync::<crate::Status>();
        send_sync::<crate::StatusOptions>();
        send_sync::<crate::WakeOptions>();
        send_sync::<crate::WakeTarget>();
        send_sync::<crate::WakeEvent>();
        send_sync::<crate::StatusEvent>();
        send_sync::<crate::SleepEvent>();
        send_sync::<crate::WakeReport>();
        send_sync::<crate::WakeError>();
        send_sync::<crate::SleepOptions>();
        send_sync::<crate::SleepReport>();
        send_sync::<crate::SleepError>();
    }
}
