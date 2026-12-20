# Installing Burrow

`burrow` is crusteo's own daemon. It runs coding agents on one host (Claude Code, Codex,
Antigravity's `agy`, pi and Cursor's agent, with your own installs of each) and speaks Paseo's
daemon protocol, so crusteo, `reef` and the Paseo apps connect to it as they connect to
Paseo's daemon. What works and what does not yet is in [README.md](README.md).

It can run [next to Paseo](#run-it-next-to-paseo), on its own port with its own state, or
[replace Paseo on a host](#replace-paseo-on-a-host), keeping the host's identity and its Claude
agents.

> **Without a password, anyone who can reach Burrow's port can run agents as you.** Keep it on
> `127.0.0.1`, bind it wider only on a locked-down network or tailnet, or
> [give it a password](#give-it-a-password).

This guide uses `user` for the account and `192.0.2.10` for the host's address; use your own.

## Download

Each [GitHub release](https://github.com/chicagobuss/crusteo/releases) has an archive per
platform, and `SHA256SUMS.txt` for all of them:

| Platform | Archive |
|---|---|
| Linux x86_64 (static, any distribution) | `burrow-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux arm64 (static, any distribution) | `burrow-<version>-aarch64-unknown-linux-musl.tar.gz` |
| macOS (Apple Silicon and Intel) | `burrow-<version>-macos-universal.tar.gz` |
| Windows x86_64 | `burrow-<version>-x86_64-pc-windows-msvc.zip` |

Linux is where Burrow is developed and tested. On macOS it has replaced Paseo on an Apple
Silicon Mac since 0.1.0-beta.1; on Windows only its tests run.

Each archive holds the `burrow` binary, this guide as `INSTALL.md`, the license, the changelog,
and `examples/`: two systemd user units and a launchd agent (in the source tree they are in
`packaging/burrow/`).

```sh
version=0.3.3
target=x86_64-unknown-linux-musl
base=https://github.com/chicagobuss/crusteo/releases/download/v$version
curl -LO "$base/burrow-$version-$target.tar.gz"
curl -LO "$base/SHA256SUMS.txt"
sha256sum --check --ignore-missing SHA256SUMS.txt
tar -xzf "burrow-$version-$target.tar.gz"
```

On macOS use `shasum -a 256 --check --ignore-missing SHA256SUMS.txt`. The binary is not signed or
notarized; one downloaded with a browser needs `xattr -d com.apple.quarantine burrow` before it
runs.

## Install

The examples keep the binary in `~/burrow`; its state goes to `~/.burrow`.

```sh
mkdir -p ~/burrow
install -m 0755 "burrow-$version-$target/burrow" ~/burrow/
~/burrow/burrow --version      # burrow 0.3.3 (<commit>)
```

Burrow offers each agent it finds: `claude`, `codex`, `pi`, `agy` and `cursor-agent` on PATH,
or the binaries `--claude-bin`, `--codex-bin`, `--pi-bin`, `--agy-bin` and `--cursor-bin` name.
`--no-claude` and the like turn one off. Its startup log says which it offers.

## Try it

```sh
~/burrow/burrow                      # ws://127.0.0.1:6797/ws, state in ~/.burrow
~/burrow/burrow --listen 0.0.0.0:6797
~/burrow/burrow --listen 127.0.0.1:6797 --listen 10.0.0.5:6797   # loopback and a VPN only
```

`--listen` can be given more than once. The first address must be free when Burrow starts; each
other one is tried again every few seconds until it binds. So a VPN's address, which appears only
once the VPN is up (after a reboot, say), is picked up on its own. On a laptop that joins other
networks, list loopback and the VPN rather than `0.0.0.0`, or give Burrow a password.

Then add the host in crusteo (`127.0.0.1:6797`, or `192.0.2.10:6797` from elsewhere) or in
Reef's `hosts.json`. It reports its version to clients as `<version>-burrow` (`0.2.0-internal-<commit>-burrow` for
a build between releases). Every flag is in
[README.md](README.md#run-it-next-to-paseo); `BURROW_LOG=debug` turns on verbose logs.

## Drive it

The `burrow` binary has the common agent commands, over the same protocol Paseo's CLI uses, so
they work on a host without Paseo's CLI:

```sh
burrow ls                            # agents, most recently updated first (-a adds archived)
burrow inspect <agent>               # model, state, cwd, labels, attention (--json for all of it)
burrow send <agent> "<prompt>"       # waits for the reply; --no-wait, --timeout, --prompt-file
burrow rename <agent> "<name>"
burrow label <agent> team=core
burrow stop <agent>                  # interrupts its turn
burrow archive <agent>               # stops it first if it is running
burrow status                        # version, pid, providers, agent counts, where the log goes
```

An agent is its id, a unique prefix of it, or its name. They talk to this host's Burrow, found
through its own lock (`burrow.pid` in its state directory, `--home` or `~/.burrow`), then
[Paseo's daemon lock](#paseos-daemon-lock), then `--listen`, then the default, or to
another with `--host <host[:port]>` (port 6767 when left out) or `PASEO_HOST`, which the agents
Burrow starts have. `burrow send` exits 2 when the agent waits on a permission and 3 when
`--timeout` passes first. Before it waits it says, on standard error, that the prompt was
delivered and whether it started a turn, joined one or is queued; a timeout says it was delivered
and the reply is still coming. To hand work over and go on, use `--no-wait`. `burrow status`
connects as a client does, so when the port answers but Burrow drops the session it says so and
exits 1.

A prompt from `burrow send` reads as the agent's user's own, unless an agent sent it. Something
else handing work over — a script, a CI job, an assistant outside Burrow — names itself with
`--from <name>`: the agent and every client then see a message "From <name>", as from another
agent, under the id `external:<name>`, which no agent has, so nothing is told when its turn ends.

Sent to an agent mid-turn, a person's prompt cuts the turn off and starts a new one with it, as
Paseo's CLI does. An agent's (`burrow send` run by an agent on the same host) joins the turn where
the agent's provider can take a message mid-turn (Claude Code, Codex, Pi, Antigravity), and otherwise
waits behind the turn and starts when it ends (Cursor, OpenCode, Gemini); `burrow send`
says which and waits for the reply to its own prompt. `--queue` waits behind the turn even where
it could join it, `--interrupt` cuts the turn off, and `--steer` joins it, which from a person
interrupts where the provider cannot join. Run over ssh from another host, `burrow send` has no
agent to name and sends as a person: an agent reaching another host does better with the
`send_agent_prompt` tool, which goes through Reef as its own. Agents sending
through the `send_agent_prompt` tool get the same: their receipt says what the prompt will do, and
finish notices follow Paseo 0.19.1's rule: the agent is told how the other agent's turn ends,
the newest prompt's subscription taking over once that prompt goes to it, and while the other
agent has more work pending it is followed until it settles. A queue
holds up to 100 prompts, saved across restarts; archiving the agent drops them.

Paseo's CLI does everything else (new agents, permissions, terminals, schedules) against Burrow as
against Paseo: plain `paseo` on Paseo's port, otherwise `paseo --host 127.0.0.1:6797`.

## Give it a password

Burrow takes a daemon password as Paseo's daemon does. It is off until you set one: without one
every client gets in, as before, so a fleet can move over one host at a time.

Set it in one of two ways:

- `PASEO_PASSWORD=<password>` in Burrow's environment, as for Paseo's daemon; or
- `--password-file <file>` (or `BURROW_PASSWORD_FILE`): a file whose first line is the password,
  readable only by you. Burrow does not start when the file is missing, empty, or readable by
  others, rather than run open. `PASEO_PASSWORD` wins when both are set.

```sh
install -m 600 /dev/null ~/.burrow/password
cat > ~/.burrow/password        # type the password, then Enter and Ctrl-D
~/burrow/burrow --password-file ~/.burrow/password
```

In a systemd unit, add `--password-file %h/.burrow/password` to `ExecStart`.

A password set with `paseo daemon set-password` is kept in Paseo's `config.json` as a bcrypt
hash, which Burrow cannot read: give Burrow the password itself. When Paseo's config has one and
Burrow has none (and `--no-paseo-lock` is not set), Burrow refuses to start so it never exposes a
password-protected Paseo host without authentication.

Then each client gives it:

- **crusteo:** in Hosts, the third field of Add host. To give a saved host one, add it again
  under the same name. A host whose daemon refuses its password says so and is not retried until
  Reconnect. crusteo and Reef write their hosts files readable only by their owner (`0600` on
  Unix).
- **Reef:** the host's `password` in `hosts.json`, or the password field of Add host on its page.
  Reef gives it for its own connection and adds it to the hello of each desktop it passes
  through, so a desktop in Reef mode needs none.
- **Paseo's app and CLI:** as for a Paseo daemon with a password. The app asks for it; the CLI
  takes `PASEO_PASSWORD`, or `--host 'tcp://host:port?password=…'`.
- **`burrow` commands:** the same, `PASEO_PASSWORD` or a `tcp://…?password=…` address.

On the host itself, commands need no password. While it runs, Burrow writes a local credential,
a random token for this run, to `local-credential` in its state folder and, when it holds
[Paseo's lock](#paseos-daemon-lock), in Paseo's home, readable only by you, and removes it when
it stops. `burrow` commands, and Paseo's CLI where Burrow holds Paseo's lock, give that credential
to the daemon on this host whose lock they read, as Paseo's CLI does with Paseo's daemon. Next to
Paseo, Paseo's CLI reaches Burrow only with the password (`PASEO_PASSWORD` or the address's).

Burrow strips `PASEO_PASSWORD` and `BURROW_PASSWORD_FILE` from the environments of agents and
terminals it spawns, so the daemon password cannot leak into tool output or timelines. On the host,
their `burrow` commands use the local credential when Burrow's state folder is the default or
`BURROW_HOME`, and their `paseo` commands where Burrow holds Paseo's lock. The agent tools need no
password.

On Windows, Burrow does not check who can read the password file, as for the Claude token
below.

## Encrypt it

Burrow serves `wss://` (the same WebSocket over TLS 1.3) beside `ws://`, on the same port, with
nothing to set up. On its first run it makes a certificate of its own, and clients know it by that
certificate's **pin**, as `ssh` knows a host by its key. On the host:

```sh
~/burrow/burrow pin        # sha256-…
```

Then give clients the address with the pin:

```
wss://192.0.2.10:6797?pin=sha256-…
```

- **Where it goes:** an `endpoint` in Reef's `hosts.json`, the address of Add host in crusteo or on
  Reef's page, or `burrow`'s `--host`.
- **A DNS name** in the address must be one Burrow accepts: start it with `--allow-host <name>`. An IP
  address needs nothing.
- **The pin is not a secret,** but copy it from the host itself, over ssh or its own screen. One
  read over the network it is meant to protect proves nothing.
- **It is not a password.** TLS keeps others from reading or changing the traffic, and proves which
  daemon answers; it does not say who may connect. [Set a password](#give-it-a-password) too.
- **`--require-tls`** (or `BURROW_REQUIRE_TLS=true`) refuses `ws://` from other machines. Paseo's app
  and CLI then cannot connect from them: they do not know pins. Connections from the host itself still
  may, and so may whatever is passed on by something on it: ssh, a proxy, a container's port
  forwarding, or a Reef, which takes plain connections of its own.
- **Move every client to `wss://`,** too. Refusing one does not protect it: a client still using `ws://`
  may have sent its password by then, and someone on the network can answer it in Burrow's place.
- **Keep `~/.burrow/tls-identity.pem`.** It holds the private key, and a new one has a new pin, which
  every client must then be given. Burrow does not start when it cannot read it, rather than make
  another. On Unix it is readable only by you; on Windows Burrow does not restrict it.

A `wss://` address without a pin is for a TLS proxy in front of Burrow: its certificate must be one
the web's authorities vouch for. `--allow-host` the name if the proxy passes it on as `Host`.

The key exchange is always a post-quantum one, combined with a classical one so that both must be
broken to read recorded traffic: ML-KEM-1024 with P-384, or ML-KEM-768 with X25519 for proxies. There
is no fallback to anything less. Burrow's certificate is signed with ML-DSA-87. A proxy's is as its
authority signs it, which is not post-quantum today.

This covers the way to Burrow. [Reef has the same](../reef/install.md#encrypt-the-desktop-app) for the
desktop app on its way to Reef. Reef reads what it passes on: each stretch is encrypted by itself, not
end to end.

## Run it as a service

Run Burrow under a service manager, not from a terminal: it logs to standard output, and a
terminal that closes takes the log with it. (Burrow keeps serving when that happens; up to
0.1.0-beta.6, every connection then failed on its first log line.)

### Linux (systemd user unit)

Burrow runs as you, with your agents' logins, so it is a **user** service. There are two
variants of the unit; install either as `~/.config/systemd/user/burrow.service`.

- **`examples/burrow.service`** starts Burrow through your login shell
  (`/bin/bash -lic 'exec …'`), so agents get the PATH and API keys your `~/.profile` and
  `~/.bashrc` set. Without it they miss keys: pi, for one, then lists only the few models it needs
  no key for.
- **`examples/burrow-environment.service`** writes the environment out instead: `PATH`, an
  `ANTHROPIC_BASE_URL` for a local proxy, and API keys from `~/.config/burrow/env`
  (`KEY=value` lines, `chmod 600`). Use it where the shell setup should not run in a service.

Both listen on `0.0.0.0:6797`; change that to `127.0.0.1` or to Paseo's port as needed. Both set
`OOMPolicy=continue`: the agents' CLIs, and whatever they run, are in Burrow's unit, so without it
one process the kernel kills for using too much memory stops Burrow and every agent on the host.
A unit from an earlier release wants the same line under `[Service]`.

```sh
mkdir -p ~/.config/systemd/user
cp examples/burrow.service ~/.config/systemd/user/burrow.service
systemctl --user daemon-reload
systemctl --user enable --now burrow
sudo loginctl enable-linger user       # keep it running while you are logged out
journalctl --user -u burrow -f
```

On SIGTERM, which `systemctl stop` sends, Burrow stops its agents and flushes its state.

### macOS (launchd)

`examples/dev.crusteo.burrow.plist` is a launchd agent that starts Burrow through `zsh -lic`
at login, on `127.0.0.1:6797`, logging to `burrow.log` beside the binary. Edit the paths, then:

```sh
cp examples/dev.crusteo.burrow.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.crusteo.burrow.plist
launchctl bootout gui/$(id -u)/dev.crusteo.burrow      # to stop it
```

This is how Burrow runs on the Mac it replaced Paseo on (with `--listen 127.0.0.1:6767` and a
second `--listen` for its VPN address, so other machines reach it without a proxy).

**Local Network access.** macOS asks once whether Burrow may reach devices on the local
network, and the agents Burrow runs, with every tool they start, share its answer: without it,
they get "No route to host" for LAN and VPN addresses (Apple's own tools such as `curl` and
`ssh` are exempt, which hides it). macOS ties the answer to the program's signature, and an
ad-hoc signature, which the release archive and `cargo build` give, is a new program with every
build. Sign Burrow with a code signing certificate, the same one and the same identifier every
time, and the answer carries over upgrades. A self-signed certificate does: Keychain Access >
Certificate Assistant > Create a Certificate, type Code Signing. Then:

```sh
codesign --force --sign "<certificate name or SHA-1>" --identifier dev.crusteo.burrow ~/burrow/burrow
```

or upgrade with `examples/upgrade-macos.sh`, which signs for you (below).

## Keep Claude agents signed in

Burrow's Claude agents sign in as `claude` does for you on that host. When that sign-in lapses,
a turn fails with "Claude Code is not signed in on <host>", and `claude auth login` on the host,
over ssh too, fixes it. On a Mac, over ssh, unlock the keychain first
(`security unlock-keychain ~/Library/Keychains/login.keychain-db`). Without that, the login is
saved to `~/.claude/.credentials.json`, the expired one in the keychain is read first, and the
agents stay signed out.

To keep a host's agents signed in however its own sign-in is doing, give Burrow a long-lived
token. Make one with `claude setup-token` (it lasts a year, and works over ssh), then save it
in `claude-token` in Burrow's state folder, readable only by you:

```sh
install -m 600 /dev/null ~/.burrow/claude-token
cat > ~/.burrow/claude-token        # paste the token, then Enter and Ctrl-D
```

Each agent's `claude` then gets it as `CLAUDE_CODE_OAUTH_TOKEN`, which comes before the
keychain and `~/.claude/.credentials.json`. Burrow reads the file each time it starts an
agent's CLI, so a new token needs no restart, and removing the file goes back to the host's own
sign-in. On Linux and macOS a file others can read is not used, and Burrow's log says why. On
Windows Burrow does not check who can read it, so keep it where only you can. An agent created with
its own `CLAUDE_CODE_OAUTH_TOKEN` (`paseo run --env`) keeps it. An `ANTHROPIC_API_KEY` or
`ANTHROPIC_AUTH_TOKEN` in Burrow's environment still comes before any token.

## Run it next to Paseo

Burrow's defaults are made for this: port 6797 (Paseo has 6767) and its own state folder,
`~/.burrow` (or `$BURROW_HOME`, or `--home`). Off Paseo's port it never writes `~/.paseo`. The
host then shows twice in clients, once per daemon; agents started on one are not on the other.
Paseo's CLI without `--host` reaches Paseo.

Two Burrows need a state folder each. One started on a folder another is using stops at once and
says which Burrow has it (`burrow.lock` in the folder is how it knows; leave the file there), and
so does `import-paseo`. If the other is on its way out, as when a service restarts, the new one
waits up to 20 seconds for it.

## Paseo's daemon lock

Paseo's CLI (0.13 on) finds the daemon on its host through `$PASEO_HOME/paseo.pid` (default
`~/.paseo/paseo.pid`): any command without `--host` reads its address there, and with no lock says
"Daemon is not running". A Burrow that has replaced Paseo, listening on Paseo's port (its
`config.json`'s `daemon.listen`, else 6767), holds that lock while it runs, in Paseo's format, so
`paseo ls` in a shell, a cron job's `paseo inspect` and `paseo daemon start` find Burrow. It is
removed when Burrow stops. Burrow never takes a lock a running Paseo daemon holds, and says so in
its log. `--no-paseo-lock` (or `BURROW_NO_PASEO_LOCK=1`) turns it off.

With the lock, `paseo daemon stop` stops Burrow, as it would stop Paseo.

Burrow's agents get `PASEO_HOST` with its address, so their `paseo` commands reach it either way.

## Replace Paseo on a host

Burrow takes over Paseo's port and identity, so every client sees the same host as before, and
`import-paseo` brings over its agents (Claude, Codex, Cursor, pi and Antigravity), projects,
workspaces and labels; each agent's next prompt resumes its session. OpenCode and custom ACP
agents are not imported (see [README.md](README.md#move-a-host-over-from-paseo) for exactly
what comes over).

1. **Stop Burrow** if it already runs on this host (`systemctl --user stop burrow`): the
   import needs its state folder to itself.
2. **Keep the host's identity.** Clients know a host by its server id. A Burrow that has never
   run here has none, and the import gives it Paseo's (it says `server id …, Paseo's`). If
   Burrow ran next to Paseo before, it has its own: copy Paseo's over it first,

   ```sh
   cp ~/.paseo/server-id ~/.burrow/server-id
   ```

   and remove the entry clients made for it on 6797, which they now see as a new host.
3. **Stop Paseo's daemon:** `paseo daemon stop`. If something else starts it again, such as
   Paseo's desktop app or a service of its own, stop that too, or it takes 6767 back. On macOS
   the desktop app runs the daemon and restarts it: quit the app
   (`osascript -e 'tell application "Paseo" to quit'`) and check that nothing holds the port
   (`lsof -iTCP:6767 -sTCP:LISTEN`). If Paseo is in System Settings → General → Login Items,
   remove it there, or it takes 6767 back at the next login.
4. **Import, once.** See what would come over, then do it:

   ```sh
   ~/burrow/burrow import-paseo --dry-run
   ~/burrow/burrow import-paseo
   ```

   It only reads `~/.paseo`. A second run adds nothing. Run it from a login shell (over SSH,
   `bash -lc '~/burrow/burrow import-paseo'`): it reads Codex threads through `codex`, and
   without the profile's PATH every Codex agent's history waits for its first prompt.
5. **Start Burrow on 6767.** In the unit, change `--listen 0.0.0.0:6797` to
   `--listen 0.0.0.0:6767`, then:

   ```sh
   systemctl --user daemon-reload
   systemctl --user enable --now burrow
   ```

   On macOS, change `127.0.0.1:6797` to `127.0.0.1:6767` in the launchd agent and load it as in
   [macOS (launchd)](#macos-launchd).

   On a host booted without systemd (SysV `init`), use an `/etc/init.d/burrow` script that
   starts it with `start-stop-daemon --start --background --make-pidfile --chuid <user>`
   through `bash -lc 'exec ~/burrow/burrow --listen … >>~/.burrow/burrow.log 2>&1'`, enable it
   with `update-rc.d burrow defaults`, and turn off Paseo's own script, if it has one, with
   `update-rc.d paseo disable`.

Clients reconnect to the same address and identity and find the imported agents, which resume
their Claude sessions on their next prompt.

### Going back to Paseo

```sh
systemctl --user disable --now burrow
paseo daemon start
```

On macOS:

```sh
launchctl bootout gui/$(id -u)/dev.crusteo.burrow
rm ~/Library/LaunchAgents/dev.crusteo.burrow.plist
open -a Paseo
```

Paseo's home was never written, so its agents are as they were before the switch. What was done
in Burrow since stays in `~/.burrow`.

## Upgrade

Stop it, keep the old binary as `burrow.prev`, put the new one in place, and start it. The
state folder carries over. To be able to roll back past a change in what Burrow saves, copy
the state folder too while it is stopped.

```sh
tar -xzf "burrow-$version-$target.tar.gz"
systemctl --user stop burrow
cp -a ~/.burrow ~/.burrow.prev               # optional
mv ~/burrow/burrow ~/burrow/burrow.prev
install -m 0755 "burrow-$version-$target/burrow" ~/burrow/
systemctl --user start burrow
~/burrow/burrow --version
```

### Upgrade on macOS

`examples/upgrade-macos.sh` does the upgrade from anywhere, an SSH session or an agent that
Burrow itself runs included, whose turn a direct restart would end halfway:

```sh
mkdir -p ~/.config/burrow
echo "<certificate name or SHA-1>" > ~/.config/burrow/sign-identity    # once
bash examples/upgrade-macos.sh "burrow-$version-macos-universal/burrow"
tail -f ~/burrow/upgrade.log
```

It hands the work to a one-off launchd job in your login session and returns. The job waits until
no agent is mid-turn (up to 30 minutes), stops Burrow, keeps the old binary as `burrow.prev`,
installs and signs the new one, starts Burrow and checks it listens, or puts `burrow.prev` back if
it does not within 90 seconds (`BURROW_LISTEN_WAIT_SECONDS`; the log says how long it took). It
signs from the login session because `codesign` over SSH usually cannot open the keychain.
`BURROW_SIGN_IDENTITY` overrides the file, and `BURROW_DIR` and `BURROW_HOME` the binary's and the
state folder.

## Roll back

```sh
systemctl --user stop burrow
mv ~/burrow/burrow.prev ~/burrow/burrow
# only if the state from before the upgrade should come back too:
# mv ~/.burrow ~/.burrow.new && mv ~/.burrow.prev ~/.burrow
systemctl --user start burrow
```

## Upgrading from carapace

Burrow was called carapace before 0.1.0-beta.1. Burrow 0.2.x is the last release that moves
carapace's state folder (`~/.carapace`) and reads its `CARAPACE_*` variables; to upgrade from
carapace, install a 0.2.x release first and start it once, then this one.

## Build from source

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked -p burrow-daemon --target x86_64-unknown-linux-musl
# target/x86_64-unknown-linux-musl/release/burrow
```

The static build needs no C toolchain beyond the system `cc`; `musl-tools` (Debian/Ubuntu)
provides `musl-gcc` should a dependency ever need it. A plain
`cargo build --release -p burrow-daemon` works on Linux, macOS and Windows too. Builds from a
checkout report its commit; set `CRUSTEO_COMMIT` when building from a source archive.
