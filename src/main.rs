mod update;

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::ExitCode;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Parser, Subcommand};
use console::{style, Emoji, StyledObject};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

use wake::{
    format_mac, format_secs as secs, format_uptime, Ipmi, IpmiOutcome, Machine, Readiness,
    SleepEvent, SleepMode, SleepOptions, SshConfig, Status, StatusEvent, StatusOptions, Uptime,
    UptimeError, WakeError, WakeEvent, WakeOptions, WakeTarget, WokeFrom,
};

const DEFAULT_WAIT_SECS: &str = "240";
const PRECHECK_TIMEOUT: Duration = Duration::from_millis(800);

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
  wake jiji --sleep     Ask Steam to sleep and check that SSH stays offline
  wake jiji --sleep -W  Ask Steam to sleep without checking afterwards
  wake totoro --sleep   Hibernate Totoro and check that SSH stays offline
  wake status           Show which machines are up, longest awake first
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
    /// Waking always skips the machine running `wake`.
    #[arg(value_name = "TARGET")]
    targets: Vec<String>,

    /// Seconds to wait for each machine to answer
    #[arg(short, long, value_name = "SECS", default_value = DEFAULT_WAIT_SECS,
          value_parser = parse_secs)]
    wait: Duration,

    /// Skip the wake wait or sleep verification
    #[arg(short = 'W', long, conflicts_with = "wait")]
    no_wait: bool,

    /// TCP endpoint that means "awake" (one target only)
    #[arg(long, value_name = "IP:PORT")]
    check: Option<SocketAddrV4>,

    /// Send even if the machine already answers
    #[arg(short, long)]
    force: bool,

    /// Ask the machine to sleep over SSH (Totoro hibernates), then check that SSH stays offline
    #[arg(long, requires = "targets",
          conflicts_with_all = ["wait", "check", "force", "broadcast", "port"])]
    sleep: bool,

    /// Broadcast address for the magic packet
    #[arg(long, value_name = "IPV4", default_value_t = wake::LAN_BROADCAST)]
    broadcast: Ipv4Addr,

    /// UDP port for the magic packet
    #[arg(long, default_value_t = wake::WOL_PORT, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,

    /// Print only errors
    #[arg(short, long, global = true)]
    quiet: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the machines wake knows about
    List,
    /// Show which machines are up and how long since they booted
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

/// Returns the targets to wake and the names skipped as this machine.
fn resolve(
    args: &[String],
    local: &HashSet<[u8; 6]>,
) -> Result<(Vec<WakeTarget>, Vec<String>), String> {
    let mut targets: Vec<WakeTarget> = Vec::new();
    let mut skipped = Vec::new();
    let mut add = |t: WakeTarget, skipped: &mut Vec<String>| {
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
            wake::machines().for_each(|m| add(m.into(), &mut skipped));
        } else if let Some(m) = wake::find(arg) {
            add(m.into(), &mut skipped);
        } else {
            let mac = wake::parse_mac(arg).map_err(|e| {
                let names: Vec<_> = wake::machines().map(|m| m.id()).collect();
                format!("{e}\n  presets: {}, all", names.join(", "))
            })?;
            add(WakeTarget::mac(mac), &mut skipped);
        }
    }
    Ok((targets, skipped))
}

/// Like `resolve`, for `--sleep`: every target must be a preset that supports
/// it. The machine running `wake` isn't skipped; see `sleep_order`.
fn resolve_sleep(args: &[String]) -> Result<Vec<Machine>, String> {
    let supported: Vec<_> = wake::machines()
        .filter(Machine::can_sleep)
        .map(|m| m.id())
        .collect();
    let supported = supported.join(", ");
    if args.iter().any(|a| a.eq_ignore_ascii_case("all")) {
        return Err(format!(
            "--sleep needs machine names, not `all` (it works with: {supported})"
        ));
    }
    let (resolved, _) = resolve(args, &HashSet::new())?;
    resolved
        .into_iter()
        .map(|t| {
            t.machine.filter(Machine::can_sleep).ok_or_else(|| {
                format!(
                    "`{}` can't be put to sleep by wake (--sleep works with: {supported})",
                    t.name
                )
            })
        })
        .collect()
}

