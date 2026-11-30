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
request succeeded and SSH stayed unreachable (or just the request succeeded
with `-W`); `1` the request failed or sleep wasn't confirmed.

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
✔ jiji SSH stayed unreachable for 5s · consistent with sleep
```

On Jiji, `wake` checks for `deck`'s Steam process and its session pipe, then
uses `systemd-run --user` to run `/usr/lib/steam/steam -ifrunning
steam://shortpowerpress` in a transient service. It sends the request only
once, with no wake packets, persistent service or timer.

By default, `wake` first resolves `jiji.home.arpa` and picks an address that
accepts a direct TCP connection on port 22. If none answers, it doesn't send
the request. It uses that same IP and port for authenticated SSH and subsequent
checks, whether on the LAN or the tailnet. After the launcher exits successfully,
it checks about once a second (500 ms per attempt) for up to **15 seconds**.
Five seconds of consecutive missed checks is consistent with sleep (exit `0`);
any reply resets that streak. An awake or quickly resumed machine won't pass
just because one check failed. A network outage or stopped SSH server can
look the same as sleep; this is not a power-state reading.

If SSH keeps answering or the final outage is too short, sleep is **not
confirmed** (exit `1`). Steam can defer sleep, so a reachable port alone is
not an early failure signal. A remote prerequisite or launcher failure returns
immediately (exit `1`); an SSH failure or disconnect without the remote exit
status returns **request unconfirmed** (exit `1`) without polling. The 15 s
window starts after dispatch, not during DNS resolution, login or launch.

`--sleep -W` (`--no-wait`) skips both the direct TCP baseline and subsequent
checks. It uses the original SSH destination and reports `sleep request
accepted` (exit `0`) only if the remote launcher exits successfully. Use this
mode if you reach Jiji through an SSH proxy rather than a direct route.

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
are `-w`, `--force`, `--check`, `--broadcast` and `--port`. Unlike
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
