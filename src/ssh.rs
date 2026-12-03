//! Runs a preset's commands over SSH, trusting only its pinned host key,
//! so it works from any machine without an SSH alias or known_hosts entry.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::presets::{Remote, Ssh};

/// How to run the OpenSSH client.
///
/// By default: the `ssh` on `PATH`, the user's usual SSH config and keys, a
/// temporary known_hosts file that trusts only the host key pinned in wake,
/// no prompts, and the LAN address when a host name doesn't resolve. A service
/// account can point at its own key, config, known_hosts file or scratch
/// directory instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshConfig {
    /// The ssh program; `ssh` by default.
    pub program: OsString,
    /// Private key to offer (`-i`, with `IdentitiesOnly=yes`), instead of the
    /// keys the SSH config and agent would offer.
    pub identity_file: Option<PathBuf>,
    /// SSH config file (`-F`), instead of `~/.ssh/config`.
    pub config_file: Option<PathBuf>,
    /// A known_hosts file to trust instead of the key pinned in wake. Hosts are
    /// looked up by the machine's SSH host name without a port, such as
    /// `calcifer.home.arpa`.
    pub known_hosts_file: Option<PathBuf>,
    /// Where to write the temporary pinned known_hosts file; the system's
    /// temporary directory by default.
    pub temp_dir: Option<PathBuf>,
    /// Never prompt for a passphrase or password (`BatchMode=yes`); on by
    /// default. Reading uptime never prompts either way.
    pub batch_mode: bool,
    /// Connect to the machine's LAN address, still checking its pinned host
    /// key, when its SSH host name (`*.home.arpa`) doesn't resolve; on by
    /// default.
    pub lan_fallback: bool,
}

impl Default for SshConfig {
    fn default() -> Self {
        SshConfig {
            program: "ssh".into(),
            identity_file: None,
            config_file: None,
            known_hosts_file: None,
            temp_dir: None,
            batch_mode: true,
            lan_fallback: true,
        }
    }
}

impl SshConfig {
    /// Runs `program` instead of `ssh`.
    pub fn with_program(mut self, program: impl Into<OsString>) -> Self {
        self.program = program.into();
        self
    }

    /// Offers only this private key.
    pub fn with_identity_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.identity_file = Some(path.into());
        self
    }

    /// Reads this SSH config file instead of `~/.ssh/config`.
    pub fn with_config_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_file = Some(path.into());
        self
    }

    /// Trusts this known_hosts file instead of the key pinned in wake.
    pub fn with_known_hosts_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.known_hosts_file = Some(path.into());
        self
    }

    /// Writes the temporary pinned known_hosts file here.
    pub fn with_temp_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.temp_dir = Some(path.into());
        self
    }

    /// Whether ssh may prompt; see [`SshConfig::batch_mode`].
    pub fn with_batch_mode(mut self, batch_mode: bool) -> Self {
        self.batch_mode = batch_mode;
        self
    }

    /// See [`SshConfig::lan_fallback`].
    pub fn with_lan_fallback(mut self, lan_fallback: bool) -> Self {
        self.lan_fallback = lan_fallback;
        self
    }

    /// Where to connect instead of the host name: the LAN address when
    /// `lan_fallback` is on and the name doesn't resolve.
    pub(crate) fn endpoint(&self, ssh: &Ssh, ip: Ipv4Addr) -> Option<SocketAddr> {
        self.lan_fallback
            .then(|| fallback_endpoint(ssh, ip))
            .flatten()
    }

    fn known_hosts(&self, alias: &str, host_key: &str) -> io::Result<KnownHosts> {
        match &self.known_hosts_file {
            Some(path) => Ok(KnownHosts::Given(path.clone())),
            None => KnownHosts::pinned(self.temp_dir.as_deref(), alias, host_key),
        }
    }
}

/// Where ssh looks up the host key.
enum KnownHosts {
    /// A temporary file holding only the pinned key; removed on drop.
    Pinned(PathBuf),
    /// The caller's file, looked up by host name.
    Given(PathBuf),
}

impl KnownHosts {
    #[cfg(test)]
    fn new(alias: &str, host_key: &str) -> io::Result<Self> {
        Self::pinned(None, alias, host_key)
    }

