mod net;
mod presets;
mod ssh;
mod update;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Parser, Subcommand};
use console::{style, Emoji, StyledObject};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

use presets::{format_mac, Preset, Sleep, PRESETS};

const DEFAULT_WAIT_SECS: &str = "240";
const PRECHECK_TIMEOUT: Duration = Duration::from_millis(800);
const SLEEP_PRECHECK_TIMEOUT: Duration = Duration::from_secs(2);

static OK: Emoji = Emoji("✔", "+");
static FAIL: Emoji = Emoji("✖", "x");
static UP: Emoji = Emoji("●", "*");
static DOWN: Emoji = Emoji("○", "o");
static SENT: Emoji = Emoji("➜", ">");
static SKIP: Emoji = Emoji("↷", "-");
static WARN: Emoji = Emoji("▲", "!");

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

const EXAMPLES: &str = "\x1b[1;32mExamples:\x1b[0m
  wake totoro           Wake Totoro and wait until it answers
  wake totoro -W        Send without waiting for a reply
  wake all -w 60        Wake every other machine, wait up to 60 s
  wake jiji --sleep     Put Jiji to sleep over SSH (asks for its sudo password)
  wake status           Show which machines are up
  wake list             Show the presets";

#[derive(Parser)]
#[command(
    name = "wake",
    version,
    about = "Wake the machines in the house with Wake-on-LAN.",
    styles = STYLES,
    after_help = EXAMPLES,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,

    /// Machines to wake: preset names, `all`, or MAC addresses.
    /// The machine running `wake` is always skipped.
    #[arg(value_name = "TARGET")]
    targets: Vec<String>,

    /// Seconds to wait for each machine to answer (with --sleep: to stop)
    #[arg(short, long, value_name = "SECS", default_value = DEFAULT_WAIT_SECS,
          value_parser = parse_secs)]
    wait: Duration,

    /// Don't wait for the machine to answer (with --sleep: to stop)
    #[arg(short = 'W', long, conflicts_with = "wait")]
    no_wait: bool,

    /// TCP endpoint that means "awake" (one target only)
    #[arg(long, value_name = "IP:PORT")]
    check: Option<SocketAddrV4>,

    /// Send even if the machine already answers (with --sleep: even if it doesn't)
    #[arg(short, long)]
    force: bool,

    /// Put the machines to sleep over SSH instead of waking them
    #[arg(long, requires = "targets", conflicts_with_all = ["check", "broadcast", "port"])]
    sleep: bool,

    /// Broadcast address for the magic packet
    #[arg(long, value_name = "IPV4", default_value_t = presets::LAN_BROADCAST)]
    broadcast: Ipv4Addr,

    /// UDP port for the magic packet
    #[arg(long, default_value_t = presets::WOL_PORT, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,

    /// Print only errors
    #[arg(short, long, global = true)]
    quiet: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the machines wake knows about
    List,
    /// Show which machines are up
    Status,
    /// Update wake to the latest release
    SelfUpdate {
        /// Only report whether an update is available
        #[arg(long)]
        check: bool,
    },
}

fn parse_secs(value: &str) -> Result<Duration, String> {
    match value.parse::<f64>() {
        Ok(s) if s.is_finite() && s > 0.0 && s <= 86_400.0 => Ok(Duration::from_secs_f64(s)),
        _ => Err("must be a number of seconds between 0 and 86400".into()),
    }
}

