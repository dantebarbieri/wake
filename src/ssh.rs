//! Runs a preset's sleep command over SSH, trusting only its pinned host key,
//! so it works from any machine without an SSH alias or known_hosts entry.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::presets::Sleep;

/// A known_hosts file holding only the pinned key; removed on drop.
struct KnownHosts(PathBuf);

impl KnownHosts {
    fn new(alias: &str, host_key: &str) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "wake-{alias}-known_hosts-{}-{nanos}",
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let known_hosts = KnownHosts(path);
        writeln!(file, "{alias} {host_key}")?;
        Ok(known_hosts)
    }
}

impl Drop for KnownHosts {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Runs the preset command without a remote terminal, inheriting ssh's diagnostics.
pub fn run(
    program: &str,
    alias: &str,
    sleep: &Sleep,
    port: u16,
    endpoint: Option<SocketAddr>,
) -> Result<ExitStatus, String> {
    let known_hosts = KnownHosts::new(alias, sleep.host_key)
        .map_err(|e| format!("couldn't write a temporary known_hosts file: {e}"))?;
    Command::new(program)
        .args(args(alias, sleep, port, &known_hosts.0, endpoint))
        .status()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "ssh isn't installed (it needs an OpenSSH client)".into(),
            _ => format!("couldn't run ssh: {e}"),
        })
}

/// Pin the host key, allow only public-key authentication, and detect lost
/// connections even if the machine sleeps before ssh receives an exit status.
fn args(
    alias: &str,
    sleep: &Sleep,
    port: u16,
    known_hosts: &Path,
    endpoint: Option<SocketAddr>,
) -> Vec<String> {
    let mut path = known_hosts.display().to_string();
    if cfg!(windows) {
        path = path.replace('\\', "/");
    }
    // Quoted: ssh splits these options on whitespace.
    let path = format!("\"{path}\"");
    let port = endpoint.map_or(port, |addr| addr.port());
    let mut args: Vec<String> = ["-T", "-l", sleep.user, "-p", &port.to_string()]
        .map(String::from)
        .to_vec();
    if let Some(addr) = endpoint {
        // Keep Host matching and the host-key pin, but use the exact direct route we probed.
        let host = match addr {
            // Hostname treats '%' as a token; escape the IPv6 zone separator.
            SocketAddr::V6(v6) if v6.scope_id() != 0 => format!("{}%%{}", v6.ip(), v6.scope_id()),
            _ => addr.ip().to_string(),
        };
        args.extend([
            "-S".into(),
            "none".into(),
            "-o".into(),
            "ProxyCommand=none".into(),
            "-o".into(),
            format!("Hostname={host}"),
        ]);
    }
    for option in [
        "LogLevel=ERROR".to_string(),
        "ConnectTimeout=10".into(),
        "ServerAliveInterval=5".into(),
        "ServerAliveCountMax=3".into(),
        "PreferredAuthentications=publickey".into(),
        "StrictHostKeyChecking=yes".into(),
        "UpdateHostKeys=no".into(),
        "CheckHostIP=no".into(),
        format!("HostKeyAlias={alias}"),
        format!("UserKnownHostsFile={path}"),
        format!("GlobalKnownHostsFile={path}"),
    ] {
        args.extend(["-o".to_string(), option]);
    }
    args.extend([sleep.host.to_string(), sleep.command.to_string()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLEEP: Sleep = Sleep {
        host: "jiji.home.arpa",
        user: "deck",
        host_key: "ssh-ed25519 AAAA",
        command: "example-command",
    };

    #[test]
    fn pins_the_host_key_in_a_temporary_file() {
        let known_hosts = KnownHosts::new("jiji", SLEEP.host_key).unwrap();
        let path = known_hosts.0.clone();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "jiji ssh-ed25519 AAAA\n"
        );
        drop(known_hosts);
        assert!(!path.exists());
    }

    #[test]
    fn connects_without_a_tty_and_with_only_the_pinned_key() {
        let file = Path::new("/tmp/my dir/known_hosts");
        let args = args("jiji", &SLEEP, 22, file, None);
        let quoted = "\"/tmp/my dir/known_hosts\"";
        assert_eq!(args[..5], ["-T", "-l", "deck", "-p", "22"]);
        assert_eq!(args[args.len() - 2..], ["jiji.home.arpa", SLEEP.command]);
        for option in [
            "LogLevel=ERROR".to_string(),
            "ServerAliveInterval=5".into(),
            "PreferredAuthentications=publickey".into(),
            "StrictHostKeyChecking=yes".into(),
            "HostKeyAlias=jiji".into(),
            format!("UserKnownHostsFile={quoted}"),
            format!("GlobalKnownHostsFile={quoted}"),
        ] {
            assert!(
                args.windows(2).any(|w| w[0] == "-o" && w[1] == option),
                "{option} in {args:?}"
            );
        }
    }

    #[test]
    fn verified_dispatch_keeps_the_dns_config_name_but_pins_the_probed_peer() {
        for (addr, hostname) in [
            ("100.105.146.77:22", "Hostname=100.105.146.77"),
            ("[fe80::1%2]:22", "Hostname=fe80::1%%2"),
        ] {
            let args = args(
                "jiji",
                &SLEEP,
                22,
                Path::new("known_hosts"),
                Some(addr.parse().unwrap()),
            );
            assert!(args.windows(2).any(|w| w == ["-o", hostname]));
            assert!(args.windows(2).any(|w| w == ["-S", "none"]));
            assert!(args.windows(2).any(|w| w == ["-o", "ProxyCommand=none"]));
            assert!(args.windows(2).any(|w| w == ["-o", "HostKeyAlias=jiji"]));
            assert_eq!(args[args.len() - 2..], ["jiji.home.arpa", SLEEP.command]);
        }
    }
}