    fn pinned(dir: Option<&Path>, alias: &str, host_key: &str) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = dir.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let path = dir.join(format!(
            "wake-{alias}-known_hosts-{}-{nanos}",
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let known_hosts = KnownHosts::Pinned(path);
        writeln!(file, "{alias} {host_key}")?;
        Ok(known_hosts)
    }

    fn path(&self) -> &Path {
        match self {
            KnownHosts::Pinned(path) | KnownHosts::Given(path) => path,
        }
    }
}

impl Drop for KnownHosts {
    fn drop(&mut self) {
        if let KnownHosts::Pinned(path) = self {
            let _ = fs::remove_file(path);
        }
    }
}

/// Why `capture` returned no output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    TimedOut,
    /// The server refused this machine's keys.
    Unauthorized,
    /// ssh or the command failed; a brief reason.
    Failed(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::TimedOut => f.write_str("timed out"),
            CaptureError::Unauthorized => f.write_str("unauthorized"),
            CaptureError::Failed(reason) => f.write_str(reason),
        }
    }
}

/// The preset's LAN address, when its SSH host name doesn't resolve (say, the
/// DNS server is the machine that's down). `None` leaves resolution to ssh.
pub fn fallback_endpoint(ssh: &Ssh, ip: Ipv4Addr) -> Option<SocketAddr> {
    let resolves = (ssh.host, ssh.port)
        .to_socket_addrs()
        .is_ok_and(|mut addrs| addrs.next().is_some());
    (!resolves).then(|| SocketAddrV4::new(ip, ssh.port).into())
}

/// What became of the request, with ssh's or the command's error in brief.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The remote command exited 0.
    Accepted,
    /// The remote command ran and failed; its last stderr line.
    Failed(Option<String>),
    /// ssh never ran the command.
    NotSent(String),
    /// ssh ended without the remote exit status.
    Unconfirmed(Option<String>),
}

/// Checks that `program` starts, so a missing client is reported before network errors.
pub fn installed(program: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    Command::new(program)
        .arg("-V")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(drop)
        .map_err(spawn_error)
}

fn spawn_error(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "ssh isn't installed (install an OpenSSH client)".into(),
        _ => format!("couldn't run ssh: {e}"),
    }
}

/// Runs the preset command without a remote terminal or stdin, capturing ssh's
/// output so only a brief reason is shown.
pub fn run(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    command: Remote,
    endpoint: Option<SocketAddr>,
) -> Outcome {
    let known_hosts = match config.known_hosts(alias, ssh.host_key) {
        Ok(known_hosts) => known_hosts,
        Err(e) => {
            return Outcome::NotSent(format!("couldn't write a temporary known_hosts file: {e}"))
        }
    };
    let mut args = args(alias, ssh, command, &known_hosts, endpoint, config);
    if config.batch_mode {
        args.splice(..0, ["-o".to_string(), "BatchMode=yes".into()]);
    }
    match Command::new(&config.program).args(args).output() {
        Ok(out) => outcome(
            out.status.code(),
            &String::from_utf8_lossy(&out.stderr),
            ssh,
            endpoint.map_or(ssh.port, |addr| addr.port()),
        ),
        Err(e) => Outcome::NotSent(spawn_error(e)),
    }
}

/// Like `run`, but never prompts and gives up after `timeout`; returns the
/// command's stdout, or a brief reason.
pub fn capture(
    config: &SshConfig,
    alias: &str,
    ssh: &Ssh,
    command: Remote,
    endpoint: Option<SocketAddr>,
    timeout: Duration,
) -> Result<String, CaptureError> {
    let failed = CaptureError::Failed;
    let known_hosts = config
        .known_hosts(alias, ssh.host_key)
        .map_err(|e| failed(format!("couldn't write a temporary known_hosts file: {e}")))?;
    let mut args = args(alias, ssh, command, &known_hosts, endpoint, config);
    // No one can answer a passphrase prompt under the spinners.
    args.splice(..0, ["-o".to_string(), "BatchMode=yes".into()]);
    let out = output_within(Command::new(&config.program).args(args), timeout)
        .map_err(|e| failed(spawn_error(e)))?
        .ok_or(CaptureError::TimedOut)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if unauthorized(out.status.code(), &stderr) {
        return Err(CaptureError::Unauthorized);
    }
    match outcome(
        out.status.code(),
        &String::from_utf8_lossy(&out.stderr),
        ssh,
        endpoint.map_or(ssh.port, |addr| addr.port()),
    ) {
        Outcome::Accepted => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Outcome::NotSent(reason) => Err(failed(reason)),
        Outcome::Failed(reason) => Err(failed(
            reason.unwrap_or_else(|| "the command failed".into()),
        )),
        Outcome::Unconfirmed(reason) => Err(failed(reason.unwrap_or_else(|| "ssh failed".into()))),
    }
}