struct Target {
    name: String,
    macs: Vec<[u8; 6]>,
    check: Option<(SocketAddrV4, &'static str)>,
    bmc: Option<Ipv4Addr>,
    hint: Option<&'static str>,
}

impl Target {
    fn from_preset(p: &Preset) -> Self {
        Target {
            name: p.name.into(),
            macs: p.macs.to_vec(),
            check: Some((SocketAddrV4::new(p.ip, p.check.0), p.check.1)),
            bmc: p.bmc,
            hint: Some(p.hint),
        }
    }
}

/// Returns the targets to wake and the names skipped as this machine.
fn resolve(
    args: &[String],
    local: &std::collections::HashSet<[u8; 6]>,
) -> Result<(Vec<Target>, Vec<String>), String> {
    let mut targets: Vec<Target> = Vec::new();
    let mut skipped = Vec::new();
    let mut add = |t: Target, skipped: &mut Vec<String>| {
        if targets.iter().any(|o| o.name == t.name) || skipped.contains(&t.name) {
            return;
        }
        if t.macs.iter().any(|m| local.contains(m)) {
            skipped.push(t.name);
        } else {
            targets.push(t);
        }
    };
    for arg in args {
        if arg.eq_ignore_ascii_case("all") {
            PRESETS
                .iter()
                .for_each(|p| add(Target::from_preset(p), &mut skipped));
        } else if let Some(p) = presets::find(arg) {
            add(Target::from_preset(p), &mut skipped);
        } else {
            let mac = presets::parse_mac(arg).map_err(|e| {
                let names: Vec<_> = PRESETS.iter().map(|p| p.name).collect();
                format!("{e}\n  presets: {}, all", names.join(", "))
            })?;
            let preset = PRESETS.iter().find(|p| p.macs.contains(&mac));
            match preset {
                Some(p) => add(Target::from_preset(p), &mut skipped),
                None => add(
                    Target {
                        name: format_mac(&mac),
                        macs: vec![mac],
                        check: None,
                        bmc: None,
                        hint: None,
                    },
                    &mut skipped,
                ),
            }
        }
    }
    Ok((targets, skipped))
}

/// Like `resolve`, for `--sleep`: every target must be a preset that supports it.
#[allow(clippy::type_complexity)]
fn resolve_sleep(
    args: &[String],
    local: &std::collections::HashSet<[u8; 6]>,
) -> Result<(Vec<(&'static Preset, &'static Sleep)>, Vec<String>), String> {
    let supported: Vec<_> = PRESETS
        .iter()
        .filter(|p| p.sleep.is_some())
        .map(|p| p.name)
        .collect();
    let supported = supported.join(", ");
    if args.iter().any(|a| a.eq_ignore_ascii_case("all")) {
        return Err(format!(
            "--sleep needs machine names, not `all` (it works with: {supported})"
        ));
    }
    let (resolved, _) = resolve(args, &std::collections::HashSet::new())?;
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for t in resolved {
        let Some((p, s)) = presets::find(&t.name).and_then(|p| Some((p, p.sleep.as_ref()?))) else {
            return Err(format!(
                "`{}` can't be put to sleep by wake (--sleep works with: {supported})",
                t.name
            ));
        };
        if p.macs.iter().any(|m| local.contains(m)) {
            skipped.push(t.name);
        } else {
            targets.push((p, s));
        }
    }
    Ok((targets, skipped))
}

/// Spinners on stderr, permanent result lines that survive them.
struct Ui {
    mp: MultiProgress,
    quiet: bool,
    width: usize,
}

impl Ui {
    fn new(quiet: bool, width: usize) -> Self {
        let mp = MultiProgress::new();
        if quiet {
            mp.set_draw_target(ProgressDrawTarget::hidden());
        }
        Ui { mp, quiet, width }
    }

    fn line(&self, glyph: StyledObject<Emoji>, name: &str, msg: impl std::fmt::Display) {
        if !self.quiet {
            self.emit(glyph, name, msg);
        }
    }

    /// Like `line`, but shown even with --quiet.
    fn error(&self, glyph: StyledObject<Emoji>, name: &str, msg: impl std::fmt::Display) {
        self.emit(glyph, name, msg);
    }

    fn emit(&self, glyph: StyledObject<Emoji>, name: &str, msg: impl std::fmt::Display) {
        let line = format!(
            "{glyph} {} {msg}",
            style(format!("{name:<w$}", w = self.width)).bold()
        );
        if self.mp.is_hidden() {
            if self.quiet {
                eprintln!("{line}")
            } else {
                println!("{line}")
            }
        } else {
            let _ = self.mp.println(line);
        }
    }

