# Installing Reef

Reef (`reef`) is crusteo without the window. It runs on one always-on machine that can reach
every daemon (Paseo's or Burrow), keeps one connection to each, and serves phones Skiff, a
single-file page, and a compact protocol on port 6798. Phones only ever talk to Reef. How it
works, and its security model, are in [design.md](design.md). Reef was called crusteo-hub before
0.1.0-beta.1; see [Upgrading from crusteo-hub](#upgrading-from-crusteo-hub).

This guide uses `user` for the account, `192.0.2.10` for a daemon's address and `reef.example`
for Reef's name; use your own.

## Download

Each [GitHub release](https://github.com/chicagobuss/crusteo/releases) has an archive per
platform, and `SHA256SUMS.txt` for all of them:

| Platform | Archive |
|---|---|
| Linux x86_64 (static, any distribution) | `reef-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux arm64 (static, any distribution) | `reef-<version>-aarch64-unknown-linux-musl.tar.gz` |
| macOS (Apple Silicon and Intel) | `reef-<version>-macos-universal.tar.gz` |
| Windows x86_64 | `reef-<version>-x86_64-pc-windows-msvc.zip` |

Each holds the `reef` binary, this guide as `INSTALL.md`, the license, the changelog, and
`examples/`: a systemd unit and drop-in, a launchd agent, and example `hosts.json` and
`reef-settings.json` (in the source tree they are in `packaging/reef/`).

```sh
version=0.3.3
target=x86_64-unknown-linux-musl
base=https://github.com/chicagobuss/crusteo/releases/download/v$version
curl -LO "$base/reef-$version-$target.tar.gz"
curl -LO "$base/SHA256SUMS.txt"
sha256sum --check --ignore-missing SHA256SUMS.txt
tar -xzf "reef-$version-$target.tar.gz"
```

On macOS use `shasum -a 256 --check --ignore-missing SHA256SUMS.txt`. The binary is not signed or
notarized; one downloaded with a browser needs `xattr -d com.apple.quarantine reef` before
it runs.

## Install

The examples keep everything in one folder, `~/reef`:

```sh
mkdir -p ~/reef
install -m 0755 "reef-$version-$target/reef" ~/reef/
cp "reef-$version-$target/examples/hosts.json" ~/reef/
~/reef/reef --version      # reef 0.3.3 (<commit>)
```

### hosts.json

The daemons to connect to, in crusteo's own `hosts.json` format, so the desktop app's file works
as it is:

```json
[
  {"name": "buildbox", "endpoint": "192.0.2.10:6767"},
  {"name": "workstation", "endpoint": "192.0.2.11:6797"}
]
```

- `endpoint` is `host:port`: 6767 for Paseo's daemon, 6797 for a Burrow next to it.
- Or `wss://host:port?pin=sha256-…` for a Burrow over TLS, with the pin its `burrow pin` prints. See
  [Encrypt it](../burrow/install.md#encrypt-it).
- Or `ssh://[user@]host[:port]` to go through SSH, as Paseo's desktop app does. See
  [Hosts through SSH](#hosts-through-ssh).
- `password` is optional, for daemons that require one.
- Daemons check the `Host` header, so use IP addresses or names the daemon allows.
- Hosts added or removed from a phone are saved back to this file.
- Names must be unique, without a `/`, and at most 64 characters; Reef stops at start, naming the
  entry, if one is not. Reef knows hosts by name, so it writes each host's `id` as its name; an `id`
  the desktop app gave a host is replaced.

### Encrypt the desktop app

Reef takes encrypted connections on the port it already has, beside plain ones, with nothing to set
up. It makes its own certificate on first run, and the desktop app knows it by its pin. Reef prints the
address to use when it starts (put in the machine's own, if Reef listens on all of them), and `--pin`
prints the pin alone:

```sh
./reef hosts.json --pin        # sha256-…, with the hosts file or --data-dir it runs with
```

Then, in the desktop's `reef.json`:

```json
{"url": "https://192.0.2.10:6798?pin=sha256-…", "token": "…"}
```

Everything the desktop sends Reef then goes over TLS: the token, its requests, and every agent and
terminal it passes through. What a pin does and does not prove, and how strong the encryption is, is
under [Burrow's](../burrow/install.md#encrypt-it); it is the same here.

- **Reef to each daemon** is a stretch of its own: give those `wss://` or `ssh://` addresses too.
- **Phones** cannot use this address, as browsers do not know pins. Give them HTTPS through a proxy
  such as `tailscale serve` on Reef's machine.
- **`--require-tls`** refuses plain connections from other machines, phones' included. Those from
  Reef's own machine, such as that proxy's, still work. Move every desktop to the `https://` address
  as well: one still using `http://` has sent its token by the time it is refused.
- **An `https://` address without a pin** is for Reef behind such a proxy. Its certificate must be one
  the web's authorities vouch for, and it must offer a post-quantum key exchange.
- **Keep `tls-identity.pem`** in Reef's data dir: it holds the private key, and a new one has a new pin.

### Hosts through SSH

An `ssh://` endpoint reaches a daemon that listens only on its host's loopback, or a host behind a
VPN or a jump host, with no port opened and no tunnel to keep up:

```json
{"name": "devbox", "endpoint": "ssh://dev@devbox.example"}
```

For each connection Reef runs the system `ssh`, as Paseo's desktop app and CLI do:

```
ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o ClearAllForwardings=yes \
    -o ExitOnForwardFailure=yes [-p <port>] -W 127.0.0.1:<daemonPort> <user@host>
```

`-W` makes ssh's input and output a connection to the daemon's port on that host, and the
WebSocket runs over it.

- **Keys and config.** `ssh` runs as the user Reef runs as, with that user's keys, agent and
  `~/.ssh/config`. An alias, a `ProxyJump` to reach the host through another, or another port
  all go there.
- **No password prompts.** `BatchMode` turns them off, so the key must work without one. Under
  systemd there is often no agent, so the key needs no passphrase or the unit needs an agent's
  socket.
- **Host keys.** The host's key must already be in `known_hosts`: connect once by hand first.
- **Ports.** `?daemonPort=6797` reaches a daemon that is not on 6767. `:<port>` is the SSH port.
- **The far side.** Nothing is installed or started there, and the daemon must already be
  running. `sshd` must allow TCP forwarding (`AllowTcpForwarding`, on by default).
- **When it fails.** A host that cannot be reached shows what ssh said, such as `Permission
  denied (publickey)` or `stdio forwarding failed` when no daemon listens on the far side.
- **The desktop app.** In reef mode it reaches the host through Reef, which uses its own ssh, so
  the desktop needs no key.

### The data folder

Reef keeps its own files in a `reef-data` folder beside `hosts.json` (`--data-dir` puts them
elsewhere). It makes them on first start:

| File | Holds |
|---|---|
| `reef-client-id.json` | The client id Reef gives every daemon. Never shared with the desktop app. |
| `reef-tokens.json` | Device tokens, `[{"name": "phone", "token": "<hex>"}]`. Add a device by adding an entry with a long random token; revoke one by removing it, then restart Reef. |
| `tls-identity.pem` | Reef's certificate for the [desktop app](#encrypt-the-desktop-app), and its private key. |
| `reef-settings.json` | Reef-wide settings, which phones change from the page: turn-finished notifications on by default (`notify_default`), each agent's own choice by `host/agent` (`notify`), and whether lists show Paseo 0.12's background workspaces (`show_background`). `examples/reef-settings.json` shows the format; there is no need to write it by hand. |

## Try it

```sh
cd ~/reef
./reef hosts.json
```

On first start it prints a device token, then `reef <version> (<commit>) listening on
http://127.0.0.1:6798`. Open `http://127.0.0.1:6798/#token=<token>` once; the page keeps the
token. `./reef --demo` serves a made-up fleet instead, contacting no daemon.

| Option | Default | |
|---|---|---|
| `--bind <addr>` | `127.0.0.1` | `0.0.0.0` serves every network the machine is on. |
| `--port <n>` | `6798` | |
| `--data-dir <dir>` | `reef-data` beside the hosts file | |
| `--token <token>` | | Accept this one token instead of the tokens file. |
| `--open` | off | No device tokens: anyone who can reach Reef can act on every agent. Only where reaching Reef at all is the lock. |
| `--require-tls` | off | Refuse unencrypted connections from other machines. See [Encrypt the desktop app](#encrypt-the-desktop-app). |
| `--pin` | | Print the pin for the desktop app's `https://` address, and stop. |
| `--host-name <name>` | | A DNS name Reef is reached by (repeatable). Requests with any other `Host` than an IP address, `localhost` or these get a 403. |
| `--usage <url>` | | Also show account usage from a usage feed (an `http://` base URL serving `/v1/usage`; uses the feed's own `pace` when present and fresh). |
| `--demo` | | A made-up fleet from fake daemons in the process. |
| `-V`, `--version` | | Print the version and commit. |

### Reaching it from a phone

- **On a tailnet,** keep Reef on loopback and let `tailscale serve` give it HTTPS, which
  system notifications need:

  ```sh
  ./reef hosts.json --host-name reef.example
  tailscale serve --bg --https=443 http://127.0.0.1:6798
  ```

  `--host-name` must be the name `tailscale serve` forwards (`<machine>.<tailnet>.ts.net`).
- **On a private network,** `--bind 0.0.0.0` and open `http://192.0.2.20:6798/#token=<token>`
  (Reef's address). Everything but system notifications works over plain HTTP.

`curl http://127.0.0.1:6798/healthz` answers `ok` while it runs.

## Run it as a service

### Linux (systemd)

`examples/reef.service` is a system unit that runs Reef as `user` from
`/home/user/reef`. Edit `User=` and the paths, then:

```sh
sudo cp examples/reef.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now reef
journalctl -u reef -f      # the first device token is printed here
```

It binds `0.0.0.0` and asks phones for a token; its comments say how to keep it on loopback or
use `--open`. To add options without editing the unit, use a drop-in that sets `REEF_ARGS`, as
`examples/usage.conf` does for a usage feed:

```sh
sudo mkdir -p /etc/systemd/system/reef.service.d
sudo cp examples/usage.conf /etc/systemd/system/reef.service.d/
sudo systemctl daemon-reload && sudo systemctl restart reef
```

### macOS (launchd)

`examples/dev.crusteo.reef.plist` is a launchd agent that runs Reef from
`/Users/user/reef` at login and logs to `reef.log` there. Edit the paths, then:

```sh
cp examples/dev.crusteo.reef.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.crusteo.reef.plist
launchctl bootout gui/$(id -u)/dev.crusteo.reef      # to stop it
```

The agent is untested so far. If macOS asks whether Reef may find devices on the local
network, allow it, or it cannot reach daemons on private addresses.

### Windows

Run `reef.exe hosts.json` in a terminal. To keep it running, create a Task Scheduler task
that starts it at log on with the folder as its start directory. This is untested so far.

## Upgrade

Stop it, keep the old binary as `reef.prev`, put the new one in place, and start it. The
data folder and `hosts.json` stay as they are.

```sh
tar -xzf "reef-$version-$target.tar.gz"
sudo systemctl stop reef
mv ~/reef/reef ~/reef/reef.prev
install -m 0755 "reef-$version-$target/reef" ~/reef/
sudo systemctl start reef
~/reef/reef --version
```

A phone with the page open reconnects by itself; reload the page there to get the new one.

## Roll back

```sh
sudo systemctl stop reef
mv ~/reef/reef.prev ~/reef/reef
sudo systemctl start reef
```

## Upgrading from crusteo-hub

Reef was called crusteo-hub before 0.1.0-beta.1. Reef 0.2.x is the last release that renames
crusteo-hub's `hub` data folder and `hub-*` files and reads `CRUSTEO_HUB_PAGE`; to upgrade from
crusteo-hub, install a 0.2.x release first and start it once, then this one.

## Build from source

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked -p reef --target x86_64-unknown-linux-musl
# target/x86_64-unknown-linux-musl/release/reef
```

The static build needs no C toolchain beyond the system `cc`; `musl-tools` (Debian/Ubuntu)
provides `musl-gcc` should a dependency ever need it. A plain `cargo build --release -p reef`
works on Linux, macOS and Windows too. Builds from a checkout report its commit; set
`CRUSTEO_COMMIT` when building from a source archive.