/// The same command, run on this machine without SSH.
pub fn local(remote: Remote) -> Command {
    match remote {
        Remote::Shell(command) => {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        }
        Remote::PowerShell(script) => {
            let mut c = Command::new("powershell");
            c.args(powershell_args(script));
            c
        }
    }
}

/// Runs `command` without stdin and collects its output, or kills it and
/// returns `None` once `timeout` passes.
pub fn output_within(command: &mut Command, timeout: Duration) -> io::Result<Option<Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read both pipes as they fill, so a chatty command can't block on a full pipe.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            kill(child);
            // Don't join the readers: a grandchild may still hold the pipes open.
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    };
    let join = |reader: thread::JoinHandle<io::Result<Vec<u8>>>| {
        reader
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("reader panicked")))
    };
    Ok(Some(Output {
        status,
        stdout: join(stdout)?,
        stderr: join(stderr)?,
    }))
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut buf)?;
        }
        Ok(buf)
    })
}

fn kill(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The server refused every key ssh offered.
fn unauthorized(code: Option<i32>, stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    code == Some(255)
        && (stderr.contains("permission denied")
            || stderr.contains("too many authentication failures"))
}

/// Exit status 255 is ssh's own failure, unless the remote command chose it.
fn outcome(code: Option<i32>, stderr: &str, ssh: &Ssh, port: u16) -> Outcome {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let last = lines.last().map(|l| {
        let l = l.strip_prefix("ssh: ").unwrap_or(l);
        l.strip_suffix('.').unwrap_or(l).to_string()
    });
    let says = |needle: &str| {
        lines
            .iter()
            .any(|l| l.to_ascii_lowercase().contains(needle))
    };
    let host = ssh.host;
    match code {
        Some(0) => Outcome::Accepted,
        _ if unauthorized(code, stderr) => Outcome::NotSent(format!(
            "this machine's SSH key isn't authorized for {}@{host}",
            ssh.user
        )),
        Some(255)
            if says("host key verification failed")
                || says("remote host identification has changed") =>
        {
            Outcome::NotSent(format!(
                "{host}'s host key doesn't match the one pinned in wake"
            ))
        }
        Some(255) if says("could not resolve hostname") => {
            Outcome::NotSent(format!("can't resolve {host}"))
        }
        Some(255) if says("connect to host ") => {
            // "ssh: connect to host <host> port <port>: <reason>"
            let reason = lines
                .iter()
                .rev()
                .find(|l| l.to_ascii_lowercase().contains("connect to host "))
                .and_then(|l| l.rsplit_once(": "))
                .map(|(_, r)| r.trim_end_matches('.').to_ascii_lowercase())
                .unwrap_or_default();
            Outcome::NotSent(format!("couldn't connect to {host}:{port} ({reason})"))
        }
        Some(255) | None => Outcome::Unconfirmed(last),
        Some(_) => Outcome::Failed(last),
    }
}

/// The command line handed to the remote login shell.
pub fn command_line(remote: Remote) -> String {
    match remote {
        Remote::Shell(command) => command.to_string(),
        // An encoded command is plain base64 to cmd, PowerShell and pwsh alike.
        Remote::PowerShell(script) => format!("powershell {}", powershell_args(script).join(" ")),
    }
}

fn powershell_args(script: &str) -> [String; 4] {
    [
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-EncodedCommand".into(),
        base64(
            &script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        ),
    ]
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Pin the host key, allow only public-key authentication, and detect lost
/// connections even if the machine sleeps before ssh receives an exit status.
fn args(
    alias: &str,
    ssh: &Ssh,
    command: Remote,
    known_hosts: &KnownHosts,
    endpoint: Option<SocketAddr>,
    config: &SshConfig,
) -> Vec<String> {
    let mut path = known_hosts.path().display().to_string();
    if cfg!(windows) {
        path = path.replace('\\', "/");
    }
    // Quoted: ssh splits these options on whitespace.
    let path = format!("\"{path}\"");
    let port = endpoint.map_or(ssh.port, |addr| addr.port());
    let mut args: Vec<String> = ["-T", "-l", ssh.user, "-p", &port.to_string()]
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
        format!(
            "HostKeyAlias={}",
            match known_hosts {
                KnownHosts::Pinned(_) => alias,
                KnownHosts::Given(_) => ssh.host,
            }
        ),
        format!("UserKnownHostsFile={path}"),
        format!("GlobalKnownHostsFile={path}"),
    ] {
        args.extend(["-o".to_string(), option]);
    }
    if let Some(file) = &config.config_file {
        args.extend(["-F".to_string(), file.display().to_string()]);
    }
    if let Some(key) = &config.identity_file {
        args.extend([
            "-i".to_string(),
            key.display().to_string(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
        ]);
    }
    args.extend([ssh.host.to_string(), command_line(command)]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSH: Ssh = Ssh {
        host: "jiji.home.arpa",
        user: "deck",
        port: 22,
        host_key: "ssh-ed25519 AAAA",
        uptime: Remote::Shell("uptime-command"),
    };
    const COMMAND: Remote = Remote::Shell("example-command");

    /// Treats `file` as the pinned file, without deleting it on drop.
    fn pinned(file: &KnownHosts) -> KnownHosts {
        KnownHosts::Pinned(file.path().to_path_buf())
    }

    #[test]
    fn pins_the_host_key_in_a_temporary_file() {
        let known_hosts = KnownHosts::new("jiji", SSH.host_key).unwrap();
        let path = known_hosts.path().to_path_buf();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "jiji ssh-ed25519 AAAA\n"
        );
        drop(known_hosts);
        assert!(!path.exists());
    }

    #[test]
    fn connects_without_a_tty_and_with_only_the_pinned_key() {
        let file = KnownHosts::Given("/tmp/my dir/known_hosts".into());
        let args = args(
            "jiji",
            &SSH,
            COMMAND,
            &pinned(&file),
            None,
            &SshConfig::default(),
        );
        let quoted = "\"/tmp/my dir/known_hosts\"";
        assert_eq!(args[..5], ["-T", "-l", "deck", "-p", "22"]);
        assert_eq!(
            args[args.len() - 2..],
            ["jiji.home.arpa", "example-command"]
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

    #[test]
    fn service_accounts_can_choose_the_key_config_and_known_hosts() {
        let config = SshConfig::default()
            .with_identity_file("/srv/wake/id_ed25519")
            .with_config_file("/dev/null")
            .with_known_hosts_file("/srv/wake/known_hosts");
        let known_hosts = config.known_hosts("jiji", SSH.host_key).unwrap();
        let args = args("jiji", &SSH, COMMAND, &known_hosts, None, &config);
        for pair in [
            ["-i", "/srv/wake/id_ed25519"],
            ["-o", "IdentitiesOnly=yes"],
            ["-F", "/dev/null"],
            // The caller's file lists hosts by name, not by wake's id.
            ["-o", "HostKeyAlias=jiji.home.arpa"],
            ["-o", "UserKnownHostsFile=\"/srv/wake/known_hosts\""],
        ] {
            assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
        }

        let dir = tempfile::tempdir().unwrap();
        let pinned = SshConfig::default()
            .with_temp_dir(dir.path())
            .known_hosts("jiji", SSH.host_key)
            .unwrap();
        assert_eq!(pinned.path().parent(), Some(dir.path()));
    }

    #[test]
    fn falls_back_to_the_lan_address_only_when_the_name_does_not_resolve() {
        let ip = Ipv4Addr::new(192, 0, 2, 9);
        let resolves = Ssh {
            host: "127.0.0.1",
            ..SSH
        };
        assert_eq!(fallback_endpoint(&resolves, ip), None);
        let unresolvable = Ssh {
            host: "jiji.invalid",
            ..SSH
        };
        assert_eq!(
            fallback_endpoint(&unresolvable, ip),
            Some("192.0.2.9:22".parse().unwrap())
        );
    }

    #[test]
    fn verified_dispatch_keeps_the_dns_config_name_but_pins_the_probed_peer() {
        for (addr, hostname) in [
            ("100.105.146.77:22", "Hostname=100.105.146.77"),
            ("[fe80::1%2]:22", "Hostname=fe80::1%%2"),
        ] {
            let args = args(
                "jiji",
                &SSH,
                COMMAND,
                &pinned(&KnownHosts::Given("known_hosts".into())),
                Some(addr.parse().unwrap()),
                &SshConfig::default(),
            );
            assert!(args.windows(2).any(|w| w == ["-o", hostname]));
            assert!(args.windows(2).any(|w| w == ["-S", "none"]));
            assert!(args.windows(2).any(|w| w == ["-o", "ProxyCommand=none"]));
            assert!(args.windows(2).any(|w| w == ["-o", "HostKeyAlias=jiji"]));
            assert_eq!(
                args[args.len() - 2..],
                ["jiji.home.arpa", "example-command"]
            );
        }
    }

    #[test]
    fn summarizes_why_ssh_failed_in_one_line() {
        let not_sent = |s: &str| Outcome::NotSent(s.into());
        for (code, stderr, want) in [
            (Some(0), "", Outcome::Accepted),
            (
                Some(1),
                "hibernation is off (run powercfg /h on as administrator)\r\n",
                Outcome::Failed(Some(
                    "hibernation is off (run powercfg /h on as administrator)".into(),
                )),
            ),
            (Some(1), "", Outcome::Failed(None)),
            (
                Some(255),
                "deck@jiji.home.arpa: Permission denied (publickey).\n",
                not_sent("this machine's SSH key isn't authorized for deck@jiji.home.arpa"),
            ),
            (
                Some(255),
                "Received disconnect from 192.168.50.9 port 22:2: Too many authentication failures\n\
                 Disconnected from 192.168.50.9 port 22\n",
                not_sent("this machine's SSH key isn't authorized for deck@jiji.home.arpa"),
            ),
            (
                Some(255),
                "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                 @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                 Host key verification failed.\n",
                not_sent("jiji.home.arpa's host key doesn't match the one pinned in wake"),
            ),
            (
                Some(255),
                "ssh: Could not resolve hostname jiji.home.arpa: Name or service not known\n",
                not_sent("can't resolve jiji.home.arpa"),
            ),
            (
                Some(255),
                "ssh: connect to host jiji.home.arpa port 2222: Connection refused\r\n",
                not_sent("couldn't connect to jiji.home.arpa:2222 (connection refused)"),
            ),
            (
                Some(255),
                "Timeout, server jiji.home.arpa not responding.\n",
                Outcome::Unconfirmed(Some("Timeout, server jiji.home.arpa not responding".into())),
            ),
            (
                Some(255),
                "ssh: connection lost\n",
                Outcome::Unconfirmed(Some("connection lost".into())),
            ),
            (None, "", Outcome::Unconfirmed(None)),
        ] {
            assert_eq!(outcome(code, stderr, &SSH, 2222), want, "{stderr}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn capture_never_prompts_and_gives_up_at_the_deadline() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let batch = fake(
            "batch",
            r#"[ "$1 $2" = "-o BatchMode=yes" ] || exit 9
for last; do :; done
[ "$last" = uptime-command ] && echo 42"#,
        );
        assert_eq!(
            capture(
                &SshConfig::default().with_program(&batch),
                "jiji",
                &SSH,
                SSH.uptime,
                None,
                Duration::from_secs(5)
            ),
            Ok("42\n".into())
        );
        let hang = fake("hang", "sleep 10");
        let start = Instant::now();
        assert_eq!(
            capture(
                &SshConfig::default().with_program(&hang),
                "jiji",
                &SSH,
                SSH.uptime,
                None,
                Duration::from_millis(300)
            ),
            Err(CaptureError::TimedOut)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn encodes_powershell_scripts_as_utf16_base64() {
        for (bytes, want) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"\xfb\xff\xbf", "+/+/"),
        ] {
            assert_eq!(base64(bytes), want);
        }
        // From [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes("é😀")).
        assert_eq!(
            command_line(Remote::PowerShell("é😀")),
            "powershell -NoProfile -NonInteractive -EncodedCommand 6QA92ADe"
        );
    }

    /// Parses Totoro's script in Windows PowerShell without running it,
    /// which would hibernate this machine.
    #[cfg(windows)]
    #[test]
    fn totoro_script_decodes_and_parses_in_windows_powershell() {
        let sleep = crate::presets::find("totoro")
            .unwrap()
            .sleep
            .as_ref()
            .unwrap();
        let Remote::PowerShell(script) = sleep.command else {
            panic!("totoro runs a PowerShell script");
        };
        let line = command_line(sleep.command);
        let encoded = line.rsplit(' ').next().unwrap();
        let check = format!(
            "$s = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{encoded}')); \
             $errors = $null; \
             [void][Management.Automation.Language.Parser]::ParseInput($s, [ref]$null, [ref]$errors); \
             if ($errors) {{ $errors | ForEach-Object {{ [Console]::Error.WriteLine($_.Message) }}; exit 1 }}; \
             [Console]::Out.Write($s)"
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), script);
    }
}
