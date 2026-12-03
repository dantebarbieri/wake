//! The machines in the house. MACs identify each wake-capable interface;
//! Jiji wakes from sleep over Wi-Fi, while the other presets use wired NICs.

use std::net::Ipv4Addr;
use std::time::Duration;

pub const LAN_BROADCAST: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 255);
pub const WOL_PORT: u16 = 9;

/// How `wake` reaches the machine over SSH, for its uptime and `--sleep`.
pub struct Ssh {
    /// A name that resolves both at home and over Tailscale, unlike `ip`.
    pub host: &'static str,
    pub user: &'static str,
    /// The SSH port, also used to check that the machine went offline.
    pub port: u16,
    /// The machine's public host key, as in known_hosts: `<type> <base64>`.
    pub host_key: &'static str,
    /// Prints the whole seconds since the machine booted.
    pub uptime: Remote,
}

/// How `wake <name> --sleep` asks the machine to sleep over SSH.
pub struct Sleep {
    pub mode: Mode,
    pub command: Remote,
}

/// The power state `--sleep` requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Sleep,
    Hibernate,
}

impl Mode {
    pub fn verb(self) -> &'static str {
        match self {
            Mode::Sleep => "sleep",
            Mode::Hibernate => "hibernate",
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Mode::Sleep => "sleep",
            Mode::Hibernate => "hibernation",
        }
    }

    /// How long to watch for SSH to go offline after the request is accepted.
    /// Hibernation first writes memory to disk, so it gets longer.
    pub fn window(self) -> Duration {
        match self {
            Mode::Sleep => Duration::from_secs(15),
            Mode::Hibernate => Duration::from_secs(30),
        }
    }
}

