# wake

Wake the machines in the house with Wake-on-LAN.

```console
$ wake totoro
➜ totoro magic packet sent · 74:56:3C:B4:F5:4E → 192.168.50.255:9
⠼ totoro waiting for RDP on 192.168.50.180:3389 12s
✔ totoro awake after 23s · RDP answered
```

## Usage

```text
wake <TARGET>...         wake presets, `all`, or MAC addresses
wake totoro              wake Totoro and wait up to 240 s for RDP
wake totoro -w 60        wait up to 60 s instead
wake totoro -W           send without waiting for a reply (--no-wait)
wake jiji                wake Jiji over Wi-Fi and wait up to 240 s for SSH
wake jiji --sleep        ask Steam to sleep, then check whether SSH stays offline
wake jiji --sleep -W     ask Steam to sleep without checking afterwards
wake totoro --sleep      hibernate Totoro, then check whether SSH stays offline
wake all                 wake every machine except this one
wake status              show which machines are up, longest awake first
wake list                show the presets
wake self-update         update to the latest release (--check to only look)
```

For a MAC address with no preset, `wake` only waits if you provide
`--check IP:PORT`.

`wake` checks each machine's service port first and skips machines that
already answer (`--force` sends anyway), showing how long they've been up
([Uptime](#uptime)). The machine running `wake` is always skipped, so
`wake all` works the same from every machine.

Each send is a burst of three magic packets, 50 ms apart, for every MAC of
the target. While waiting for its service check, `wake` repeats that burst
about every two seconds until the check answers or the wait expires. This
gives sleeping Wi-Fi receivers more chances to receive a packet; no relay
through another machine is used. Transient retry-send errors don't stop the
wait after the initial send succeeds. IPMI power-on is requested only once.
With `-W`/`--no-wait`, or without a service check, only the initial burst is
sent.

Exit codes: `0` sent (or awake), `1` a machine didn't answer within the timeout
or a send failed, `2` bad arguments, `130` interrupted. With `--sleep`: `0` the
request succeeded and SSH stayed unreachable (or just the request succeeded
with `-W`); `1` the request failed or sleep/hibernation wasn't confirmed.

## Machines

| Preset | Machine | MAC | Awake when |
|---|---|---|---|
| `totoro` | Windows desktop | `74:56:3C:B4:F5:4E` | RDP answers on `192.168.50.180:3389` |
| `no-face` | Mac Studio | `BC:89:C1:E2:01:2B` | SSH answers on `192.168.50.80:22` |
| `calcifer` | Homeserver | `9C:6B:00:45:2B:C2`, `…:C1` | SSH answers on `192.168.50.100:28` |
| `jiji` | SteamOS Steam Machine (Wi-Fi) | `5C:BA:75:EA:85:9B` | SSH answers on `192.168.50.9:22` |

The presets live in [`src/presets.rs`](src/presets.rs). `pc`, `dante-pc`, and
`windows` remain aliases for `totoro`; output always uses the canonical name.
`steam`, `steam-machine`, and `steamos` are aliases for `jiji`.

- **totoro** wakes from sleep or shutdown over its wired Ethernet adapter
  (Wi-Fi can't receive the packet when it's off); wake from hibernation
  hasn't been verified. `wake totoro --sleep` hibernates it
  ([Sleep](#sleep)).
- **no-face** wakes only from sleep: Apple Silicon Macs can't be woken from a
  full shutdown.
- **calcifer** gets the packet on both bonded NICs' permanent MACs, because the
  bond's shared MAC is gone when the OS is off. If `WAKE_IPMI_USER` and
  `IPMI_PASSWORD` are set and `ipmitool` is installed, `wake calcifer` also
  asks its BMC (`192.168.50.50`) for `chassis power on`, which works even when
  Wake-on-LAN doesn't. It requests an OPERATOR session, which is all that
  needs (an Operator-level BMC account is enough); set `WAKE_IPMI_PRIVILEGE`
  (`USER`, `OPERATOR` or `ADMINISTRATOR`) to ask for another level.
- **jiji** wakes from sleep over Wi-Fi; wake from shutdown hasn't been
  verified. Waking it can also turn on the TV through HDMI-CEC, including
  when using `wake all`. `wake jiji --sleep` asks Steam to put it back to sleep
  ([Sleep](#sleep)).

## Uptime

For a machine that's up, `wake status` and `wake <TARGET>` read how long it
has been awake since it last woke, whether from a boot or a resume from sleep
or hibernation, and how long since it booted. `wake status` lists each machine
as it answers, in order: machines that are up, longest awake first (an
uptime that couldn't be read counts as zero, and the quicker answer to the
service check breaks ties, so without uptimes they're in the order they
answered), then machines that are down. Machines still being checked stay
below them.

```console
$ wake status
● no-face  up 10d 4h since boot · SSH on 192.168.50.80:22
● calcifer up 3d 19h since boot · SSH on 192.168.50.100:28
● totoro   up 9m since resume · this machine · 3d 20h since boot
○ jiji     down · no SSH on 192.168.50.9:22
$ wake totoro
● totoro already awake, up 9m since resume · RDP answered · 3d 20h since boot
```

`wake` reads both in one command over [SSH](#ssh), or directly on the machine
running `wake`:

| Machine | Since boot | Last resume |
|---|---|---|
| `totoro` | Windows PowerShell: `Win32_OperatingSystem.LastBootUpTime` | the newest `Microsoft-Windows-Power-Troubleshooter` event 1; a Fast Startup (`Microsoft-Windows-Kernel-Boot` event 27, boot type 1) counts as a boot |
| `no-face` | `sysctl -n kern.boottime` | `sysctl -n kern.waketime` |
| `calcifer`, `jiji` | `/proc/uptime` | the kernel journal's last `PM: suspend exit` (or hibernation exit) this boot |

Time since boot includes time asleep. On Linux, reading the kernel journal
needs membership in `wheel`, `adm` or `systemd-journal`; without it, a machine
that has suspended shows `up … since boot · last resume unknown`.

The read is best effort and never changes the exit code. It never prompts for
a password or passphrase and gives up after 3 seconds; on failure the line
says why, for example `no uptime: timed out`. When machines refuse this
machine's SSH key, `wake status` marks their lines `no uptime` and explains
once below them, saying whether the machine has no key in `~/.ssh` at all:

```console
$ wake status
● totoro   up · RDP on 192.168.50.180:3389 · no uptime
● no-face  up · SSH on 192.168.50.80:22 · no uptime
○ jiji     down · no SSH on 192.168.50.9:22
▲ no uptime: this machine has no SSH key · create one with ssh-keygen, then authorize it for Dante@totoro.home.arpa, dantebarbieri@no-face.home.arpa
```

`-q` skips the read.

## Sleep

`--sleep` asks a machine to power down over SSH, then checks that SSH goes
offline. `jiji` sleeps and `totoro` hibernates; `no-face` and `calcifer` are
always-on servers and don't support it.

```console
$ wake jiji --sleep
➜ jiji asking it to sleep · ssh deck@jiji.home.arpa
✔ jiji SSH stayed unreachable for 5s · consistent with sleep
```

Only presets with a sleep command accept `--sleep` (`totoro` and `jiji`, by
name, alias, or MAC); other presets, `all`, and other MAC addresses are
rejected, as are `-w`, `--force`, `--check`, `--broadcast` and `--port`.

### Jiji

`wake jiji --sleep` sends Steam's short power-button action over SSH. As of
0.1.7 it asks the running Steam client to prepare for sleep rather than
calling `sudo systemctl suspend`. It doesn't need sudo or a remote terminal,
and won't fall back to suspending the OS directly.

On Jiji, `wake` checks for `deck`'s Steam process and its session pipe, then
uses `systemd-run --user` to run `/usr/lib/steam/steam -ifrunning
steam://shortpowerpress` in a transient service. It sends the request only
once, with no wake packets, persistent service or timer.

### Totoro

`wake totoro --sleep` hibernates Totoro: Windows saves memory to disk and
powers off, so open apps come back on the next boot, and unlike sleep the
case and motherboard lighting go dark. It runs a short Windows PowerShell
script, sent as `-EncodedCommand` so the remote login shell and execution
policy don't matter. The script checks that hibernation is allowed, then
starts `shutdown /h` in a detached process two seconds later, so ssh gets
the exit status first. If hibernation is off, it fails right away with
`hibernate request failed · hibernation is off (run powercfg /h on as
administrator)`.

Totoro needs the OpenSSH Server on port 22, hibernation enabled
(`powercfg /h on`), and each sending machine's public key in
`C:\ProgramData\ssh\administrators_authorized_keys`, because `Dante` is an
administrator and Windows ignores `~\.ssh\authorized_keys` for administrators.

When `wake` runs on Totoro itself, it can't watch itself go offline: it
reports `hibernate request accepted` without checking, and handles Totoro
after any other `--sleep` targets.

### Checks

By default, `wake` first resolves the preset's SSH host (`jiji.home.arpa` or
`totoro.home.arpa`) and picks an address that accepts a direct TCP connection
on port 22. If none answers, it doesn't send the request. It uses that same
IP and port for authenticated SSH and subsequent checks, whether on the LAN
or the tailnet. After the remote command exits successfully, it checks about
once a second (500 ms per attempt) for up to **15 seconds** (**30** for
hibernation, which writes memory to disk first). Five seconds of consecutive
missed checks is consistent with sleep (exit `0`); any reply resets that
streak. An awake or quickly resumed machine won't pass just because one check
failed. A network outage or stopped SSH server can look the same as sleep;
this is not a power-state reading.

If SSH keeps answering or the final outage is too short, sleep is **not
confirmed** (exit `1`). Steam can defer sleep, so a reachable port alone is
not an early failure signal. A remote prerequisite or launcher failure returns
immediately (exit `1`); an SSH failure or disconnect without the remote exit
status returns **request unconfirmed** (exit `1`) without polling. The window
starts after dispatch, not during DNS resolution, login or launch.

`--sleep -W` (`--no-wait`) skips both the direct TCP baseline and subsequent
checks. It uses the original SSH destination and reports `sleep request
accepted` (exit `0`) only if the remote command exits successfully. Use this
mode if you reach the machine through an SSH proxy rather than a direct route.

Errors are one line, with ssh's own output summarized, for example:

```text
✘ jiji sleep request not sent · ssh isn't installed (install an OpenSSH client)
✘ jiji sleep request not sent · couldn't connect to jiji.home.arpa:22 (timed out)
✘ totoro hibernate request not sent · this machine's SSH key isn't authorized for Dante@totoro.home.arpa
✘ totoro hibernate request not sent · totoro.home.arpa's host key doesn't match the one pinned in wake
✘ jiji sleep request failed · Steam is not running or ready for deck
```

## SSH

`--sleep` and uptime use SSH. They work from any machine with `wake` and an
OpenSSH client, including Windows, at home or over Tailscale: ssh connects to
`<name>.home.arpa`, which resolves to the LAN address at home and to the
Tailscale address on the tailnet. The preset's LAN IP is never used for SSH,
and it doesn't need a `Host` entry in `~/.ssh/config` or a known_hosts entry.
`wake` ships each machine's ED25519 host key and tells ssh to trust only that
key, so a reinstalled machine fails until its key in
[`src/presets.rs`](src/presets.rs) is updated:

| Preset | User | Port | Host key |
|---|---|---|---|
| `totoro` | `Dante` | 22 | `SHA256:lXXYWYmOKqyWoa9z2pkMSC3WUcQ6vD41MPNV8aTnnbg` |
| `no-face` | `dantebarbieri` | 22 | `SHA256:JwXs0y3HzCuH8G5kJkC5lsNbZyORnaZQWadotbaitAc` |
| `calcifer` | `danteb` | 28 | `SHA256:OUEKGfTPL8kfxQSZSgm75FBgiy/gboj4KqiA7SgbUVA` |
| `jiji` | `deck` | 22 | `SHA256:gkvtZVX3mJDzVUp63pQ7P40aqVpBnC/7ZS5rRwOcUfI` |

ssh still uses your keys and agent, but only public-key authentication: a
machine whose key isn't authorized fails instead of asking for a password.

## Library

The crate is also a library, for other programs (like a web front end) that
want to list, check, wake and sleep the same machines. The command line tool
and its dependencies sit behind the default `cli` feature; turn it off for a
library that only depends on `mac_address`:

```toml
[dependencies]
wake = { git = "https://github.com/dantebarbieri/wake", tag = "v0.5.0", default-features = false }
```

| API | Does |
|---|---|
| `machines()`, `find(name)`, `this_machine()` | the presets as `Machine`s: `id`, `display_name`, `short_description`, `kind` (for icons), `aliases`, `macs`, `ip`, `os`, `readiness`, `ssh`, `can_sleep`, `sleep_mode` |
| `status(machine, &StatusOptions)`, `status_all(&StatusOptions)` | `Status` with `awake()`, `latency` and `uptime`: an `Uptime` with `awake` (since the last boot or resume), `total` (since boot) and `woke_from`, or an `UptimeError` such as `Unauthorized { user, host }` (sorted like `wake status`; see `sort_statuses`) |
| `wake(machine, &WakeOptions)`, `wake_with(&WakeTarget, …)` | magic packets (to a preset or any MAC via `WakeTarget::mac`), plus IPMI for calcifer, optionally waiting until it answers: `WakeReport` or `WakeError` |
| `sleep(machine, &SleepOptions)` | the `--sleep` request, optionally verified: `SleepReport` or `SleepError` |

`status_with`, `status_all_with`, `wake_with` and `sleep_with` also call a
closure with each step as it happens (`StatusEvent`, `WakeEvent`,
`SleepEvent`). The command line tool is built on these, so new behavior lands
in both.

The library never prints. Calls block, and every type is `Send + Sync`, so
async callers can use `tokio::task::spawn_blocking`.

Uptime and sleep use ssh like the tool does, but non-interactively
(`BatchMode=yes`): the account running the library needs a passphrase-less key
or agent authorized on each machine. `SshConfig` (in `StatusOptions::ssh` and
`SleepOptions::ssh` and `WakeOptions::ssh`) can choose the ssh program, an identity file, an SSH
config file, a known_hosts file (listing hosts by their `.home.arpa` name,
without a port) and the temporary directory. When a machine's `.home.arpa`
name doesn't resolve, as when calcifer's DNS is down, the library connects to
the preset's LAN IP instead and still checks the pinned host key
(`lan_fallback`). The tool turns that and `batch_mode` off, so it uses the name
only and can prompt for a passphrase.

## Install

| Machine | How | Updates |
|---|---|---|
| NixOS | the flake: `inputs.wake.packages.${system}.default` | with the flake lock |
| macOS (Apple Silicon) | `curl -fsSL https://raw.githubusercontent.com/dantebarbieri/wake/main/install/install.sh \| sudo sh` | LaunchDaemon `com.danteb.wake-update`, daily 04:15 |
| Windows | `irm https://raw.githubusercontent.com/dantebarbieri/wake/main/install/install.ps1 \| iex` | scheduled task `wake self-update`, daily 04:15 and at logon |

Uninstall with `sudo sh install.sh --uninstall` or `install.ps1 -Uninstall`.

## Releasing

Bump `version` in `Cargo.toml` and push to `main`. The release workflow tags
`v<version>` and publishes `wake-<target>.tar.gz`/`.zip` for
`aarch64-apple-darwin`, `x86_64-pc-windows-msvc` and
`x86_64-unknown-linux-musl`; installed copies pick it up on their next daily
update.

`wake self-update` installs newer published releases, not unreleased changes on
`main`. Every fix intended for installed copies needs a version bump; merging
code without one does not publish an update. Nix-managed copies update through
their consuming flake instead.
