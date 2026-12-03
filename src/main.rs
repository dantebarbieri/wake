mod net;
mod presets;
mod sleep_check;
mod ssh;
mod update;
mod uptime;

use std::cmp::Reverse;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Parser, Subcommand};
use console::{style, Emoji, StyledObject};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

use presets::{format_mac, Preset, Sleep, Ssh, PRESETS};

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
  wake status           Show which machines are up, longest uptime first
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

struct Target {
    name: String,
    macs: Vec<[u8; 6]>,
    check: Option<(SocketAddrV4, &'static str)>,
    bmc: Option<Ipv4Addr>,
    ssh: Option<&'static Ssh>,
    hint: Option<&'static str>,
}

impl Target {
    fn from_preset(p: &'static Preset) -> Self {
        Target {
            name: p.name.into(),
            macs: p.macs.to_vec(),
            check: Some((SocketAddrV4::new(p.ip, p.check.0), p.check.1)),
            bmc: p.bmc,
            ssh: p.ssh.as_ref(),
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
                        ssh: None,
                        hint: None,
                    },
                    &mut skipped,
                ),
            }
        }
    }
    Ok((targets, skipped))
}

type SleepTarget = (&'static Preset, &'static Ssh, &'static Sleep);

/// Like `resolve`, for `--sleep`: every target must be a preset that supports
/// it. The machine running `wake` isn't skipped; see `sleep_order`.
fn resolve_sleep(args: &[String]) -> Result<Vec<SleepTarget>, String> {
    let supported: Vec<_> = PRESETS
        .iter()
        .filter(|p| p.ssh.is_some() && p.sleep.is_some())
        .map(|p| p.name)
        .collect();
    let supported = supported.join(", ");
    if args.iter().any(|a| a.eq_ignore_ascii_case("all")) {
        return Err(format!(
            "--sleep needs machine names, not `all` (it works with: {supported})"
        ));
    }
    let (resolved, _) = resolve(args, &std::collections::HashSet::new())?;
    resolved
        .into_iter()
        .map(|t| {
            presets::find(&t.name)
                .and_then(|p| Some((p, p.ssh.as_ref()?, p.sleep.as_ref()?)))
                .ok_or_else(|| {
                    format!(
                        "`{}` can't be put to sleep by wake (--sleep works with: {supported})",
                        t.name
                    )
                })
        })
        .collect()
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

/// The formatted uptime, or details saying why it's missing (` · no uptime: …`).
fn uptime_parts(read: Option<Result<Duration, String>>) -> (Option<String>, String) {
    match read {
        Some(Ok(d)) => (Some(uptime::format(d)), String::new()),
        Some(Err(e)) => (None, format!(" · no uptime: {e}")),
        None => (None, String::new()),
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
        let read = match t.ssh {
            Some(ssh) if up && !ui.quiet => {
                pb.set_message(format!("reading uptime · SSH {}@{}", ssh.user, ssh.host));
                Some(uptime::remote("ssh", name, ssh))
            }
            _ => None,
        };
        pb.finish_and_clear();
        if up {
            let (up_for, why) = uptime_parts(read);
            ui.line(
                style(UP).green(),
                name,
                format!(
                    "{} {}",
                    up_for.map_or("already awake".into(), |u| format!("already awake, up {u}")),
                    style(format!("· {service} answered{why}")).dim()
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
    let result = net::wait_until_up(addr, cli.wait, || {
        for mac in &t.macs {
            // The initial burst succeeded; retries are best-effort for each MAC.
            let _ = net::send_magic_packet(mac, dest);
        }
    });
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
    let targets = sleep_order(resolve_sleep(&cli.targets)?, &net::local_macs());
    let width = targets
        .iter()
        .map(|((p, _, _), _)| p.name.len())
        .max()
        .unwrap_or(0);
    let ui = Ui::new(cli.quiet, width);
    let mut ok = true;
    for ((p, ssh, s), me) in targets {
        ok &= sleep_one(&ui, "ssh", p.name, ssh, s, cli.no_wait, me);
    }
    Ok(ok)
}

/// Flags the machine running `wake` and moves it last, so it doesn't sleep
/// before the others' requests and checks are done.
fn sleep_order(
    targets: Vec<SleepTarget>,
    local: &std::collections::HashSet<[u8; 6]>,
) -> Vec<(SleepTarget, bool)> {
    let mut targets: Vec<_> = targets
        .into_iter()
        .map(|t| (t, t.0.macs.iter().any(|m| local.contains(m))))
        .collect();
    targets.sort_by_key(|(_, me)| *me);
    targets
}

/// A machine can't watch itself go offline, so `this_machine` skips the checks.
fn sleep_one(
    ui: &Ui,
    program: &str,
    name: &str,
    ssh: &Ssh,
    sleep: &Sleep,
    no_wait: bool,
    this_machine: bool,
) -> bool {
    ui.line(
        style(SENT).cyan(),
        name,
        format!(
            "asking it to {} {}",
            sleep.mode.verb(),
            style(format!(
                "· ssh {}@{}{}",
                ssh.user,
                ssh.host,
                if this_machine { " · this machine" } else { "" }
            ))
            .dim()
        ),
    );
    match request_sleep(ui, program, name, ssh, sleep, no_wait || this_machine) {
        Ok(msg) => {
            ui.line(style(OK).green(), name, msg);
            true
        }
        Err(msg) => {
            ui.error(style(FAIL).red(), name, style(msg).red());
            false
        }
    }
}

fn request_sleep(
    ui: &Ui,
    program: &str,
    name: &str,
    ssh: &Ssh,
    sleep: &Sleep,
    no_wait: bool,
) -> Result<String, String> {
    let (verb, noun) = (sleep.mode.verb(), sleep.mode.noun());
    let request = |what: &str, reason: Option<String>| match reason {
        Some(reason) => format!("{verb} request {what} · {reason}"),
        None => format!("{verb} request {what}"),
    };
    let endpoint = if no_wait {
        None
    } else {
        // Local before remote, so a missing ssh isn't reported as a network problem.
        ssh::installed(program).map_err(|e| request("not sent", Some(e)))?;
        Some(
            sleep_check::reachable_endpoint(ssh.host, ssh.port)
                .map_err(|e| request("not sent", Some(e)))?,
        )
    };
    match ssh::run(program, name, ssh, sleep.command, endpoint) {
        ssh::Outcome::Accepted => (),
        ssh::Outcome::NotSent(reason) => return Err(request("not sent", Some(reason))),
        ssh::Outcome::Failed(reason) => return Err(request("failed", reason)),
        // No remote exit status: later loss of connectivity cannot prove dispatch.
        ssh::Outcome::Unconfirmed(reason) => return Err(request("unconfirmed", reason)),
    }
    let Some(addr) = endpoint else {
        return Ok(request("accepted", None));
    };
    let window = sleep.mode.window();
    let pb = ui.spinner(name, format!("checking for {noun} · SSH on {addr}"));
    let observation = sleep_check::observe(addr, window);
    pb.finish_and_clear();
    match observation {
        sleep_check::Observation::SustainedLoss => Ok(format!(
            "SSH stayed unreachable for 5s · consistent with {noun}"
        )),
        sleep_check::Observation::StillReachable => Err(format!(
            "{noun} not confirmed · SSH still answers after {}",
            secs(window)
        )),
        sleep_check::Observation::BriefLoss => Err(format!(
            "{noun} not confirmed · SSH didn't stay unreachable for 5s"
        )),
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
                match p.sleep.as_ref().map(|s| s.mode) {
                    Some(presets::Mode::Sleep) => " · --sleep",
                    Some(presets::Mode::Hibernate) => " · --sleep (hibernate)",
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

/// One `wake status` line, printed once every machine has been checked.
struct Row {
    name: &'static str,
    /// How long the check took to answer, or `None` if the machine is down.
    latency: Option<Duration>,
    uptime: Option<Duration>,
    msg: String,
}

/// Longest uptime first, then machines that are up without one; the quicker
/// answer breaks ties. Down machines stay in preset order at the end.
fn sort_status(rows: &mut [Row]) {
    rows.sort_by_key(|r| (r.latency.is_none(), Reverse(r.uptime), r.latency));
}

fn status(quiet: bool) -> bool {
    let local = net::local_macs();
    let width = PRESETS.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let ui = Ui::new(quiet, width);
    let mut rows: Vec<Row> = thread::scope(|s| {
        let handles: Vec<_> = PRESETS
            .iter()
            .map(|p| {
                let (ui, me) = (&ui, p.macs.iter().any(|m| local.contains(m)));
                s.spawn(move || status_row(ui, p, me))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    sort_status(&mut rows);
    for row in &rows {
        let glyph = if row.latency.is_some() {
            style(UP).green()
        } else {
            style(DOWN).dim()
        };
        ui.line(glyph, row.name, &row.msg);
    }
    rows.len() == PRESETS.len() && rows.iter().all(|r| r.latency.is_some())
}

fn status_row(ui: &Ui, p: &'static Preset, this_machine: bool) -> Row {
    let (addr, service) = (SocketAddrV4::new(p.ip, p.check.0), p.check.1);
    let pb = ui.spinner(p.name, format!("checking {service} on {addr}"));
    let latency = if this_machine {
        Some(Duration::ZERO)
    } else {
        let start = Instant::now();
        net::probe(addr, Duration::from_secs(2))
            .ok()
            .map(|()| start.elapsed())
    };
    let read = match &p.ssh {
        Some(ssh) if latency.is_some() && !ui.quiet => Some(if this_machine {
            pb.set_message("reading uptime");
            uptime::local(ssh.uptime)
        } else {
            pb.set_message(format!("reading uptime · SSH {}@{}", ssh.user, ssh.host));
            uptime::remote("ssh", p.name, ssh)
        }),
        _ => None,
    };
    pb.finish_and_clear();
    let uptime = read.as_ref().and_then(|r| r.as_ref().ok()).copied();
    let (up_for, why) = uptime_parts(read);
    let up = style(up_for.map_or("up".into(), |u| format!("up {u}"))).green();
    let msg = match latency {
        None => format!(
            "{} {}",
            style("down").dim(),
            style(format!("· no {service} on {addr}")).dim()
        ),
        Some(_) if this_machine => format!(
            "{up} {}{}",
            style("· this machine").magenta(),
            style(why).dim()
        ),
        Some(_) => format!(
            "{up} {}",
            style(format!("· {service} on {addr}{why}")).dim()
        ),
    };
    Row {
        name: p.name,
        latency,
        uptime,
        msg,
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
    use std::collections::HashSet;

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
        let targets = resolve_sleep(&args(&[
            "jiji",
            "Steam",
            "pc",
            "5C:BA:75:EA:85:9B",
            "totoro",
        ]))
        .unwrap();
        assert_eq!(
            targets.iter().map(|(p, _, _)| p.name).collect::<Vec<_>>(),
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
        let local = HashSet::from([PRESETS[0].macs[0]]);
        let order = sleep_order(resolve_sleep(&args).unwrap(), &local);
        assert_eq!(
            order
                .iter()
                .map(|((p, _, _), me)| (p.name, *me))
                .collect::<Vec<_>>(),
            [("jiji", false), ("totoro", true)]
        );
    }

    #[test]
    fn status_puts_the_longest_uptime_first_and_down_machines_last() {
        let row = |name, latency: Option<u64>, uptime: Option<u64>| Row {
            name,
            latency: latency.map(Duration::from_millis),
            uptime: uptime.map(|h| Duration::from_secs(h * 3_600)),
            msg: String::new(),
        };
        let mut rows = [
            row("down-a", None, None),
            row("no-uptime", Some(1), None),
            row("this-machine", Some(0), Some(3)),
            row("down-b", None, None),
            row("slow-and-old", Some(40), Some(240)),
            row("tie-slow", Some(9), Some(3)),
            row("no-uptime-slow", Some(30), None),
        ];
        sort_status(&mut rows);
        assert_eq!(
            rows.map(|r| r.name),
            [
                "slow-and-old",
                "this-machine",
                "tie-slow",
                "no-uptime",
                "no-uptime-slow",
                "down-a",
                "down-b",
            ]
        );
    }

    /// An executable shell script standing in for ssh, which `ssh -V` finds.
    #[cfg(unix)]
    fn fake_ssh(name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("wake-test-ssh-{name}-{}", std::process::id()));
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = -V ] && exit 0\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn no_wait_sleep_names_only_the_dispatch_outcome() {
        let ui = Ui::new(true, 4);
        let jiji = presets::find("jiji").unwrap();
        let sleep = jiji.sleep.as_ref().unwrap();
        // -W bypasses both the baseline and the observation.
        let unreachable = Ssh {
            host: "jiji.invalid",
            ..*jiji.ssh.as_ref().unwrap()
        };
        let lost = fake_ssh("255", "echo 'ssh: connection lost' >&2; exit 255");
        let denied = fake_ssh(
            "denied",
            "echo 'deck@jiji.invalid: Permission denied (publickey).' >&2; exit 255",
        );
        let steam = fake_ssh(
            "steam",
            "echo 'Steam is not running or ready for deck' >&2; exit 1",
        );
        let killed = fake_ssh("killed", "kill -TERM $$");
        for (ssh, want) in [
            ("true", Ok("sleep request accepted")),
            ("false", Err("sleep request failed")),
            (
                steam.to_str().unwrap(),
                Err("sleep request failed · Steam is not running or ready for deck"),
            ),
            (
                lost.to_str().unwrap(),
                Err("sleep request unconfirmed · connection lost"),
            ),
            (
                denied.to_str().unwrap(),
                Err("sleep request not sent · this machine's SSH key isn't authorized for deck@jiji.invalid"),
            ),
            (killed.to_str().unwrap(), Err("sleep request unconfirmed")),
            (
                "/nonexistent/ssh",
                Err("sleep request not sent · ssh isn't installed (install an OpenSSH client)"),
            ),
        ] {
            assert_eq!(
                request_sleep(&ui, ssh, "jiji", &unreachable, sleep, true),
                want.map(String::from).map_err(String::from),
                "{ssh}"
            );
        }
        for path in [lost, denied, steam, killed] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn verified_sleep_reports_a_missing_ssh_before_the_network() {
        let ui = Ui::new(true, 4);
        let jiji = presets::find("jiji").unwrap();
        let sleep = jiji.sleep.as_ref().unwrap();
        let unreachable = Ssh {
            host: "jiji.invalid",
            ..*jiji.ssh.as_ref().unwrap()
        };
        assert_eq!(
            request_sleep(&ui, "/nonexistent/ssh", "jiji", &unreachable, sleep, false).unwrap_err(),
            "sleep request not sent · ssh isn't installed (install an OpenSSH client)"
        );
        assert_eq!(
            request_sleep(&ui, "true", "jiji", &unreachable, sleep, false).unwrap_err(),
            "sleep request not sent · can't resolve jiji.invalid"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sleep_connects_to_the_split_dns_name_not_the_lan_ip() {
        let ui = Ui::new(true, 4);
        let out = std::env::temp_dir().join(format!("wake-test-ssh-args-{}", std::process::id()));
        let record = fake_ssh(
            "record",
            &format!("printf '%s\\n' \"$@\" > '{}'", out.display()),
        );
        for (name, user) in [("jiji", "deck"), ("totoro", "Dante")] {
            let preset = presets::find(name).unwrap();
            let sleep = preset.sleep.as_ref().unwrap();
            assert!(sleep_one(
                &ui,
                record.to_str().unwrap(),
                preset.name,
                preset.ssh.as_ref().unwrap(),
                sleep,
                true,
                false,
            ));
            let args = std::fs::read_to_string(&out).unwrap();
            let args: Vec<_> = args.lines().collect();
            let host = format!("{name}.home.arpa");
            assert_eq!(
                args[args.len() - 2..],
                [host.as_str(), ssh::command_line(sleep.command).as_str()]
            );
            assert!(args.windows(2).any(|w| w == ["-l", user]), "{args:?}");
            assert!(args.windows(2).any(|w| w == ["-p", "22"]), "{args:?}");
            let ip = preset.ip.to_string();
            assert!(!args.iter().any(|a| a.contains(&ip)), "{args:?}");
        }
        std::fs::remove_file(out).unwrap();
        std::fs::remove_file(record).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn verified_sleep_requires_a_baseline_and_dispatches_once_to_that_endpoint() {
        use std::net::TcpListener;

        let ui = Ui::new(true, 4);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let jiji = presets::find("jiji").unwrap();
        let sleep = jiji.sleep.as_ref().unwrap();
        let ssh = Ssh {
            host: "127.0.0.1",
            port: listener.local_addr().unwrap().port(),
            ..*jiji.ssh.as_ref().unwrap()
        };
        let port = ssh.port;
        let command = ssh::command_line(sleep.command);
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args");
        let run = |status| {
            let program = fake_ssh(
                "verify",
                &format!(
                    "printf '%s\\n' \"$@\" >> '{}'; exit {status}",
                    log.display()
                ),
            );
            let result = request_sleep(&ui, program.to_str().unwrap(), "jiji", &ssh, sleep, false);
            std::fs::remove_file(program).unwrap();
            result.unwrap_err()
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
        let jiji = presets::find("jiji").unwrap();
        let ssh = Ssh {
            host: "127.0.0.1",
            port: listener.local_addr().unwrap().port(),
            ..*jiji.ssh.as_ref().unwrap()
        };
        // Answer the baseline and one post-dispatch probe before going offline.
        let server = thread::spawn(move || {
            listener.accept().unwrap();
            listener.accept().unwrap();
        });
        let result = request_sleep(
            &Ui::new(true, 4),
            "true",
            "jiji",
            &ssh,
            jiji.sleep.as_ref().unwrap(),
            false,
        );
        assert_eq!(
            result.unwrap(),
            "SSH stayed unreachable for 5s · consistent with sleep"
        );
        server.join().unwrap();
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