/// The command `--sleep` runs on the machine.
#[derive(Clone, Copy, Debug)]
pub enum Remote {
    /// A POSIX shell command line.
    Shell(&'static str),
    /// A Windows PowerShell script, sent encoded so any login shell passes it through intact.
    PowerShell(&'static str),
}

// Uptime commands print `<seconds since boot> <seconds since waking> boot|resume`,
// or only the first number when they can't tell when it last woke. They're
// computed on the machine, so clock skew between machines doesn't matter, and
// extend PATH so a service's minimal one works.

/// /proc/uptime counts time asleep. The kernel logs each resume from suspend
/// or hibernation; reading it needs journal access (wheel, adm or
/// systemd-journal), but a machine that never suspended doesn't need it.
const LINUX_UPTIME: Remote = Remote::Shell(
    "PATH=\"$PATH:/run/current-system/sw/bin:/usr/bin:/bin\"; \
     up=$(cut -d. -f1 /proc/uptime); now=$(date +%s); \
     r=$(journalctl -q -k -b -o short-unix --no-pager -g 'PM: (suspend|hibernation: hibernation) exit' 2>/dev/null | tail -n 1 | cut -d. -f1); \
     n=$(cat /sys/power/suspend_stats/success 2>/dev/null); \
     if [ -n \"$r\" ]; then echo \"$up $((now - r)) resume\"; \
     elif [ \"${n:-0}\" = 0 ]; then echo \"$up $up boot\"; \
     else echo \"$up\"; fi",
);

/// kern.waketime is zero until the Mac first wakes from sleep.
const MACOS_UPTIME: Remote = Remote::Shell(
    "/usr/sbin/sysctl -n kern.boottime kern.waketime | \
     /usr/bin/awk -v now=\"$(/bin/date +%s)\" \
     'NR == 1 { b = $4 + 0 } NR == 2 { w = $4 + 0 } \
     END { if (w > b) print now - b, now - w, \"resume\"; else print now - b, now - b, \"boot\" }'",
);

/// LastBootUpTime survives sleep, hibernation and Fast Startup. Kernel-Boot
/// event 27 gives the boot type (1 is Fast Startup, counted as a boot), and
/// Power-Troubleshooter event 1 marks each resume from sleep or hibernation,
/// logged once the clock is right again.
const WINDOWS_UPTIME: Remote = Remote::PowerShell(
    r#"$ProgressPreference = 'SilentlyContinue'
$now = Get-Date
$boot = (Get-CimInstance -ClassName Win32_OperatingSystem -Property LastBootUpTime).LastBootUpTime
$woke = $boot; $from = 'boot'
$events = @(Get-WinEvent -MaxEvents 20 -ErrorAction SilentlyContinue -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Power-Troubleshooter', 'Microsoft-Windows-Kernel-Boot'; Id = 1, 27 })
$resume = $events | Where-Object { $_.ProviderName -eq 'Microsoft-Windows-Power-Troubleshooter' -and $_.Id -eq 1 } | Select-Object -First 1
$start = $events | Where-Object { $_.ProviderName -eq 'Microsoft-Windows-Kernel-Boot' -and $_.Id -eq 27 } | Select-Object -First 1
if ($start -and $start.Properties[0].Value -eq 1 -and $start.TimeCreated -gt $boot -and -not ($resume -and $resume.TimeCreated -gt $start.TimeCreated.AddMinutes(2))) {
    $boot = $start.TimeCreated; $woke = $boot
} elseif ($resume -and $resume.TimeCreated -gt $boot) {
    $woke = $resume.TimeCreated; $from = 'resume'
}
'{0} {1} {2}' -f [long]($now - $boot).TotalSeconds, [long]($now - $woke).TotalSeconds, $from
"#,
);

/// Exits 1 with one line on stderr if Totoro can't hibernate. Otherwise it hands
/// `shutdown /h` to a detached process and exits 0.
const TOTORO_HIBERNATE: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
    Add-Type -Namespace Wake -Name Power -MemberDefinition '[DllImport("powrprof.dll")] public static extern bool IsPwrHibernateAllowed();'
    if (-not [Wake.Power]::IsPwrHibernateAllowed()) {
        throw 'hibernation is off (run powercfg /h on as administrator)'
    }
    # Detached and delayed, so ssh gets the exit status before the network goes down.
    Start-Process powershell.exe '-NoProfile -NonInteractive -Command Start-Sleep -Seconds 2; shutdown.exe /h' -WindowStyle Hidden
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
"#;

/// The operating system a preset runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Os {
    Windows,
    MacOs,
    /// Including SteamOS.
    Linux,
}

/// What sort of machine a preset is, for choosing an icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
    Desktop,
    Mac,
    Server,
    /// A games console, such as a Steam Machine.
    Console,
    Other,
}

pub struct Preset {
    pub name: &'static str,
    /// The name people call it, capitalized.
    pub display_name: &'static str,
    pub os: Os,
    pub kind: Kind,
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    /// A few words, without `description`'s caveats.
    pub short_description: &'static str,
    pub macs: &'static [[u8; 6]],
    pub ip: Ipv4Addr,
    /// TCP port that answers once the machine is usable, and its name.
    pub check: (u16, &'static str),
    /// BMC that can power the machine on over IPMI.
    pub bmc: Option<Ipv4Addr>,
    pub ssh: Option<Ssh>,
    /// Supports `--sleep`; needs `ssh`.
    pub sleep: Option<Sleep>,
    /// Shown when the machine doesn't come up.
    pub hint: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "totoro",
        display_name: "Totoro",
        kind: Kind::Desktop,
        os: Os::Windows,
        aliases: &["pc", "dante-pc", "windows"],
        description: "Windows desktop (wired Ethernet must be plugged in)",
        short_description: "Windows desktop",
        macs: &[[0x74, 0x56, 0x3c, 0xb4, 0xf5, 0x4e]],
        ip: Ipv4Addr::new(192, 168, 50, 180),
        check: (3389, "RDP"),
        bmc: None,
        ssh: Some(Ssh {
            host: "totoro.home.arpa",
            user: "Dante",
            port: 22,
            // SHA256:lXXYWYmOKqyWoa9z2pkMSC3WUcQ6vD41MPNV8aTnnbg
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILr9TuFw9DYkBBYFjfFdNbTAeMtW4hwVpvNWQ0Xq9a2x",
            uptime: WINDOWS_UPTIME,
        }),
        sleep: Some(Sleep {
            mode: Mode::Hibernate,
            command: Remote::PowerShell(TOTORO_HIBERNATE),
        }),
        hint: "Is its Ethernet cable plugged in? Wi-Fi can't receive a magic packet.",
    },
    Preset {
        name: "no-face",
        display_name: "No-Face",
        kind: Kind::Mac,
        os: Os::MacOs,
        aliases: &["noface", "studio", "ai-studio", "mac"],
        description: "Mac Studio (wakes from sleep, not from shutdown)",
        short_description: "Mac Studio",
        macs: &[[0xbc, 0x89, 0xc1, 0xe2, 0x01, 0x2b]],
        ip: Ipv4Addr::new(192, 168, 50, 80),
        check: (22, "SSH"),
        bmc: None,
        ssh: Some(Ssh {
            host: "no-face.home.arpa",
            user: "dantebarbieri",
            port: 22,
            // SHA256:JwXs0y3HzCuH8G5kJkC5lsNbZyORnaZQWadotbaitAc
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPSDYpi6LjeJ4Mc5diZQ8W6w6oZHdBtAcxUxtkI1C614",
            uptime: MACOS_UPTIME,
        }),
        sleep: None,
        hint: "A Mac that was shut down (not asleep) can't be woken over the network.",
    },
    Preset {
        name: "calcifer",
        display_name: "Calcifer",
        kind: Kind::Server,
        os: Os::Linux,
        aliases: &["server", "homeserver"],
        description: "Homeserver (both bonded NICs; IPMI if configured)",
        short_description: "Home server",
        // enp66s0f1 (the bond's MAC) and enp66s0f0.
        macs: &[
            [0x9c, 0x6b, 0x00, 0x45, 0x2b, 0xc2],
            [0x9c, 0x6b, 0x00, 0x45, 0x2b, 0xc1],
        ],
        ip: Ipv4Addr::new(192, 168, 50, 100),
        check: (28, "SSH"),
        bmc: Some(Ipv4Addr::new(192, 168, 50, 50)),
        ssh: Some(Ssh {
            host: "calcifer.home.arpa",
            user: "danteb",
            port: 28,
            // SHA256:OUEKGfTPL8kfxQSZSgm75FBgiy/gboj4KqiA7SgbUVA
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGvNiCEWTJrc3Zmht1FL1ovqH811ofTydsZ56JPFGzpM",
            uptime: LINUX_UPTIME,
        }),
        sleep: None,
        hint: "Power it on from the BMC: set WAKE_IPMI_USER and IPMI_PASSWORD, or use https://192.168.50.50.",
    },
    Preset {
        name: "jiji",
        display_name: "Jiji",
        kind: Kind::Console,
        os: Os::Linux,
        aliases: &["steam", "steam-machine", "steamos"],
        description: "SteamOS Steam Machine (wakes from sleep over Wi-Fi)",
        short_description: "Steam Machine",
        macs: &[[0x5c, 0xba, 0x75, 0xea, 0x85, 0x9b]],
        ip: Ipv4Addr::new(192, 168, 50, 9),
        check: (22, "SSH"),
        bmc: None,
        ssh: Some(Ssh {
            host: "jiji.home.arpa",
            user: "deck",
            port: 22,
            // SHA256:gkvtZVX3mJDzVUp63pQ7P40aqVpBnC/7ZS5rRwOcUfI
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJQYWFwDjbnou8+M8SDUkyW/2yWAhqoaXZwNP2xqwX/4",
            uptime: LINUX_UPTIME,
        }),
        sleep: Some(Sleep {
            mode: Mode::Sleep,
            // -ifrunning alone can silently do nothing; a stale FIFO alone isn't a client either.
            command: Remote::Shell(
                "pgrep -u deck -x steam >/dev/null && [ -p \"$HOME/.steam/steam.pipe\" ] || \
                 { echo 'Steam is not running or ready for deck' >&2; exit 1; }; \
                 exec systemd-run --user --collect --wait --quiet --service-type=exec \
                 /usr/lib/steam/steam -ifrunning steam://shortpowerpress",
            ),
        }),
        hint: "Is Jiji asleep and connected to Wi-Fi? Wake from shutdown hasn't been verified.",
    },
];

pub fn find(name: &str) -> Option<&'static Preset> {
    let name = name.to_ascii_lowercase();
    PRESETS
        .iter()
        .find(|p| p.name == name || p.aliases.contains(&name.as_str()))
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn parse_mac(value: &str) -> Result<[u8; 6], String> {
    let hex: String = value.chars().filter(|c| *c != ':' && *c != '-').collect();
    let separators: Vec<char> = value.chars().filter(|c| *c == ':' || *c == '-').collect();
    let shape_ok = match separators.len() {
        0 => value.len() == 12,
        5 => {
            separators.iter().all(|c| *c == separators[0])
                && value.len() == 17
                && value
                    .chars()
                    .enumerate()
                    .all(|(i, c)| (i % 3 == 2) == (c == separators[0]))
        }
        _ => false,
    };
    if !shape_ok || hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "`{value}` is not a preset or a MAC address (AA:BB:CC:DD:EE:FF)"
        ));
    }
    let mut mac = [0u8; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    if mac == [0; 6] || mac[0] & 1 == 1 {
        return Err(format!("`{value}` is not a unicast device MAC"));
    }
    Ok(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_presets_by_alias_case_insensitively() {
        for name in ["Totoro", "PC", "dante-pc", "windows"] {
            assert_eq!(find(name).unwrap().name, "totoro");
        }
        assert_eq!(find("Studio").unwrap().name, "no-face");
        assert_eq!(find("SERVER").unwrap().name, "calcifer");
        assert!(find("toaster").is_none());
    }

    #[test]
    fn names_and_aliases_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for p in PRESETS {
            for n in std::iter::once(&p.name).chain(p.aliases) {
                assert!(seen.insert(*n), "duplicate preset name {n}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn jiji_dispatches_only_to_an_existing_steam_session() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        let Remote::Shell(command) = find("jiji").unwrap().sleep.as_ref().unwrap().command else {
            panic!("jiji runs a shell command");
        };
        let home = tempfile::tempdir().unwrap();
        let pipe = home.path().join(".steam/steam.pipe");
        fs::create_dir(pipe.parent().unwrap()).unwrap();
        for (name, body) in [
            (
                "pgrep",
                r#"[ "$*" = "-u deck -x steam" ] && [ "$RUNNING" = yes ]"#,
            ),
            (
                "systemd-run",
                "printf '%s\\n' \"$@\"; exit \"$SERVICE_EXIT\"",
            ),
        ] {
            let path = home.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let run = |running: &str, service_exit: &str| {
            Command::new("/bin/sh")
                .args(["-c", command])
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", home.path()) // Only the two stubs; no sudo, Steam or systemd.
                .env("RUNNING", running)
                .env("SERVICE_EXIT", service_exit)
                .output()
                .unwrap()
        };
        let missing_pipe = run("yes", "0");
        assert!(Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success());
        let stale_pipe = run("no", "0");
        for rejected in [missing_pipe, stale_pipe] {
            assert!(!rejected.status.success());
            assert!(rejected.stdout.is_empty(), "service must not be submitted");
            assert_eq!(rejected.stderr, b"Steam is not running or ready for deck\n");
        }
        let accepted = run("yes", "0");
        assert!(accepted.status.success());
        assert_eq!(
            String::from_utf8(accepted.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--user",
                "--collect",
                "--wait",
                "--quiet",
                "--service-type=exec",
                "/usr/lib/steam/steam",
                "-ifrunning",
                "steam://shortpowerpress"
            ]
        );
        assert_eq!(run("yes", "42").status.code(), Some(42));
    }

    #[test]
    fn parses_mac_formats() {
        let want = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        for s in [
            "02:11:22:33:44:55",
            "02-11-22-33-44-55",
            "021122334455",
            "02:11:22:33:44:55".to_lowercase().as_str(),
        ] {
            assert_eq!(parse_mac(s).unwrap(), want, "{s}");
        }
    }

    #[test]
    fn rejects_bad_macs() {
        for s in [
            "02:11:22:33:44",
            "02:11-22:33:44:55",
            "0211:22:33:44:55",
            "zz:11:22:33:44:55",
            "00:00:00:00:00:00",
            "01:00:5e:00:00:01",
            "02:11:22:33:44:55:66",
        ] {
            assert!(parse_mac(s).is_err(), "{s}");
        }
    }
}
