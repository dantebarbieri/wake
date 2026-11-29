//! Runs a preset's sleep command over SSH, trusting only its pinned host key,
//! so it works from any machine without an SSH alias or known_hosts entry.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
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

/// Runs `sleep.command` with `ssh -t`, so `sudo` can prompt for a password.
/// Errors are for failures before ssh could report anything itself.
pub fn run(program: &str, alias: &str, sleep: &Sleep, port: u16) -> Result<ExitStatus, String> {
    let known_hosts = KnownHosts::new(alias, sleep.host_key)
        .map_err(|e| format!("couldn't write a temporary known_hosts file: {e}"))?;
    Command::new(program)
        .args(args(alias, sleep, port, &known_hosts.0))
        .status()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "ssh isn't installed (it needs an OpenSSH client)".into(),
            _ => format!("couldn't run ssh: {e}"),
        })
}

/// Command-line options override any ~/.ssh/config, so every machine connects
/// the same way: public keys only (no ssh password prompt to confuse with
/// sudo's), strict checking against the pinned key, and no long hangs, even
/// if the machine falls asleep before ssh hears the command finish. ssh's
/// errors still show, but not its informational notices such as "Connection
/// to … closed."
fn args(alias: &str, sleep: &Sleep, port: u16, known_hosts: &Path) -> Vec<String> {
    let mut path = known_hosts.display().to_string();
    if cfg!(windows) {
        path = path.replace('\\', "/");
    }
    // Quoted: ssh splits these options on whitespace.
    let path = format!("\"{path}\"");
    let mut args: Vec<String> = ["-t", "-l", sleep.user, "-p", &port.to_string()]
        .map(String::from)
        .to_vec();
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
        command: "sudo systemctl suspend",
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
    fn connects_with_a_tty_and_only_the_pinned_key() {
        let file = Path::new("/tmp/my dir/known_hosts");
        let args = args("jiji", &SLEEP, 22, file);
        let quoted = "\"/tmp/my dir/known_hosts\"";
        assert_eq!(args[..5], ["-t", "-l", "deck", "-p", "22"]);
        assert_eq!(
            args[args.len() - 2..],
            ["jiji.home.arpa", "sudo systemctl suspend"]
        );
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
}