    fn spinner(&self, name: &str, msg: String) -> ProgressBar {
        let pb = self.mp.add(ProgressBar::new_spinner());
        pb.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {prefix:.bold} {msg} {elapsed:.dim}")
                .unwrap()
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]),
        );
        pb.set_prefix(format!("{name:<w$}", w = self.width));
        pb.set_message(msg);
        pb.enable_steady_tick(Duration::from_millis(80));
        pb
    }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else {
        format!("{s:.0}s")
    }
}

fn wake(cli: &Cli) -> Result<bool, String> {
    let (mut targets, skipped) = resolve(&cli.targets, &net::local_macs())?;
    if let Some(check) = cli.check {
        if targets.len() + skipped.len() != 1 {
            return Err("--check needs exactly one target".into());
        }
        if let Some(t) = targets.first_mut() {
            t.check = Some((check, "port"));
        }
    }
    let width = targets
        .iter()
        .map(|t| t.name.len())
        .chain(skipped.iter().map(String::len))
        .max()
        .unwrap_or(0);
    let ui = Ui::new(cli.quiet, width);
    for name in &skipped {
        ui.line(
            style(SKIP).dim(),
            name,
            style("is this machine, skipping").dim(),
        );
    }
    let results: Vec<bool> = thread::scope(|s| {
        let handles: Vec<_> = targets
            .iter()
            .map(|t| s.spawn(|| wake_one(cli, &ui, t)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .collect()
    });
    Ok(results.into_iter().all(|ok| ok))
}

fn wake_one(cli: &Cli, ui: &Ui, t: &Target) -> bool {
    let name = t.name.as_str();
    if let (Some((addr, service)), false) = (t.check, cli.force) {
        let pb = ui.spinner(name, format!("checking {service} on {addr}"));
        let up = net::probe(addr, PRECHECK_TIMEOUT).is_ok();
        pb.finish_and_clear();
        if up {
            ui.line(
                style(UP).green(),
                name,
                format!(
                    "already awake {}",
                    style(format!("· {service} answered")).dim()
                ),
            );
            return true;
        }
    }

    let dest = SocketAddrV4::new(cli.broadcast, cli.port);
    for mac in &t.macs {
        if let Err(e) = net::send_magic_packet(mac, dest) {
            ui.error(
                style(FAIL).red(),
                name,
                style(format!("couldn't send to {dest}: {e}")).red(),
            );
            return false;
        }
    }
    let macs = t.macs.iter().map(format_mac).collect::<Vec<_>>().join(", ");
    let wait_for = t.check.filter(|_| !cli.no_wait);
    let glyph = if wait_for.is_some() {
        style(SENT).cyan()
    } else {
        style(OK).green()
    };
    ui.line(
        glyph,
        name,
        format!(
            "magic packet sent {}",
            style(format!("· {macs} → {dest}")).dim()
        ),
    );

    if let Some(bmc) = t.bmc {
        ipmi_power_on(ui, name, bmc);
    }

    let Some((addr, service)) = wait_for else {
        return true;
    };
    let pb = ui.spinner(name, format!("waiting for {service} on {addr}"));
    let result = net::wait_until_up(addr, cli.wait);
    pb.finish_and_clear();
    match result {
        Ok(after) => {
            ui.line(
                style(OK).green(),
                name,
                format!(
                    "awake after {} {}",
                    secs(after),
                    style(format!("· {service} answered")).dim()
                ),
            );
            true
        }
        Err(last) => {
            ui.error(
                style(FAIL).red(),
                name,
                format!(
                    "{} {}",
                    style(format!(
                        "no answer from {service} on {addr} within {}",
                        secs(cli.wait)
                    ))
                    .red(),
                    style(format!("({last})")).dim()
                ),
            );
            if let Some(hint) = t.hint {
                ui.error(style(WARN).yellow(), "", style(hint).yellow());
            }
            false
        }
    }
}

/// Optional: asks the BMC to power the machine on, when credentials are set.
fn ipmi_power_on(ui: &Ui, name: &str, bmc: Ipv4Addr) {
    let Ok(user) = std::env::var("WAKE_IPMI_USER") else {
        return;
    };
    if std::env::var_os("IPMI_PASSWORD").is_none() {
        ui.line(
            style(WARN).yellow(),
            name,
            style("WAKE_IPMI_USER is set but IPMI_PASSWORD isn't; skipping IPMI").yellow(),
        );
        return;
    }
    let pb = ui.spinner(name, format!("asking BMC {bmc} to power on"));
    // -E reads the password from IPMI_PASSWORD, keeping it off the command line.
    let out = Command::new("ipmitool")
        .args([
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
        ])
        .output();
    pb.finish_and_clear();
    match out {
        Ok(o) if o.status.success() => ui.line(
            style(OK).green(),
            name,
            format!("BMC power-on requested {}", style(format!("· {bmc}")).dim()),
        ),
        Ok(o) => ui.error(
            style(FAIL).red(),
            name,
            style(format!(
                "ipmitool: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
            .red(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ui.line(
            style(WARN).yellow(),
            name,
            style("ipmitool isn't installed; skipped BMC power-on").yellow(),
        ),
        Err(e) => ui.error(
            style(FAIL).red(),
            name,
            style(format!("ipmitool: {e}")).red(),
        ),
    }
}

fn sleep(cli: &Cli) -> Result<bool, String> {
    let (targets, skipped) = resolve_sleep(&cli.targets, &net::local_macs())?;
    let width = targets
        .iter()
        .map(|(p, _)| p.name.len())
        .chain(skipped.iter().map(String::len))
        .max()
        .unwrap_or(0);
    let ui = Ui::new(cli.quiet, width);
    for name in &skipped {
        ui.line(
            style(SKIP).dim(),
            name,
            style("is this machine, skipping").dim(),
        );
    }
    // One at a time: ssh needs the terminal for sudo's password prompt.
    let mut ok = true;
    for (p, s) in targets {
        ok &= sleep_one(cli, &ui, "ssh", p.name, s, p.check.0);
    }
    Ok(ok)
}

fn sleep_one(cli: &Cli, ui: &Ui, ssh: &str, name: &str, sleep: &Sleep, port: u16) -> bool {
    let addr = match net::resolve_v4(sleep.host, port) {
        Ok(addr) => addr,
        Err(e) => {
            ui.error(
                style(FAIL).red(),
                name,
                style(format!("couldn't resolve {}: {e}", sleep.host)).red(),
            );
            return false;
        }
    };
    let at = format!("{}:{port} ({})", sleep.host, addr.ip());
    if !cli.force {
        let pb = ui.spinner(name, format!("checking SSH on {at}"));
        let up = net::probe(addr, SLEEP_PRECHECK_TIMEOUT).is_ok();
        pb.finish_and_clear();
        if !up {
            ui.line(
                style(DOWN).dim(),
                name,
                format!(
                    "already asleep or off {}",
                    style(format!("· no SSH on {at}")).dim()
                ),
            );
            return true;
        }
    }

    ui.line(
        style(SENT).cyan(),
        name,
        format!(
            "asking it to sleep {}",
            style(format!(
                "· ssh {}@{} {}",
                sleep.user, sleep.host, sleep.command
            ))
            .dim()
        ),
    );
    match ssh::run(ssh, name, sleep, port) {
        Ok(s) if s.success() => {}
        // 255 is ssh's own failure. If SSH no longer answers, the machine most
        // likely fell asleep before ssh heard the command finish.
        Ok(s) if s.code() == Some(255) && net::probe(addr, SLEEP_PRECHECK_TIMEOUT).is_err() => {
            ui.line(
                style(WARN).yellow(),
                name,
                style("ssh lost the connection, and SSH no longer answers").dim(),
            );
        }
        Ok(s) => {
            ui.error(
                style(FAIL).red(),
                name,
                style(format!("ssh failed ({s})")).red(),
            );
            if s.code() == Some(255) {
                ui.error(
                    style(WARN).yellow(),
                    "",
                    style(format!(
                        "Is this machine's SSH key authorized for {}@{}? \
                         If {name} was reinstalled, its pinned host key in wake needs updating.",
                        sleep.user, sleep.host
                    ))
                    .yellow(),
                );
            }
            return false;
        }
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "ssh isn't installed (it needs an OpenSSH client)".to_string()
            } else {
                format!("couldn't run ssh: {e}")
            };
            ui.error(style(FAIL).red(), name, style(msg).red());
            return false;
        }
    }

    if cli.no_wait {
        ui.line(style(OK).green(), name, "sleep requested");
        return true;
    }
    let pb = ui.spinner(name, format!("waiting for SSH on {at} to stop"));
    let result = net::wait_until_down(addr, cli.wait);
    pb.finish_and_clear();
    match result {
        Some(after) => {
            ui.line(
                style(OK).green(),
                name,
                format!(
                    "asleep after {} {}",
                    secs(after),
                    style("· SSH stopped answering").dim()
                ),
            );
            true
        }
        None => {
            ui.error(
                style(FAIL).red(),
                name,
                style(format!(
                    "SSH on {at} still answers after {}",
                    secs(cli.wait)
                ))
                .red(),
            );
            false
        }
    }
}

fn list() {
    let local = net::local_macs();
    println!("{}", style("Machines").green().bold());
    for p in PRESETS {
        let me = p.macs.iter().any(|m| local.contains(m));
        println!(
            "  {} {}{}",
            style(format!("{:<9}", p.name)).cyan().bold(),
            p.description,
            if me {
                style(" (this machine)").magenta().to_string()
            } else {
                String::new()
            }
        );
        let macs = p.macs.iter().map(format_mac).collect::<Vec<_>>().join(", ");
        println!(
            "  {:9} {}",
            "",
            style(format!(
                "{macs} · {} {}:{} · also {}{}",
                p.check.1,
                p.ip,
                p.check.0,
                p.aliases.join(", "),
                if p.sleep.is_some() { " · --sleep" } else { "" }
            ))
            .dim()
        );
    }
    println!(
        "\n  {} wake {} {}",
        style("Usage:").green().bold(),
        style("<TARGET>...").cyan(),
        style("(wake --help for more)").dim()
    );
}

fn status(quiet: bool) -> bool {
    let local = net::local_macs();
    let width = PRESETS.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let ui = Ui::new(quiet, width);
    let up: Vec<bool> = thread::scope(|s| {
        let handles: Vec<_> = PRESETS
            .iter()
            .map(|p| {
                let ui = &ui;
                let local = &local;
                s.spawn(move || {
                    let addr = SocketAddrV4::new(p.ip, p.check.0);
                    if p.macs.iter().any(|m| local.contains(m)) {
                        ui.line(style(UP).green(), p.name, style("this machine").magenta());
                        return true;
                    }
                    let pb = ui.spinner(p.name, format!("checking {} on {addr}", p.check.1));
                    let ok = net::probe(addr, Duration::from_secs(2)).is_ok();
                    pb.finish_and_clear();
                    if ok {
                        ui.line(
                            style(UP).green(),
                            p.name,
                            format!(
                                "{} {}",
                                style("up").green(),
                                style(format!("· {} on {addr}", p.check.1)).dim()
                            ),
                        );
                    } else {
                        ui.line(
                            style(DOWN).dim(),
                            p.name,
                            format!(
                                "{} {}",
                                style("down").dim(),
                                style(format!("· no {} on {addr}", p.check.1)).dim()
                            ),
                        );
                    }
                    ok
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .collect()
    });
    up.into_iter().all(|u| u)
}

fn main() -> ExitCode {
    let _ = ctrlc::set_handler(|| {
        let _ = console::Term::stderr().show_cursor();
        std::process::exit(130);
    });
    let cli = Cli::parse();
    let result = match &cli.command {
        Some(Cmd::List) => {
            list();
            Ok(true)
        }
        Some(Cmd::Status) => Ok(status(cli.quiet)),
        Some(Cmd::SelfUpdate { check }) => update::run(*check, cli.quiet),
        None if cli.targets.is_empty() => {
            list();
            Ok(true)
        }
        None if cli.sleep => sleep(&cli),
        None => wake(&cli),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{} {e}", style("error:").red().bold());
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::net::{SocketAddr, TcpListener};

    fn names(args: &[&str], local: &[[u8; 6]]) -> (Vec<String>, Vec<String>) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let local: HashSet<_> = local.iter().copied().collect();
        let (t, s) = resolve(&args, &local).unwrap();
        (t.into_iter().map(|t| t.name).collect(), s)
    }

    #[test]
    fn all_skips_this_machine_and_dedupes() {
        let totoro = PRESETS[0].macs[0];
        assert_eq!(
            names(&["all", "pc", "totoro", "studio"], &[totoro]),
            (
                vec!["no-face".into(), "calcifer".into(), "jiji".into()],
                vec!["totoro".into()]
            )
        );
        assert_eq!(
            names(
                &["all", "jiji", "steam"],
                &[[0x5c, 0xba, 0x75, 0xea, 0x85, 0x9b]]
            ),
            (
                vec!["totoro".into(), "no-face".into(), "calcifer".into()],
                vec!["jiji".into()]
            )
        );
    }

    #[test]
    fn totoro_aliases_and_mac_resolve_to_one_canonical_target() {
        assert_eq!(
            names(&["pc", "Totoro", "windows", "74:56:3C:B4:F5:4E"], &[]),
            (vec!["totoro".into()], vec![])
        );
    }

    #[test]
    fn jiji_aliases_and_wifi_mac_resolve_to_one_ssh_target() {
        let args = [
            "JiJi",
            "STEAM",
            "steam-machine",
            "steamos",
            "5C:BA:75:EA:85:9B",
        ]
        .map(String::from);
        let (targets, skipped) = resolve(&args, &HashSet::new()).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(targets.len(), 1);
        let target = &targets[0];
        assert_eq!(target.name, "jiji");
        assert_eq!(target.macs, vec![[0x5c, 0xba, 0x75, 0xea, 0x85, 0x9b]]);
        assert_eq!(
            target.check,
            Some((SocketAddrV4::new(Ipv4Addr::new(192, 168, 50, 9), 22), "SSH"))
        );
        assert!(target.bmc.is_none());
    }

    #[test]
    fn a_preset_mac_resolves_to_the_preset_and_others_stay_custom() {
        assert_eq!(
            names(&["9C-6B-00-45-2B-C1"], &[]).0,
            vec!["calcifer".to_string()]
        );
        assert_eq!(
            names(&["021122334455"], &[]).0,
            vec!["02:11:22:33:44:55".to_string()]
        );
    }

    #[test]
    fn sleep_accepts_only_presets_that_support_it() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let jiji_mac = [0x5c, 0xba, 0x75, 0xea, 0x85, 0x9b];
        let (targets, skipped) = resolve_sleep(
            &args(&["jiji", "Steam", "5C:BA:75:EA:85:9B"]),
            &HashSet::new(),
        )
        .unwrap();
        assert!(skipped.is_empty());
        assert_eq!(
            targets.iter().map(|(p, _)| p.name).collect::<Vec<_>>(),
            ["jiji"]
        );

        let (targets, skipped) =
            resolve_sleep(&args(&["jiji"]), &[jiji_mac].into_iter().collect()).unwrap();
        assert!(targets.is_empty());
        assert_eq!(skipped, ["jiji"]);

        for (target, want) in [
            ("totoro", "`totoro` can't be put to sleep"),
            (
                "02:11:22:33:44:55",
                "`02:11:22:33:44:55` can't be put to sleep",
            ),
            ("all", "not `all`"),
        ] {
            let err = resolve_sleep(&args(&["jiji", target]), &HashSet::new())
                .err()
                .unwrap();
            assert!(err.contains(want), "{err}");
            assert!(err.contains("works with: jiji"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn sleep_waits_for_ssh_to_stop_and_skips_machines_already_down() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let cli = Cli::try_parse_from(["wake", "jiji", "--sleep", "-w", "5"]).unwrap();
        let ui = Ui::new(true, 4);
        let sleep = Sleep {
            host: "127.0.0.1",
            ..*presets::find("jiji").unwrap().sleep.as_ref().unwrap()
        };
        let port = addr.port();
        // Stands in for an ssh that fails on its own (exit 255).
        let ssh_255 =
            std::env::temp_dir().join(format!("wake-test-ssh-255-{}", std::process::id()));
        std::fs::write(&ssh_255, "#!/bin/sh\nexit 255\n").unwrap();
        std::fs::set_permissions(
            &ssh_255,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let ssh_255 = ssh_255.to_str().unwrap();

        // `false` stands in for an ssh that fails; `true` for one that works.
        assert!(!sleep_one(&cli, &ui, "false", "jiji", &sleep, port));
        // SSH still answers, so a lost connection is a failure.
        assert!(!sleep_one(&cli, &ui, ssh_255, "jiji", &sleep, port));
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            drop(listener);
        });
        assert!(sleep_one(&cli, &ui, "true", "jiji", &sleep, port));
        closer.join().unwrap();
        // Already down, so ssh isn't run.
        assert!(sleep_one(&cli, &ui, "false", "jiji", &sleep, port));
        let forced = Cli::try_parse_from(["wake", "jiji", "--sleep", "--force", "-W"]).unwrap();
        assert!(!sleep_one(&forced, &ui, "false", "jiji", &sleep, port));
        // Lost connection and SSH no longer answers: it fell asleep.
        assert!(sleep_one(&forced, &ui, ssh_255, "jiji", &sleep, port));
        std::fs::remove_file(ssh_255).unwrap();
    }

    #[test]
    fn unknown_target_lists_presets() {
        let err = resolve(&["toaster".into()], &HashSet::new()).err().unwrap();
        assert!(
            err.contains("presets: totoro, no-face, calcifer, jiji, all"),
            "{err}"
        );
    }

    #[test]
    fn cli_parses_wait() {
        let cli = Cli::try_parse_from(["wake", "pc"]).unwrap();
        assert!(!cli.no_wait);
        assert_eq!(cli.wait, Duration::from_secs(240));
        for args in [["wake", "-w", "30", "pc"], ["wake", "pc", "-w", "30"]] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap().wait,
                Duration::from_secs(30)
            );
        }
        assert!(Cli::try_parse_from(["wake", "pc", "-w"]).is_err());
        assert!(Cli::try_parse_from(["wake", "pc", "-w", "0"]).is_err());
        assert!(Cli::try_parse_from(["wake", "status"])
            .unwrap()
            .command
            .is_some());
    }

    #[test]
    fn cli_sleep_needs_a_target_and_rejects_wake_only_options() {
        assert!(!Cli::try_parse_from(["wake"]).unwrap().sleep);
        for args in [
            &["wake", "jiji", "--sleep"][..],
            &["wake", "--sleep", "steam", "-W"],
            &["wake", "jiji", "--sleep", "-w", "30", "--force"],
        ] {
            assert!(Cli::try_parse_from(args).unwrap().sleep, "{args:?}");
        }
        assert_eq!(
            Cli::try_parse_from(["wake", "--sleep"])
                .err()
                .unwrap()
                .kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        for flag in [
            ["--check", "127.0.0.1:22"],
            ["--broadcast", "127.0.0.1"],
            ["--port", "7"],
        ] {
            assert_eq!(
                Cli::try_parse_from(["wake", "jiji", "--sleep", flag[0], flag[1]])
                    .err()
                    .unwrap()
                    .kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
    }

    #[test]
    fn cli_no_wait_conflicts_only_with_explicit_wait() {
        for flag in ["-W", "--no-wait"] {
            assert!(Cli::try_parse_from(["wake", flag, "pc"]).unwrap().no_wait);
            assert_eq!(
                Cli::try_parse_from(["wake", "pc", "--wait", "30", flag])
                    .err()
                    .unwrap()
                    .kind(),
                clap::error::ErrorKind::ArgumentConflict
            );
        }
    }
}
