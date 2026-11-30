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
wake jiji --sleep        ask Jiji's running Steam client to sleep over SSH
wake all                 wake every machine except this one
wake status              show which machines are up
wake list                show the presets
wake self-update         update to the latest release (--check to only look)
```

For a MAC address with no preset, `wake` only waits if you provide
`--check IP:PORT`.

`wake` checks each machine's service port first and skips machines that
already answer (`--force` sends anyway). The machine running `wake` is always
skipped, so `wake all` works the same from every machine.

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
machine accepted the sleep request, `1` ssh or the remote command failed.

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

- **totoro** wakes from sleep, hibernate, or shutdown over its wired Ethernet
  adapter (Wi-Fi can't receive the packet when it's off).
- **no-face** wakes only from sleep: Apple Silicon Macs can't be woken from a
  full shutdown.
- **calcifer** gets the packet on both bonded NICs' permanent MACs, because the
  bond's shared MAC is gone when the OS is off. If `WAKE_IPMI_USER` and
  `IPMI_PASSWORD` are set and `ipmitool` is installed, `wake calcifer` also
  asks its BMC (`192.168.50.50`) for `chassis power on`, which works even when
  Wake-on-LAN doesn't.
- **jiji** wakes from sleep over Wi-Fi; wake from shutdown hasn't been
  verified. Waking it can also turn on the TV through HDMI-CEC, including
  when using `wake all`. `wake jiji --sleep` asks Steam to put it back to sleep
  ([Sleep](#sleep)).

## Sleep

`wake jiji --sleep` sends Steam's short power-button action over SSH. As of
0.1.7 it asks the running Steam client to prepare for sleep rather than
calling `sudo systemctl suspend`. It doesn't need sudo or a remote terminal,
and won't fall back to suspending the OS directly.

```console
$ wake jiji --sleep
➜ jiji asking it to sleep · ssh deck@jiji.home.arpa
✔ jiji sleep request accepted
```

On Jiji, `wake` checks for `deck`'s Steam process and its session pipe, then
uses `systemd-run --user` to run `/usr/lib/steam/steam -ifrunning
steam://shortpowerpress` in a transient service. It waits for the launcher
to exit, not for the machine to sleep. It installs no service or timer.

- `sleep request accepted` (exit `0`): the launcher exited successfully
  after the session check. This isn't confirmation of suspend: Steam can
  defer sleep, for example during downloads.
- `sleep request failed` (exit `1`): Steam wasn't running or ready, or the
  user service or launcher failed.
- `sleep request unconfirmed` (exit `1`): ssh failed or the connection
  dropped, so Jiji may or may not have gone to sleep.

It works from any machine with `wake` and an OpenSSH client, including
Windows, at home or over Tailscale: ssh connects to `jiji.home.arpa`, which
resolves to `192.168.50.9` on the LAN and to Jiji's Tailscale address on the
tailnet. The preset's LAN IP is never used for `--sleep`, and it doesn't need
a `Host jiji` entry in `~/.ssh/config` or a known_hosts entry. `wake` ships
Jiji's ED25519 host key (`SHA256:gkvtZVX3mJDzVUp63pQ7P40aqVpBnC/7ZS5rRwOcUfI`)
and tells ssh to trust only that key, so a reinstalled Jiji fails with `Host
key verification failed` until the key in [`src/presets.rs`](src/presets.rs) is
updated. ssh still uses your keys and agent, but only public-key
authentication: a machine whose key isn't authorized on Jiji fails with
`Permission denied (publickey)` instead of asking for a password.

Only presets with a sleep command accept `--sleep` (just `jiji`, by name,
alias, or MAC); other presets, `all`, and other MAC addresses are rejected, as
are `-w`, `-W`, `--force`, `--check`, `--broadcast` and `--port`. Unlike
waking, the machine running `wake` isn't skipped.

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