/// SSH as the tool uses it: it may prompt for a key's passphrase, and it
/// connects by name only, so it works over Tailscale.
fn cli_ssh() -> SshConfig {
    SshConfig::default()
        .with_batch_mode(false)
        .with_lan_fallback(false)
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

    fn format(
        &self,
        glyph: StyledObject<Emoji>,
        name: &str,
        msg: impl std::fmt::Display,
    ) -> String {
        format!(
            "{glyph} {} {msg}",
            style(format!("{name:<w$}", w = self.width)).bold()
        )
    }

    fn emit(&self, glyph: StyledObject<Emoji>, name: &str, msg: impl std::fmt::Display) {
        self.print(self.format(glyph, name, msg));
    }

    /// A line without a machine name, unless --quiet.
    fn note(&self, glyph: StyledObject<Emoji>, msg: impl std::fmt::Display) {
        if !self.quiet {
            self.print(format!("{glyph} {msg}"));
        }
    }

    fn print(&self, line: String) {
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

/// The time since it last woke, like `7m since resume`, and details: the time
/// since boot after a resume (` · 3d 2h since boot`), or why the uptime is
/// missing (` · no uptime: …`).
fn uptime_parts(
    read: Option<Result<Uptime, UptimeError>>,
    footer: bool,
) -> (Option<String>, String) {
    match read {
        Some(Ok(u)) => match u.woke_from {
            Some(WokeFrom::Resume) => (
                Some(format!("{} since resume", format_uptime(u.awake))),
                format!(" · {} since boot", format_uptime(u.total)),
            ),
            Some(WokeFrom::Boot) => (
                Some(format!("{} since boot", format_uptime(u.total))),
                String::new(),
            ),
            _ => (
                Some(format!("{} since boot", format_uptime(u.total))),
                " · last resume unknown".into(),
            ),
        },
        // Explained once, below `wake status`; `wake <TARGET>` has room for it.
        Some(Err(UptimeError::Unauthorized { .. })) if footer => (None, " · no uptime".into()),
        Some(Err(e)) => (None, format!(" · no uptime: {e}")),
        None => (None, String::new()),
    }
}

fn clear(pb: &mut Option<ProgressBar>) {
    if let Some(pb) = pb.take() {
        pb.finish_and_clear();
    }
}

fn wake(cli: &Cli) -> Result<bool, String> {
    let (mut targets, skipped) = resolve(&cli.targets, &wake::local_macs())?;
    if let Some(check) = cli.check {
        if targets.len() + skipped.len() != 1 {
            return Err("--check needs exactly one target".into());
        }
        if let Some(t) = targets.first_mut() {
            t.readiness = Some(Readiness {
                addr: check,
                service: "port",
            });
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

fn wake_one(cli: &Cli, ui: &Ui, t: &WakeTarget) -> bool {
    let name = t.name.as_str();
    let options = WakeOptions {
        broadcast: cli.broadcast,
        port: cli.port,
        force: cli.force,
        precheck_timeout: PRECHECK_TIMEOUT,
        ipmi: Ipmi::FromEnv,
        ipmi_privilege: None,
        wait: (!cli.no_wait).then_some(cli.wait),
        uptime: !ui.quiet,
        ssh: cli_ssh(),
    };
    let waits = t.readiness.is_some() && !cli.no_wait;
    let mut pb = None;
    let result = wake::wake_with(t, &options, |event| match event {
        WakeEvent::Checking(r) => {
            pb = Some(ui.spinner(name, format!("checking {} on {}", r.service, r.addr)));
        }
        WakeEvent::ReadingUptime(ssh) => {
            if let Some(pb) = &pb {
                pb.set_message(format!("reading uptime · SSH {}@{}", ssh.user, ssh.host));
            }
        }
        WakeEvent::Sent { dest } => {
            clear(&mut pb);
            let macs = t.macs.iter().map(format_mac).collect::<Vec<_>>().join(", ");
            let glyph = if waits {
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
        }
        WakeEvent::RequestingIpmi { bmc } => {
            pb = Some(ui.spinner(name, format!("asking BMC {bmc} to power on")));
        }
        WakeEvent::Ipmi(outcome) => {
            clear(&mut pb);
            if let Some(bmc) = t.bmc {
                ipmi_line(ui, name, bmc, &outcome);
            }
        }
        WakeEvent::Waiting(r) => {
            pb = Some(ui.spinner(name, format!("waiting for {} on {}", r.service, r.addr)));
        }
        _ => {}
    });
    clear(&mut pb);
    let service = t.readiness.map_or("", |r| r.service);
    match result {
        Ok(report) if report.already_awake => {
            let (up_for, why) = uptime_parts(report.uptime, false);
            ui.line(
                style(UP).green(),
                name,
                format!(
                    "{} {}",
                    up_for.map_or("already awake".into(), |u| format!("already awake, up {u}")),
                    style(format!("· {service} answered{why}")).dim()
                ),
            );
            true
        }
        Ok(report) => {
            if let Some(after) = report.awake_after {
                ui.line(
                    style(OK).green(),
                    name,
                    format!(
                        "awake after {} {}",
                        secs(after),
                        style(format!("· {service} answered")).dim()
                    ),
                );
            }
            true
        }
        Err(WakeError::NoAnswer {
            readiness,
            waited,
            last_error,
            ..
        }) => {
            ui.error(
                style(FAIL).red(),
                name,
                format!(
                    "{} {}",
                    style(format!(
                        "no answer from {} on {} within {}",
                        readiness.service,
                        readiness.addr,
                        secs(waited)
                    ))
                    .red(),
                    style(format!("({last_error})")).dim()
                ),
            );
            if let Some(m) = t.machine {
                ui.error(style(WARN).yellow(), "", style(m.hint()).yellow());
            }
            false
        }
        Err(e) => {
            ui.error(style(FAIL).red(), name, style(e.to_string()).red());
            false
        }
    }
}

fn ipmi_line(ui: &Ui, name: &str, bmc: Ipv4Addr, outcome: &IpmiOutcome) {
    match outcome {
        IpmiOutcome::NotAttempted | IpmiOutcome::NotConfigured => {}
        IpmiOutcome::MissingPassword => ui.line(
            style(WARN).yellow(),
            name,
            style("WAKE_IPMI_USER is set but IPMI_PASSWORD isn't; skipping IPMI").yellow(),
        ),
        IpmiOutcome::Requested => ui.line(
            style(OK).green(),
            name,
            format!("BMC power-on requested {}", style(format!("· {bmc}")).dim()),
        ),
        IpmiOutcome::NotInstalled => ui.line(
            style(WARN).yellow(),
            name,
            style("ipmitool isn't installed; skipped BMC power-on").yellow(),
        ),
        IpmiOutcome::Failed(e) => ui.error(
            style(FAIL).red(),
            name,
            style(format!("ipmitool: {e}")).red(),
        ),
    }
}

fn sleep(cli: &Cli) -> Result<bool, String> {
    let targets = sleep_order(resolve_sleep(&cli.targets)?, &wake::local_macs());
    let width = targets.iter().map(|m| m.id().len()).max().unwrap_or(0);
    let ui = Ui::new(cli.quiet, width);
    let ssh = cli_ssh();
    let mut ok = true;
    for machine in targets {
        ok &= sleep_one(&ui, &ssh, machine, cli.no_wait);
    }
    Ok(ok)
}

/// Moves the machine running `wake` last, so it doesn't sleep before the
/// others' requests and checks are done.
fn sleep_order(mut targets: Vec<Machine>, local: &HashSet<[u8; 6]>) -> Vec<Machine> {
    targets.sort_by_key(|m| m.macs().iter().any(|mac| local.contains(mac)));
    targets
}

fn sleep_one(ui: &Ui, ssh: &SshConfig, machine: Machine, no_wait: bool) -> bool {
    let name = machine.id();
    let options = SleepOptions {
        verify: !no_wait,
        ssh: ssh.clone(),
    };
    let mut pb = None;
    let result = wake::sleep_with(machine, &options, |event| match event {
        SleepEvent::Requesting {
            ssh,
            mode,
            this_machine,
        } => ui.line(
            style(SENT).cyan(),
            name,
            format!(
                "asking it to {} {}",
                mode.verb(),
                style(format!(
                    "· ssh {}@{}{}",
                    ssh.user,
                    ssh.host,
                    if this_machine { " · this machine" } else { "" }
                ))
                .dim()
            ),
        ),
        SleepEvent::Verifying { addr, mode } => {
            pb = Some(ui.spinner(
                name,
                format!("checking for {} · SSH on {addr}", mode.noun()),
            ));
        }
        _ => {}
    });
    clear(&mut pb);
    match result {
        Ok(report) => {
            let msg = if report.confirmed {
                format!(
                    "SSH stayed unreachable for 5s · consistent with {}",
                    report.mode.noun()
                )
            } else {
                format!("{} request accepted", report.mode.verb())
            };
            ui.line(style(OK).green(), name, msg);
            true
        }
        Err(e) => {
            ui.error(style(FAIL).red(), name, style(e.to_string()).red());
            false
        }
    }
}

fn list() {
    let local = wake::local_macs();
    println!("{}", style("Machines").green().bold());
    for m in wake::machines() {
        let me = m.macs().iter().any(|mac| local.contains(mac));
        println!(
            "  {} {}{}",
            style(format!("{:<9}", m.id())).cyan().bold(),
            m.description(),
            if me {
                style(" (this machine)").magenta().to_string()
            } else {
                String::new()
            }
        );
        let macs = m
            .macs()
            .iter()
            .map(format_mac)
            .collect::<Vec<_>>()
            .join(", ");
        let readiness = m.readiness();
        println!(
            "  {:9} {}",
            "",
            style(format!(
                "{macs} · {} {} · also {}{}",
                readiness.service,
                readiness.addr,
                m.aliases().join(", "),
                match m.sleep_mode() {
                    Some(SleepMode::Sleep) => " · --sleep",
                    Some(SleepMode::Hibernate) => " · --sleep (hibernate)",
                    None => "",
                }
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
    let width = wake::machines().map(|m| m.id().len()).max().unwrap_or(0);
    let ui = Ui::new(quiet, width);
    let options = StatusOptions {
        uptime: !quiet,
        ssh: cli_ssh(),
        ..StatusOptions::default()
    };
    // Answered machines stay listed above the spinners, in `wake status` order.
    let live: Mutex<(Spinners, Vec<(Status, ProgressBar)>)> = Mutex::default();
    let statuses = wake::status_all_with(&options, |m, event| {
        let (spinners, answered) = &mut *live.lock().unwrap();
        match event {
            StatusEvent::Checking(r) => {
                let pb = ui.spinner(m.id(), format!("checking {} on {}", r.service, r.addr));
                spinners.insert(m.id(), pb);
            }
            StatusEvent::ReadingUptime(via) => {
                let msg = match via {
                    Some(ssh) => format!("reading uptime · SSH {}@{}", ssh.user, ssh.host),
                    None => "reading uptime".into(),
                };
                spinners
                    .entry(m.id())
                    .or_insert_with(|| ui.spinner(m.id(), String::new()))
                    .set_message(msg);
            }
            StatusEvent::Checked(s) => {
                if let Some(pb) = spinners.remove(m.id()) {
                    pb.finish_and_clear();
                    ui.mp.remove(&pb);
                }
                if ui.mp.is_hidden() {
                    return;
                }
                let mut order: Vec<Status> = answered.iter().map(|(s, _)| s.clone()).collect();
                order.push(s.clone());
                wake::sort_statuses(&mut order);
                let at = order
                    .iter()
                    .position(|o| o.machine == s.machine)
                    .unwrap_or(0);
                let row = ui.mp.insert(at, ProgressBar::new_spinner());
                row.set_style(ProgressStyle::with_template("{msg}").unwrap());
                row.finish_with_message(ui.format(status_glyph(&s), m.id(), status_message(&s)));
                answered.insert(at, (s, row));
            }
            _ => {}
        }
    });
    for (_, row) in live.into_inner().unwrap().1 {
        row.finish_and_clear();
        ui.mp.remove(&row);
    }
    for s in &statuses {
        ui.line(status_glyph(s), s.machine.id(), status_message(s));
    }
    if let Some(hint) = unauthorized_hint(&statuses, has_ssh_key()) {
        ui.note(style(WARN).yellow(), hint);
    }
    statuses.len() == wake::machines().len() && statuses.iter().all(Status::awake)
}

type Spinners<'a> = HashMap<&'a str, ProgressBar>;

fn status_glyph(s: &Status) -> StyledObject<Emoji<'static, 'static>> {
    if s.awake() {
        style(UP).green()
    } else {
        style(DOWN).dim()
    }
}

/// One footer line for every machine that refused this machine's SSH keys,
/// instead of the same reason on each line.
fn unauthorized_hint(statuses: &[Status], has_key: bool) -> Option<String> {
    let refused: Vec<String> = statuses
        .iter()
        .filter_map(|s| match &s.uptime {
            Some(Err(UptimeError::Unauthorized { user, host })) => Some(format!("{user}@{host}")),
            _ => None,
        })
        .collect();
    if refused.is_empty() {
        return None;
    }
    let to = refused.join(", ");
    Some(if has_key {
        format!(
            "no uptime: this machine's SSH key isn't authorized {}",
            style(format!("· add it for {to}")).dim()
        )
    } else {
        format!(
            "no uptime: this machine has no SSH key {}",
            style(format!(
                "· create one with ssh-keygen, then authorize it for {to}"
            ))
            .dim()
        )
    })
}

/// Whether `~/.ssh` holds one of the keys ssh offers by default.
fn has_ssh_key() -> bool {
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) else {
        return true;
    };
    let dir = std::path::Path::new(&home).join(".ssh");
    [
        "id_ed25519",
        "id_ecdsa",
        "id_rsa",
        "id_ed25519_sk",
        "id_ecdsa_sk",
        "id_dsa",
    ]
    .iter()
    .any(|k| dir.join(k).is_file())
}

/// One `wake status` line, after the machine's name.
fn status_message(s: &Status) -> String {
    let Readiness { addr, service } = s.machine.readiness();
    let (up_for, why) = uptime_parts(s.uptime.clone(), true);
    let up = style(up_for.map_or("up".into(), |u| format!("up {u}"))).green();
    match s.latency {
        None => format!(
            "{} {}",
            style("down").dim(),
            style(format!("· no {service} on {addr}")).dim()
        ),
        Some(_) if s.this_machine => format!(
            "{up} {}{}",
            style("· this machine").magenta(),
            style(why).dim()
        ),
        Some(_) => format!(
            "{up} {}",
            style(format!("· {service} on {addr}{why}")).dim()
        ),
    }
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

    #[test]
    fn unauthorized_uptimes_get_one_footer() {
        console::set_colors_enabled(false);
        let row = |id: &str, uptime| Status {
            machine: wake::find(id).unwrap(),
            this_machine: false,
            latency: Some(Duration::from_millis(5)),
            uptime,
        };
        let refused = |user: &str, host: &str| {
            Some(Err(UptimeError::Unauthorized {
                user: user.into(),
                host: host.into(),
            }))
        };
        let rows = [
            row("calcifer", refused("danteb", "calcifer.home.arpa")),
            row("jiji", Some(Err(UptimeError::TimedOut))),
            row("no-face", refused("dantebarbieri", "no-face.home.arpa")),
        ];
        assert!(status_message(&rows[0]).ends_with("· SSH on 192.168.50.100:28 · no uptime"));
        assert!(status_message(&rows[1]).ends_with("· no uptime: timed out"));
        assert_eq!(
            unauthorized_hint(&rows, false).unwrap(),
            "no uptime: this machine has no SSH key · create one with ssh-keygen, then \
             authorize it for danteb@calcifer.home.arpa, dantebarbieri@no-face.home.arpa"
        );
        assert!(unauthorized_hint(&rows, true)
            .unwrap()
            .starts_with("no uptime: this machine's SSH key isn't authorized · add it for "));
        assert_eq!(unauthorized_hint(&rows[1..2], true), None);
    }

    fn names(args: &[&str], local: &[[u8; 6]]) -> (Vec<String>, Vec<String>) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let local: HashSet<_> = local.iter().copied().collect();
        let (t, s) = resolve(&args, &local).unwrap();
        (t.into_iter().map(|t| t.name).collect(), s)
    }

    fn mac_of(name: &str) -> [u8; 6] {
        wake::find(name).unwrap().macs()[0]
    }

    #[test]
    fn all_skips_this_machine_and_dedupes() {
        assert_eq!(
            names(&["all", "pc", "totoro", "studio"], &[mac_of("totoro")]),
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
            target.readiness,
            Some(Readiness {
                addr: SocketAddrV4::new(Ipv4Addr::new(192, 168, 50, 9), 22),
                service: "SSH"
            })
        );
        assert!(target.bmc.is_none());
    }

    #[test]
    fn a_preset_mac_resolves_to_the_preset_and_others_stay_custom() {
        assert_eq!(
            names(&["9C-6B-00-45-2B-C1"], &[]).0,
            vec!["calcifer".to_string()]
        );
        let (targets, _) = resolve(&["021122334455".into()], &HashSet::new()).unwrap();
        assert_eq!(
            targets,
            [WakeTarget::mac([0x02, 0x11, 0x22, 0x33, 0x44, 0x55])]
        );
        assert_eq!(targets[0].name, "02:11:22:33:44:55");
    }

    #[test]
    fn sleep_accepts_only_presets_that_support_it() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let targets = resolve_sleep(&args(&[
            "jiji",
            "Steam",
            "pc",
            "5C:BA:75:EA:85:9B",
            "totoro",
        ]))
        .unwrap();
        assert_eq!(
            targets.iter().map(|m| m.id()).collect::<Vec<_>>(),
            ["jiji", "totoro"]
        );
        for (target, want) in [
            ("no-face", "`no-face` can't be put to sleep"),
            ("server", "`calcifer` can't be put to sleep"),
            (
                "02:11:22:33:44:55",
                "`02:11:22:33:44:55` can't be put to sleep",
            ),
            ("all", "not `all`"),
        ] {
            let err = resolve_sleep(&args(&["jiji", target])).err().unwrap();
            assert!(err.contains(want), "{err}");
            assert!(err.contains("works with: totoro, jiji"), "{err}");
        }
    }

    #[test]
    fn sleep_sends_this_machine_its_request_last() {
        let args = ["totoro", "jiji"].map(String::from);
        let local = HashSet::from([mac_of("totoro")]);
        let order = sleep_order(resolve_sleep(&args).unwrap(), &local);
        assert_eq!(
            order.iter().map(|m| m.id()).collect::<Vec<_>>(),
            ["jiji", "totoro"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn sleep_connects_to_the_split_dns_name_not_the_lan_ip() {
        use std::os::unix::fs::PermissionsExt;

        let ui = Ui::new(true, 4);
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("args");
        let record = tmp.path().join("ssh");
        std::fs::write(
            &record,
            format!(
                "#!/bin/sh\n[ \"$1\" = -V ] && exit 0\nprintf '%s\\n' \"$@\" > '{}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (name, user) in [("jiji", "deck"), ("totoro", "Dante")] {
            let machine = wake::find(name).unwrap();
            assert!(sleep_one(
                &ui,
                &cli_ssh().with_program(&record),
                machine,
                true
            ));
            let args = std::fs::read_to_string(&out).unwrap();
            let args: Vec<_> = args.lines().collect();
            assert_eq!(args[args.len() - 2], format!("{name}.home.arpa"));
            assert!(args.windows(2).any(|w| w == ["-l", user]), "{args:?}");
            assert!(args.windows(2).any(|w| w == ["-p", "22"]), "{args:?}");
            assert!(!args.contains(&"BatchMode=yes"), "{args:?}");
            let ip = machine.ip().to_string();
            assert!(!args.iter().any(|a| a.contains(&ip)), "{args:?}");
        }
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
            &["wake", "--sleep", "steam", "-q"],
            &["wake", "jiji", "--sleep", "-W"],
            &["wake", "jiji", "--sleep", "--no-wait"],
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
            &["-w", "30"][..],
            &["--force"],
            &["--check", "127.0.0.1:22"],
            &["--broadcast", "127.0.0.1"],
            &["--port", "7"],
        ] {
            assert_eq!(
                Cli::try_parse_from(["wake", "jiji", "--sleep"].iter().chain(flag))
                    .err()
                    .unwrap()
                    .kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{flag:?}"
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
