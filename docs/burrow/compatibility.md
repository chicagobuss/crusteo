# Compatibility between Burrow and Paseo

Burrow and Paseo's daemon both speak Paseo's WebSocket protocol, version 1, so each side's
clients can talk to the other side's daemon. This page says how far that goes in each direction,
for which versions, and how each claim was checked. "Checked" here means one of three things:
run against the real thing, covered by automated tests, or read from Paseo's source. The tables
say which. The sections after them go into detail, area by area.

Every wire change from Paseo 0.10.3 to 0.15.4 is additive, so one Burrow serves clients of all
those versions. From 0.14.0-beta.2 to 0.15.4 the only new request is `project.suggestions.request` (the
first-run setup's suggested projects), which Burrow answers and advertises (`projectSuggestions`):
the folders that Claude's transcripts and Codex's threads ran in over the last 30 days, grouped
by repository, without the projects already added. The other new feature flags are settings
Burrow does not have: `resumeOnStartupSetting`, `usageSetting` (daemon config) and
`terminalsSurviveRestart` (terminals). Burrow also answers the import sheet's two requests for
Claude and Codex sessions and advertises `importSessionWorkspaceTarget` and `importSessionSearch`
([below](#importing-a-session)). It advertises only the feature flags it implements (`server_info.features`), and
clients hide or refuse the rest.

**Shims, and when they go.** Code that exists only so an older client, daemon or file keeps
working carries a `COMPAT(<name>)` comment saying what it is for and the release it is removed
in, as Paseo marks its own (`COMPAT(agentActiveTurnBehaviors): added in v0.17.2, remove after
…`). A newer peer is told apart by a feature flag or a capability it announces (`host.has(…)`,
`server_info.features`), never by the words of an error. Removing a shim is a line under
"Removed" in the CHANGELOG.

## At a glance

| Direction | Versions | State | How it was checked |
|---|---|---|---|
| Paseo's CLI → Burrow | 0.11.4, 0.12.0, 0.13.2, 0.14.0-beta.2 | Every agent command works, with or without `--host`, from a shell or from inside an agent. `paseo host …` (connected hosts), schedules and terminals do not ([below](#what-agents-and-tools-on-the-host-rely-on)) | [`scripts/paseo-cli-compat.sh`](../../scripts/paseo-cli-compat.sh) against a Burrow with the echo provider: 19 of 19 as expected on each version (0.12.0 and 0.13.2 on 2026-10-27, 0.14.0-beta.2 on 2026-10-28). Real Claude and Codex agents running the CLI inside their own sessions, on two hosts (2026-10-28) |
| Paseo's app and CLI → Burrow 0.3.0 | 0.19.1 | The host queue and its receipts, agents' sends, finish notices, provider switching, message markers and the daemon password, as 0.19.1 has them ([below](#paseo-0191-the-target-for-030)) | Ported from Paseo's source at `v0.19.1`, cited by file and line, and covered by `burrow-daemon` and `reef` tests |
| Paseo's app → Burrow | 0.13.2 (its web build), 0.15.4 (the Windows desktop app) | The core flows work ([below](#paseos-app-against-burrow)), workspace terminals too, and the working-tree diff (Changes and review). File editing, voice, connected hosts and relay pairing do not. Commit, branch and pull-request diffs are not served | 0.13.2 walked through by hand against a throwaway Burrow (2026-10-27). 0.15.4 in daily use against the fleet's Burrows from 2026-11-11. 0.14's app was not walked through; what it adds that Burrow serves (whole-turn pages) is covered by `burrow-daemon` tests. Working-tree diffs are covered by `burrow-daemon/tests/checkout_diff.rs` |
| crusteo and Reef → Paseo's daemon | 0.11.0, 0.12.0, 0.13.2 in daily use | Everything crusteo and Reef use | Daily use on a mixed fleet; `fleet` and `reef` tests against fake daemons in Paseo's shapes |
| crusteo and Reef → Burrow | Burrow | Everything, and what Burrow adds (prompt images kept for every client, the label catalog in reef mode) | `burrow-daemon` tests drive Burrow with crusteo's own `paseo-client` and `fleet`; `reef` tests run a real Burrow; daily use |
| Paseo's state (`~/.paseo`) → Burrow | 0.11.4, 0.13.0, and a desktop-app install | `burrow import-paseo` brings Claude, Codex, Cursor, pi and Antigravity agents (sessions resume), projects, workspaces and labels | Hosts moved over, one with 83 agents from 0.13.0; `burrow-daemon/tests/import_paseo.rs` |
| Burrow → Paseo (going back) | Any | Paseo starts as it was, since its state was never written. What was done in Burrow since stays in `~/.burrow` | [install.md](install.md#going-back-to-paseo); not needed on any host so far |
| Daemon ↔ daemon (Paseo's connected hosts) | 0.13 | Not supported. A Paseo daemon refuses Burrow as a connected host | Read from Paseo's source |
| Agent → agent on another host | Burrow, through Reef | Burrow's own, in place of Paseo's connected hosts: an agent's `send_agent_prompt` for an agent its Burrow lacks goes through Reef when Reef's "Agents can message agents on other hosts" is on (off by default). Burrow advertises `burrowFleetRouting` and speaks `burrow.fleet.*` only with Reef ([Reef's design](../reef/design.md#316-agents-messaging-agents-on-other-hosts)). A target on Paseo's daemon gets the prompt; its notice then follows the agent's next idle, not that prompt's own turn | `reef/tests/routing.rs`: two Burrows and a Reef, in-process |

## Paseo's CLI against Burrow

`scripts/paseo-cli-compat.sh <paseo> <host:port> <repo>` runs each command below with Paseo's own
CLI and says whether it did what it should. Its header shows how to install a CLI version on its
own and start a Burrow that runs no model.

| Command | 0.12.0 | 0.13.2 | 0.14.0-beta.2 |
|---|---|---|---|
| `ls -g`, `ls -a -g` (archived agents too) | works | works | works |
| `run` (waits for the reply), `run --no-wait` | works | works | works |
| `run --new-workspace worktree` (a worktree, its `paseo.json` setup) | works | works | works |
| `send` (waits for the reply), `send --no-wait` then `wait` | works | works | works |
| `send` from inside an agent (`PASEO_AGENT_ID`: shown as from that agent) | works | works | works |
| `run` from inside an agent (a child), `agent detach` | works | works | works |
| `logs`, `inspect`, `stop`, `archive` | works | works | works |
| `delete <id>`, `delete --all` | works | works | works |
| `status`, `daemon status`, `provider models`, `provider diagnostic`, `agent update --thinking` | n/c | n/c | works |
| `host ls` | no such command | refused: "Update the managing daemon to use connected hosts" | refused, the same |

The 0.16 and 0.17 CLIs have not been run through the script yet; what changed for Burrow is
tracked in the crusteo roadmap. From inside an agent, `paseo send --behavior steer` was refused by
the 0.17 client itself ("Update the Paseo host to steer a running turn from an agent") until Burrow
advertised `agentActiveTurnBehaviors`, which it does from 0.3.0.

n/c: not checked. The script passes `--host` to every command and sets `PASEO_AGENT_ID` itself for
the two "inside an agent" rows, so it says nothing about what an agent's own environment gives it.
That is checked separately ([below](#what-agents-and-tools-on-the-host-rely-on)).

The script runs neither `run --workspace <id>` nor a bare `run` in one of Burrow's terminals,
where `PASEO_WORKSPACE_ID` is set. Both failed with "Workspace not found" until 0.3.0: the CLI
asks for the workspaces matching the id (`fetch_workspaces_request`, `filter.query`) and takes
the one with that id, and Burrow matched a query against workspace names only. It now matches
the id, folder, title, project and labels too, and a background workspace asked for by its id is
found, as in Paseo (`workspace-directory.ts`). Covered by `burrow-daemon/tests/workspaces.rs`, not
run with Paseo's CLI. A branch other than the workspace's name, and Paseo's ranking of matches,
are not part of it.

Burrow's own CLI covers what agents use most, with Paseo's flag names, so an agent can use
`burrow` alone: `ls` (`--label <name>` for a workspace label, `--label k=v` for an agent's own),
`inspect`, `run` (`--provider p[/model]`, `--model`, `--thinking`, `--mode`, `--title`, `--cwd`,
`--workspace`, `--env`, `--label`, `--no-wait`, `--wait-timeout`), `send`, `wait`, `logs`
(`--tail`), `rename`, `label`, `stop`, `archive` and `status`. From inside an agent, `run` makes its
child and `send` comes from it, as with Paseo's. Not in it: `run`'s new workspaces and worktrees,
images and `--output-schema`, `logs --follow`, `delete`, schedules and providers; use Paseo's CLI or
the agent tools for those.

Before 2026-10-27 the waits, sends from an agent, `delete --all`, `detach` and `ls -a` failed:
Burrow did not answer `wait_for_finish_request`, `fetch_agent_history_request` or
`agent.detach.request`, did not advertise `agentMessageProvenance`, and left archived agents out
of `includeArchived` reads.

## What agents and tools on the host rely on

Agents, people's shells, cron jobs and hooks use the daemon through more than the protocol: the
environment it starts agents in, the files in `~/.paseo` that Paseo's CLI reads, and how it ends
an agent's processes. Before 2026-10-28 Burrow did none of this, and agents on hosts that had moved
to Burrow lost messages to each other.

| What | Paseo | Burrow |
|---|---|---|
| An agent's environment | `PASEO_AGENT_ID`, `PASEO_AGENT_CWD`, `PASEO_WORKSPACE_ID` for an agent in a workspace, and the daemon's `PASEO_HOME` | The ids, `PASEO_WORKSPACE_ID` too, and `PASEO_HOST` at Burrow's own loopback address in place of `PASEO_HOME` (both set makes the CLI refuse to choose). `PASEO_HOME` and what a Paseo agent, terminal or the desktop app sets are taken out, as Paseo takes them out. On macOS, the Paseo app's CLI folder is put on `PATH` when no `paseo` is on it. Burrow's own folder is put on `PATH` when no `burrow` is on it, so an agent's `burrow` command is the Burrow it runs under |
| What that changes for a `paseo` command an agent runs | It reaches its daemon with no `--host`; `send` is from that agent (since 0.17 it waits for a busy target's turn to end, unless told to steer or interrupt); `run` makes a child of it in its workspace; `heartbeat` works | The same. An agent's send with no behavior steers a busy target on Claude, Codex, Pi and Antigravity, and waits on providers that cannot steer, as Paseo 0.19.1's does (0.17 and 0.18 waited); a steer the turn will not take waits for its end instead of replacing it. Without the ids a send arrived from nobody and *interrupted* a busy target's turn, and `run` made an unparented agent in a new workspace |
| `paseo run --env K=V` | Set in the agent's environment | The same from 0.3.0, kept with the agent for its next start. Before, Burrow read only `config.env`, where `burrow run` put it and Paseo's CLI does not: Paseo's `--env` was dropped, and so was `burrow run --env` against Paseo's daemon. Burrow now reads the request's own `env`, and `burrow run` sends it there (`COMPAT(configEnv)`: also in `config`, for a Burrow before 0.3.0) |
| The desktop's session bus (`DBUS_SESSION_BUS_ADDRESS`), which a CLI keeping its login in the desktop keyring needs (Antigravity's `agy`) | Inherited from wherever the daemon started: the desktop app or a login shell has it | Looked up for each CLI as it starts (Linux): Burrow's own while its socket exists, else `$XDG_RUNTIME_DIR/bus`, else the user's running keyring's or desktop session's. So a Burrow started at boot, or before the latest desktop login, still gives `agy` the live bus. `burrow status` shows it. With nobody logged in to the desktop there is none |
| `$PASEO_HOME/paseo.pid` | Written by the supervisor; every CLI command without `--host` finds the daemon through it (0.13 on) | Written while Burrow runs, in Paseo's format, and removed when it stops ([install.md](install.md#paseos-daemon-lock)). Never over a live Paseo daemon's lock. Without it every bare command said "Daemon is not running … Start with: `paseo daemon start`" |
| `paseo daemon start` | Starts the daemon | Finds Burrow running and starts nothing |
| `paseo daemon stop` | `SIGTERM` to the lock's pid | The same: it stops Burrow |
| Ending an agent's CLI | `SIGTERM` to its process tree, `SIGKILL` two seconds later | The same, to its tree and its own process group, while the CLI still runs. Its MCP servers, running tools and background tasks used to outlive it. A tool already handed to init (`nohup … &` from a shell that has exited) is out of reach under both |
| An `ssh://[user@]host[:port][?daemonPort=N]` host (`paseo --host`, the desktop app's "Remote SSH") | The client runs `ssh -W 127.0.0.1:<daemonPort>` to the host and speaks over its stdio. Nothing changes on the daemon | The same for Burrow, which listens on loopback. Crusteo, Reef (`hosts.json`, a phone's "Add host") and `burrow --host` take the same addresses and run the same `ssh` command, showing what ssh said when it fails ([Reef's install guide](../reef/install.md#hosts-through-ssh)) |
| Agents' CLIs when the daemon stops | Ended with it | Ended before Burrow exits, which a service manager no longer does for them: each leads its own process group |

Checked with Paseo's 0.14.0-beta.2 CLI (and a host's own 0.11.4) on two hosts, with no `--host` and
no `PASEO_*` in the environment, from a shell and from `env -i`: `ls`, `status`, `daemon status`,
`provider ls/models/diagnostic`, `daemon pair` ("Relay pairing is disabled") and `daemon start`.
Then real agents: a Claude agent ran the CLI inside its own session (`ls`, `inspect` of itself,
`send` to a Codex agent in the middle of a turn, `run` of a child), and its message joined the
running turn as a message from it, the child was its own in its workspace, a background task it
started ended when it was archived, and the agents' CLIs ended with a Burrow restart.

Still missing, by how often they come up:
- **Live git state** of workspaces: branch, diff counts and PR state are read when a workspace is
  made and not again; a worktree removed by hand stays listed.
- **Requests not answered:** `project rename`, `worktree create` and `worktree
  archive` (`run --new-workspace worktree` and `workspace archive` do the same),
  `usage`, plugins, Hub, `reload` (the daemon's config), and `daemon stop` and `restart` given
  `--host`.
- **`run --output-schema`** is not enforced by the provider; only the CLI's own retry applies.
- **Paseo's daemon settings** in `~/.paseo/config.json` are not read: a daemon-wide system
  prompt, per-provider `env` and `command` overrides, `daemon.cors.allowedOrigins`, and
  `daemon.auth.password`, a bcrypt hash Burrow cannot check. Burrow takes its password from
  `PASEO_PASSWORD` or `--password-file` instead, and says at start when Paseo's config has one
  and Burrow has none ([the daemon password](#the-daemon-password-and-origins)).
- **MCP servers** a client asks for are not passed to the agent (Burrow's own `paseo` server is;
  [below](#agent-tools-mcp)); Burrow does not say it supports them.
- **Paseo's orchestration skills** in `~/.claude`, `~/.codex` and `~/.agents` are not kept up to
  date.
- **Logs:** Burrow logs to stderr. Under launchd and SysV init its log file is not rotated, and
  `daemon status` names `~/.paseo/daemon.log`, which Burrow does not write.

## Agent tools (MCP)

Paseo gives its agents an MCP server, `paseo`, with tools to make and steer other agents, make
workspaces, keep heartbeats and schedules, and answer permissions (`mcp__paseo__create_agent`
and so on). Burrow gives Claude and Codex agents the same server, with Paseo 0.14.0's own
catalogue: its `tools/list` output (names, titles, descriptions, input schemas), captured from a
real daemon, is what Burrow serves, the agent-scoped catalogue to agents and the top-level one to
other clients. A test checks every tool Burrow serves against it. Checked with real agents
through Paseo's CLI 0.14.0: Claude, Codex, Cursor, OpenCode, Gemini, pi and Antigravity agents
each called `list_hosts` and `list_agents` and gave back the host's `serverId`, and a Claude agent
made a child with `create_agent` and was told mid-session when it finished.

- **Handed to the CLI** as Paseo does: Claude by `--mcp-config` (beside the user's own servers),
  Codex by `config.mcp_servers` on `thread/start` and `thread/resume`, pi by an extension that
  registers the server for that session (`pi.registerMcpServer`, as Paseo's own pi extension
  does; the user's `mcp.json` is left alone).
- **ACP agents** (Cursor, OpenCode, Gemini, Antigravity) get it in `mcpServers` on `session/new`,
  `session/load` and `session/resume`, where Paseo's ACP client sends none: over HTTP when the agent's
  `mcpCapabilities.http` says it takes that, else as a stdio server, `burrow mcp-bridge`, which
  relays each JSON-RPC line to the HTTP server with the agent's token (passed in its environment,
  not its arguments). Gemini CLI connects MCP servers only in folders it trusts
  (`~/.gemini/trustedFolders.json`) and asks permission before each tool call, as it does for its
  own servers; Cursor asks too.
- **Antigravity** names the server in `_meta.antigravity.eagerMcpServers` too, so that agy loads
  the tools up front. Otherwise it reads a file about each tool before first calling it. Before
  Burrow ran agy over ACP the tools came from a plugin, `~/.gemini/config/plugins/burrow/`.
  Burrow removes the two files it wrote there, if they are as it wrote them. A plugin that was
  turned off (`agy plugin disable burrow`) stays, and agy agents still get no tools.
- **Tool rows:** an MCP call by Cursor, OpenCode, Gemini or Antigravity is named
  `mcp__<server>__<tool>`, with the tool's arguments as its input and `{output}` as Claude's
  detail has them, so clients show "List hosts" with Paseo's context rather than "Other" or
  "call_mcp_tool". ACP has no field for it: the name is read from
  Cursor's `rawInput`, Gemini's title `<tool> (<server> MCP Server)` and OpenCode's `<server>_<tool>`
  (for a server the session was given), and from agy's tool name, `mcp_<server>_<tool>`, or its
  `call_mcp_tool` parameters.
- **pi's extension** is `<home>/pi/burrow-mcp-servers.mjs`, written by Burrow; it holds no token.
  The servers come in `BURROW_PI_MCP_SERVERS`, which it removes, so the commands pi runs do not
  inherit it. pi reaches the tools through its `codemode` tool, as for any server it is given
  without an `exposure`.
- **Loopback only:** the server listens on `127.0.0.1` on a port of its own, whatever `--listen`
  says, and rmcp checks `Host`. Each agent's entry carries a bearer token of its own, and the
  token is what names the caller, so one agent cannot act as another; Paseo serves it on its main
  port and takes the caller from a `?callerAgentId=` query anyone can write.
- **A token for every caller (0.2.0).** A client that is not an agent, which gets the top-level
  catalogue, sends the token Burrow writes to `<home>/mcp-token` (readable by its user alone, kept
  across restarts). A request with no token, or one Burrow did not issue, is refused. Before 0.2.0
  a request with no token was a top-level client, so any program on the host could create and prompt
  agents; 0.3.0 removed the `--mcp-tokenless` switch that brought that back. No client Burrow supports called it with no token, which was checked before it was
  required: every provider's entry carries the agent's own token (the pi extension's servers too); Paseo's apps and
  CLI use the WebSocket, and these protocol notes list no use of this server by them; and its
  address, new at every start, is in no file they read (the daemon lock holds the WebSocket's).
  Only Burrow's own tests called it that way. The file keeps out other users of the host and
  anything that cannot read the user's files; a program running as the same user, an agent's own
  shell included, can still read it, as it could always have called the server.
- **Served (32 of Paseo's 40):** `list_hosts` (this host, and the fleet's others through a Reef
  that routes; [Reef's design, 3.16](../reef/design.md)), `create_workspace` (local, or a
  worktree branching off or checking out a branch), `list_workspaces`, `archive_workspace`,
  `rename_workspace`, `create_agent`, `send_agent_prompt`, `get_agent_status`,
  `get_agent_activity`, `list_agents`, `cancel_agent`, `archive_agent`, `kill_agent`,
  `update_agent`, `set_agent_mode`, `list_pending_permissions`, `respond_to_permission`, the
  schedule and heartbeat tools, `list_providers`, `list_models`, `list_profiles` (always empty)
  and `inspect_provider`. Results carry `structuredContent` and Paseo's model-visible text (each
  list's `_count` and `_ids`, then the JSON); errors are their message, as a thrown error is.
- **Scoped to the calling agent,** as Paseo's are: what it makes is its child in its workspace,
  paths resolve against its directory, `list_agents` defaults to its directory, heartbeats are its
  own, and `send_agent_prompt` is a message from it (steering a running turn), answered at
  admission with Paseo 0.19.1's receipt. Its description and behaviours are 0.19.1's
  (`tools/paseo-tools.ts`); the other tools' are 0.14's, as 0.19's changes are to inputs Burrow
  does not take yet.
- **Burrow's own `list_agents` filter:** `workspaceLabels` keeps the agents whose workspace has
  every label named (any case), across all directories unless `cwd` is given, and each agent
  listed carries its `workspaceLabels`. Paseo's agents have only their own `key=value` labels, and
  its `ls --label` matches only those. `burrow ls --label <name>` does the same from the shell
  (`--label key=value` still matches an agent's own). `fleet: true` lists every connected host's
  agents through the Reef, each with its `host` and `serverId` (`burrow ls --fleet`).
- **Finish notices:** `create_agent` and `send_agent_prompt` with `notifyOnFinish` (the agent
  default) tell the caller how the other agent gets on, by Paseo 0.19.1's rule
  (`finish-subscriptions/`, `following.ts` `decide`): an error, a close, a cancel or a
  permission request (once per request) as it happens; each turn's end as `finished` with its
  reply, at once; while work that will start the child's next turn is pending (a turn, background
  work, queued messages, agents it waits on), the notice names it and the watch follows the child
  until it settles (a last `finished`) or 24 hours pass, the limit running during a followed turn
  too. A turn the child reported itself (it messaged its caller, the message saved, and started no
  tool since; another agent's message steered into its turn is not its work, #11583) is not
  told. Subscriptions are Paseo's records, kept in `finish-subscriptions.json` (written whole,
  through a file beside it; one that cannot be read is kept aside and logged, not taken for an
  empty list; 0.2's records are read as subscriptions to the child as a whole). A prompt's
  subscription is pending until the child's CLI takes the prompt up, then replaces the earlier
  ones of the same caller and child; a prompt that never gets a turn (refused, withdrawn, not
  delivered) removes its own and leaves them, and a withdrawal is answered once its
  subscription is gone from the file; who watches the caller then looks again. A turn that ends
  while a newer prompt of the pair waits for its dispatch is decided once that prompt is; a turn
  cut off for a prompt that takes its place is not an end. `create_agent` registers its
  subscription once the child exists, before its first prompt goes, and it stops once the child
  is detached from its caller. The watch reads what the child did in order (its report among it),
  from where the CLI took the prompt up. The reply a notice carries is the child's latest
  assistant message as the turn left it, read as Paseo reads one. A notice is a message to the
  caller under `<subscription>:final` or `<subscription>:permission:<request>` (one that leaves
  the watch following has its own id, as in Paseo), naming the child's title and host, so a
  repeat is a duplicate the caller's queue refuses; it steers (queued behind a turn that cannot be
  steered), after the quiet window, and never unarchives the caller; it counts as told once the
  caller's CLI took it up, or its user withdrew it. A caller with a subscription keeps its CLI
  through an idle release. A child on another host is followed by the Reef, which sends its
  notices here; the caller's subscription to it is saved before the prompt goes, kept as work its
  caller waits on, and ended by that route's notice (also by the notice of a route this host does
  not keep, which the Reef kept and so retired the pair's earlier ones), or once its caller is
  gone. The Reef's answer says whether it follows the route (`followed`): the route it took last
  retired the pair's others, so the answers' order decides, not the prompts'; one not followed
  ends at once, and one followed ends the pair's other subscriptions. A route replaced while its
  notice waited to be queued, or waited in the caller's queue unsent, says nothing more: the
  notice is taken back. The Reef keeps the turn that asked for a permission with the route before
  it tells of the question, and asks of that turn after a restart too; that turn cut off for a
  prompt that took its place leaves the target followed as a whole. A wait for a turn reads its
  error from Burrow's own error row, never from a prompt a sender gave a like id. After a
  restart every agent is closed until
  its CLI starts again, so a subscription resumed then may tell `was closed` where Paseo's stored
  status would say how the child's last turn ended. `wait_for_finish` waits for what was queued
  for the agent when it was asked to go first, a person's prompt still being sent included, and
  reads the agent after that, as Paseo's does; a timeout carries no reply, and Burrow's `outcome`
  is only ever that of the turn the answer is of. A Stop is answered once the queue it holds is
  on disk.
- **Not served:** the terminal tools (Burrow's terminals are for clients, not yet for agents),
  the workspace script tools and `speak` (Burrow has no scripts or voice), checking out a pull request in `create_workspace`, provider
  features in `create_agent` and `update_agent` (refused with a message), and `serverId` for
  another host except where a Reef routes: there `send_agent_prompt`, `get_agent_status`,
  `get_agent_activity` and `list_agents` take one, and `cancel_agent` and
  `respond_to_permission` find the agent by its id; creating agents and workspaces elsewhere is
  refused with a message (Burrow has no connected hosts of its own). Paseo's two-second batching
  of an agent's messages is not done: a message is delivered at once.

## Schedules

`schedule/create`, `list`, `inspect`, `logs`, `pause`, `resume`, `delete`, `run-once` and `update`,
as Paseo's `schedule/` service has them (`paseo schedule …`; `paseo heartbeat …` is the same
requests with the calling agent as the target). Checked with Paseo's CLI 0.11.2 against a
throwaway Burrow: create with `--every` and `--run-now`, `ls`, `inspect`, `logs`, `run-once`,
`pause`, `resume`, `delete`, and `heartbeat create` from inside an agent.

- **Cadence:** `every` N ms, or a five-field cron (`*`, lists, ranges, steps; no names) matched
  minute by minute in its IANA time zone, UTC without one. `every` runs at once unless
  `runOnCreate` is false; a cron waits for its first slot unless it is true. A cron updated
  without a time zone keeps the one it had.
- **Runs:** every second, an active schedule that is due claims its slot and moves `nextRunAt` to
  the first slot after now, so each slot runs once and a long run queues none behind it; one run
  at a time per schedule. A slot missed while Burrow was down is skipped. A run under way when
  Burrow stops is failed at the next start ("Daemon restarted before the scheduled run
  completed").
- **An agent target** gets the prompt headed `Schedule "name" fired (id=…, run=…).`, followed by a
  `<paseo-message kind="schedule" …/>` marker ([below](#agent-message-markers)); its timeline shows
  a `heartbeat` call (`callId` `paseo-system:<message id>`, sparkles icon; before 0.3.0 the id was
  the sha256 of the old envelope), not a user prompt, and it does not title the agent. A busy agent fails the run;
  a deleted or archived one completes the schedule, as archiving it later does. The run waits for
  the turn: a permission request or an error fails it; its output is the last reply.
- **A new-agent target** gets a new workspace for its `cwd` (a new worktree with `isolation:
  "worktree"`), an agent labelled `paseo.schedule-id` and `paseo.schedule-run` with the prompt as
  its first message, no attention notification, and its workspace archived after the run unless
  `archiveOnFinish` is false. A `cwd` that is gone completes the schedule.
- `maxRuns` and `expiresAt` complete a schedule; `run-once` runs outside the cadence, leaves it
  alone, and answers when the run is over. Errors are `rpc_error` with code
  `schedule_request_failed` and Paseo's messages.
- **Kept** in `<home>/schedules/<id>.json` in Paseo's format; `import-paseo` copies Paseo's
  `~/.paseo/schedules/` as they are, so a heartbeat carries on with its agent, paused or not.
- Paseo's schedule and heartbeat MCP tools are served ([above](#agent-tools-mcp)), with the
  `createOrReplace` only they use.

## Paseo's app against Burrow

Paseo 0.13.2's web build (in its server package, `dist/server/web-ui`), served from a local
folder and connected to a throwaway Burrow by **Direct connection**. Burrow was started with
`--allow-origin` naming the page's origin, since a page's WebSocket sends one.

| What | Works | Note |
|---|---|---|
| Direct connection: host and port | yes | With a password too, from 0.3.0: the app's password field, as for Paseo's daemon ([below](#the-daemon-password-and-origins)) |
| Sidebar: projects and workspaces | yes | |
| Sort by **Created** and **Last prompt** | yes | Needs `workspaceSortTimes`, which every host must have, or the app turns these sorts off everywhere |
| History, Search | yes | |
| An agent's conversation, live replies | yes | |
| Send a message | yes | |
| **New workspace** with a first message; the tool, model, thinking and mode pickers | yes | Needs `providersSnapshot`. Without it the pickers stayed on "Loading..." |
| A permission prompt, **Accept** | yes | |
| A workspace's **Setup** panel | yes | Needs `workspaceSetupObservation` |
| Terminals | yes | Workspace terminals: list, watch, create, attach with the screen restored (one Restore frame, or replay chunks for a client advertising `terminal_chunked_replay`), input, resize with size ownership, rename, capture, kill. Not kept across a restart of Burrow; terminal activity (`activity`, attention notices) is not tracked |
| Changes (diffs) and review | yes | Working-tree diffs: `subscribe_checkout_diff_request` answers with the snapshot and `checkout_diff_update` follows while the tree changes, for uncommitted, base, and all (`checkoutDiffAll`). `unsubscribe_checkout_diff_request` and `subscription.release.request` both end it, and so does the socket closing. A checkout's status (`checkout_status_request`: dirty, branch, upstream, base) names the default branch as `baseRef` on an ordinary repo, so All changes has a ref to send; `baseRefExact` stays the stored worktree base. Not served: commit, branch and pull-request diffs, discard, commit, and `checkout_status_update` |
| File editing | no | Not served |
| Schedules | served, not walked through | Burrow answers every `schedule/*` request ([below](#schedules)); the app's page was not tried against it |
| Voice | no | |
| Hosts management, connected hosts | no | |
| Pairing link, relay | no | Direct connection only: Burrow has no relay |
| Import a session | served, not walked through | Claude and Codex sessions only ([below](#importing-a-session)); the app's sheet was not tried against it |

This walkthrough found and fixed `providersSnapshot`. Burrow answered the request, but did not
advertise the flag the app waits for.

## Importing a session

Paseo's Import session sheet lists the sessions its providers' CLIs keep on the host and makes an
agent of the one picked. Burrow does this for **Claude and Codex only**: the other providers list
nothing, and importing one is refused ("Provider 'x' does not support importing sessions").
Checked by `burrow-daemon/tests/import_sessions.rs` (fake providers) and the two providers' unit
tests, and read from Paseo's source (`import-sessions.ts` and the providers' listings). The app's
sheet was not tried against it.

- **Listing.** `fetch_recent_provider_sessions_request` takes `providers`, `cwd` (the sessions of
  that folder, a symlink to it counting as it), `since`, `query` (in a session's name, a prompt or
  its folder's name, in any case) and `limit` (1 to 200), and lists the newest first. Sessions
  that only made an agent's title are left out. So are those an active agent has, counted in
  `filteredAlreadyImportedCount`; an archived agent's session is listed. A provider that fails
  is named in `providerErrors`, and both keys are left out when empty, as Paseo's are.
- **From the CLIs' own records.** Claude's transcripts: a session is named by its `/rename`, else
  the summary the CLI wrote, else its first prompt, and a slash command shows as typed. Claude
  reads a transcript's first lines and its last 512 KiB, where Paseo reads all of it, so a
  prompt before the last 512 KiB of a very long transcript is not the latest shown. The
  session's id is the transcript's file name, which is what `claude --resume` takes. Codex's
  `thread/list`, asked for the folder and kept to it again here, names a thread by its name,
  else its preview.
- **Importing.** `import_agent_request` answers with a `status` frame, `agent_resumed` or
  `agent_create_failed` with why, as Paseo's. The agent starts `closed`, as every agent does after
  a restart, with the session's conversation as its timeline, so importing starts no CLI; its
  first prompt resumes the session. It joins the workspace asked for or else the one for the
  folder (made, with its project, when there is none) and runs in that workspace's folder. It is
  named by the session's `/rename` (Claude), else by its first prompt, as any agent is. An
  archived agent of the session comes back in place of a new one, with its timeline as it was.
  Paseo's older `{provider, sessionId}` shape is accepted.
- **Where it differs from Paseo.** A session whose folder is gone is refused ("Working directory
  does not exist or is not a directory"); Paseo imports it. An archived workspace for the folder
  is not brought back, a new one is made. A failed import sends no `activity_log` entry.

## What changed in Paseo 0.12.0 → 0.13.2 → 0.14.0-beta.2

Read from `git diff v0.12.0 v0.13.2` and `git diff v0.13.2 v0.14.0-beta.2` of Paseo's
`packages/protocol`, `client`, `cli`, `app` and `server`, and from 0.14's changelog.
`protocolVersion` is still 1.

| Change | Who needs it | Burrow |
|---|---|---|
| `send_agent_message_request.sessionMode` | CLI, app | Done: the mode is set before the prompt |
| `workspaceSortTimes`: `createdAt`, `lastUserMessageAt` on workspaces | App sidebar | Done |
| `workspaceSetupObservation`: `workspace.setup.subscribe.request`, `setupStatus` on workspaces | App setup panel | Done |
| `connectedHosts`, `hostMultiplexing`: `hosts.*` requests, host routing | CLI `host`, app, daemon-to-daemon | Not done |
| `agentMessageBatching`, `sourceAgentServerId` | Daemon-to-daemon only | `sourceAgentServerId` done in 0.3.0: the sender is named with its host (marker `source-server-id`, `sender.serverId`) and not looked up here. `agentMessageBatching` not done |
| `deliveryStatus: "queued"` on a send's reply | CLI prints "queued" | Done: from 0.3.0 every send admitted to the queue is answered at admission and says "queued"; a person's steer or interrupt leaves it out ([the host queue](#the-host-queue-on-the-wire)) |
| `checkoutDiffAll` ("All changes" in review) | App | Done. `compare.mode` `all` is the worktree, untracked files included, against the merge base; `uncommitted` is the worktree against `HEAD`; `base` is `HEAD` against that merge base and leaves the worktree out. Burrow reads again every second (Paseo watches the filesystem and waits 1s). Line `tokens` are omitted. A file removed from the index but still on disk can show as a deletion and an untracked add; Paseo hides that pair with a private index |
| `fileByteWrites` | App file editor | Not done; Burrow edits no files |
| Hello `sessionPermissions`, `routed`, `producer` | Connected hosts | Ignored |
| 0.14: `wholeTurnTimeline`, `wholeTurns` on `fetch_agent_timeline_request` | App: folding finished turns (its client asks only a host that advertises it) | Done: a tail or older page starts at a turn's first row, and an older page runs to the end of its last turn. A turn is rows with one turn id, or without ids, a prompt, an agent message or a heartbeat and what follows |
| 0.14: idle runtimes released after an hour (#7782) | Hosts with many agents | Done: an idle agent with a session to resume, no subagent busy and no ACP terminal running has its CLI stopped after an hour; its next prompt resumes the session. `idleRuntimeCleanupSetting` (the on/off switch in the app) is not advertised: Burrow has no daemon config requests |
| 0.14: Claude launched as `CLAUDE_CODE_ENTRYPOINT=Paseo`, not `sdk-ts` (#7976) | Subscription limits | Done as `Burrow`, after clearing a parent Claude session's variables, as Paseo does |
| 0.14: `speechSettings`, `speech.local_models.*` | App voice settings | Not done; Burrow has no voice |
| 0.14: `terminalsSurviveRestart`, `killTerminals`/`keepTerminals`, `terminalCleanupUnconfirmed` | App terminals | Not done: Burrow's terminals end when it stops, so it does not advertise them surviving |
| 0.14: `cachedClientBundles`, plugin tools and MCP servers | Plugins | Not done; Burrow has no plugins |
| 0.14: `envOverrides`, `features` in daemon config | App settings | Not done |
| After 0.14.0-beta.2 (Paseo's `main`): `resumeOnStartupSetting`, `resumePrompt` | Agents running when the daemon stopped | Not done yet; waits for a release |

No timeline item types or agent snapshot fields changed in that range.

## crusteo and Reef against Paseo's daemon

crusteo's desktop and Reef read Paseo daemons of 0.11.0, 0.12.0 and 0.13.2 every day, alongside
Burrows. They use the feature flags each host advertises (`directorySync`,
`backgroundWorkspaces`, `providersSnapshot`, `workspaceLabels`, ...) and send nothing a host
does not advertise. Nothing in 0.13 breaks them. One small gap: an agent message's
`sender.serverId` (a sender on another host) is ignored, so the sender's title is looked up on the
wrong host. (A prompt carrying several agent messages, which used to show as raw text, is shown
as one item per message since 0.3.0, in both marker forms.)

## Paseo 0.19.1, the target for 0.3.0

0.3.0 follows Paseo **0.19.1** (2026-12-03), held there until the cut. The plan is the 0.3.0
north-star (`crusteo/design-030-northstar.md` in the crusteo folio); its milestones are M1 to M9.
Read against `v0.18.1` (`packages/protocol/src/messages.ts`, and the server where noted).

| 0.19 addition | What it is | Burrow |
|---|---|---|
| `features.agentMessageQueue`, `nonAgentMessageQueue`, `agentActiveTurnBehaviors`; `activeTurnBehavior: "queue"` for every sender | The queue lives on the host, saved, for agents' messages and people's prompts alike | Done (M2 to M4): Burrow's inbox, re-ported to 0.19.1, saved to disk, on the wire, all three flags advertised. [Below](#the-host-queue-on-the-wire) |
| `agent.queue.sync`, `agent.queue.update` | The queue as a synced collection | Done (M4), incremental |
| `agent.queue.withdraw`, `agent.queue.promote` | Drop a queued message; send one, and everything before it, now | Done (M4); the desktop and Skiff use them from M5, and their own queues go |
| Receipts at admission on `send_agent_message_response` and `send_agent_prompt` | `deliveryStatus: "queued"`, `messageId`, `activeTurnBehavior`, `guidance` | Done (M4), [below](#the-host-queue-on-the-wire) |
| Agent senders default to `steer`, queued on a provider that cannot steer (0.19.1, #11915) | What Burrow's `auto` already does (`agents/receipt.rs`) | Kept; the planned change to `queue` is dropped |
| Notices: `finished` at every turn end, none when the child already messaged its caller (#11583); the `message` event is gone | | Done (M6), `finish-subscriptions/` ported as written (M6b): replacement on dispatch, parent ownership, the ordered observation. [Above](#agent-tools-mcp) |
| `features.providerSwitching`; `agent.provider.switch.request/response`; the `provider_switch` timeline item; `expectedProvider`; `activeSegmentStartSeq`; client capability `timeline_provider_switches` | Switch a chat to another provider and keep the conversation | Done (M7), [below](#provider-switching) |
| `<paseo-message …/>` markers after an agent's message, instead of the `<paseo-system>` envelope | What agents read | Done (M4): [below](#agent-message-markers) |
| `agent.timeline.rewind`, `retirements`; capability `timeline_rewind_operations` | Conversation rewind | After 0.3.0; Burrow serves no rewind |
| `archive_workspace_request.force`, `directoryLeftBehind`; `import_agent_request.newWorkspace` | Archive keeps a dirty worktree unless forced; import makes a new workspace | Not in 0.3.0. Burrow archives a worktree as 0.18 did, removing it whatever its state (Paseo's app reads `checkout_status_request` first and warns), and imports into the workspace asked for or the folder's |
| `daemonToolsConfig`, `connectedClients`, workspace script tunnels, tunnel providers, plugin scorecards, `usageReportUpdates`, `routedNetworkTunnel` | | Not asked for: Burrow does not advertise them, so Paseo's app hides them |
| Relay end-to-end encryption; Node.js 22.16 | | Paseo's own relay and daemon only |

A host still on an older Paseo is upgraded, not worked around (owner, 2026-12-04).

### Provider switching

Paseo 0.19.1's switch (`agent-manager.ts` `switchAgentProvider`, `provider-switch-turn.ts`,
`session.ts:9924-10143`), ported as written (`agents/switch.rs`):

- **Request.** `agent.provider.switch.request {agentId, provider, model?, modeId?,
  thinkingOptionId?, providerOptions?, text, messageId, images?, activeTurnBehavior?: "queue"}`
  answers `agent.provider.switch.response {requestId, agentId, accepted, agent?, error,
  deliveryStatus?, messageId?}`: accepted with the agent once the first turn on the new provider
  started; `deliveryStatus: "queued"` and the `messageId` when it waits in the queue (asked to, or
  behind messages queued for the provider it leaves, which go first, as a queued message: the
  queue's cap holds, and it takes its place's `seq`); refused with Paseo's words otherwise (a
  running agent, pending permissions, an unknown or unavailable provider, the provider it is on),
  with the agent (left out if it is gone) when the chat moved, or this request's first turn went
  to the provider, and only that turn failed to start. `features.providerSwitching` is
  advertised. Reef gives a phone's switch three and a half minutes, so a slow but valid switch is
  not shown as failed.
- **Retries.** One request of a `messageId` runs at a time; a retry waits for it. Its receipt is
  kept with the agent (in its saved config, the last 256), as Paseo's message receipts: a
  person's is pending once its prompt went to the provider, and completed once its turn began; a
  queued one's has none until its turn began, then completed. A retry of a completed one is
  accepted again and starts nothing (with `deliveryStatus: "queued"` and `messageId` when it asks
  to queue), after a restart too; of a pending one is refused `agent_request_outcome_unknown`;
  with other content (text, images, provider or settings, a setting absent counting as `null`;
  not `activeTurnBehavior`) is refused `agent_request_key_conflict`. A model, mode or thinking
  sent as `null` stays `null` in the queue entry; `providerOptions: null` is left out.
- **Images.** Inline `images`, then each `attachments` entry of type `uploaded_file` with role
  `image`, read as Paseo reads one: a regular file of at most 50 MB inside `<home>/uploads`, in
  Paseo's words otherwise (Burrow takes no uploads itself, so such a file is put there by another
  means). Sends to an agent are admitted in the order they came, each with its images kept first,
  so none is sent or saved without them; a switch's image that cannot be written refuses it.
- **Started means taken.** Each adapter says a prompt's turn started only once its CLI has the
  prompt: Codex once `turn/start` is answered (or `turn/started` names it), Claude once the
  prompt is in its input, pi once it answers `prompt` (or starts a run), and an ACP agent once it works on it (output, a tool call, a plan, a
  permission, or its answer); a prompt refused or lost before then fails without starting. A
  queued batch whose turn fails or closes before it started stays queued, held, as Paseo keeps a
  message whose turn start was rejected.
- **The move.** The new provider's session opens first, and one whose CLI opens a session by
  itself (Codex, ACP agents) is waited for until it names it, or until it fails, with its CLI's own
  error; one that fails, or ends before the commit, leaves the chat as it was, its session
  untouched. A session let go of earlier is waited for to exit, as any opening waits. Then, under
  the old session's event lock, the agent is looked at a last time (idle, asking nothing, not
  deleted); the rows the old session held to run together are written, the old session goes
  without closing the agent (a finish notice never says it closed, even when its CLI exits on the
  switch's interrupt), and nothing it, or a session let go of earlier, says after that is the
  chat's; a `provider_switch` row, the new provider's, is written with the agent's record moved
  to the new provider and the switch's model, mode and thinking (nothing inherited; the session
  it left is kept in its saved config as `previousSessions`), naming the new session and its model
  when it named them as it opened. The prompt that starts the new provider's first turn, of any
  kind, carries the chat's last 80 projected entries before the row, in whole turns, as text
  ahead of the prompt (`handoff.rs`), the timeline's row only the prompt; until the provider takes
  a turn up (a prompt it refused does not count), the next one carries them again, and none after;
  a switch to that provider is retried as the first turn until then. A direct switch is answered
  once that turn began (accepted), or with the error and the agent when it failed, closed or was
  stopped before (its start allowance runs from when its prompt went); a queued one the provider
  refused stays queued, held. A queued switch
  released while a turn runs cuts it off (`canceled`, cause `switch`); a queued switch to the
  provider the chat is on with a mode it lacks is not sent. A switch to a provider not found yet
  at a start waits for discovery. Queue entries carry `providerSwitch`; a waiting switch counts as
  queued work for waits and finish notices.
- **Timeline.** `fetch_agent_timeline_response.activeSegmentStartSeq` is the latest
  `provider_switch` row's seq, 0 for none. The row opens a turn for whole-turn pages, and tool
  calls after it are not folded into ones before it with the same id. A client without
  `timeline_provider_switches` is sent no such row, fetched or live.
- **`expectedProvider`** on `set_agent_mode/model/thinking_request`: without it, a change is
  refused while a switch is under way (the agents' `update_agent` and `set_agent_mode` tools too).
  Every change is made under the agent's lock, so none lands across a switch: one with it waits
  for the switch, and is refused when the chat is on another provider then. (Burrow serves no
  `agent.config.apply` or features.) A permission answer goes to the CLI under the session's
  event lock: a switch cuts the session off before it, and it finds nothing to answer, or after
  it reached the CLI.
- **A crash mid-switch.** The switch is kept as under way in the agent's saved config before the
  old session goes, with where its timeline ended (read from disk if it is not loaded); at the
  next start, one with a `provider_switch` row after that moves the record to the new provider
  (closed), and one without is dropped, the chat where it was.
- **Differences.** A provider whose CLI opens no session by itself (Claude, pi) names
  its session once its first turn runs, so the row's `toSessionId` is null for it; Burrow has no
  rewinds, so nothing is said of them; provider options are passed on to nothing. A new session
  that does not name itself within 60 seconds fails the switch. An ACP agent's error answered
  before it did anything for the prompt is a refusal, where Paseo counts the prompt sent as taken.
  A switch is under way (for `expectedProvider`) from when its prompt's turn
  is sent, not from when it was asked. Paseo's own end-to-end test that a Stop-held message goes
  along with a switch to the new provider (`provider-switching.e2e.test.ts:943`) disagrees with
  its delivery code and unit test (`delivery.ts:1375-1388`, `delivery.test.ts:3108`); Burrow
  follows the code: the held message goes first, to the provider it was sent for.

### The host queue on the wire

- **Sync.** `agent.queue.sync.request {args: {agentId}, subscribe?: {}, sync?: {epoch, afterSeq}}`
  answers `{sync: {mode, epoch, headSeq, reason?}, snapshot | delta, subscriptionId?, error}` as
  Paseo's synced collections do (`packages/protocol/src/sync/`): items are
  `QueuedAgentMessagePayloadSchema` entries, `meta` is `{held}`, one sequence covers both. A
  cursor of this epoch gets the changes since (removals included, up to 5,000 remembered); none,
  another epoch's or an expired one gets a snapshot with its `reason`. Each change after that is
  one `agent.queue.update {subscriptionId, epoch, prevSeq, seq, event: {upserts, removals,
  meta?}}`. The epoch is new with each daemon start. `subscription.release.request` ends it. An
  unknown agent is the response's `error`. Entries carry no `attachments`: Paseo names images as
  uploaded files with a size, which Burrow does not keep; a queued person's images still reach
  the agent.
- **Withdraw and promote** answer `withdrawn`/`promoted` with `reason` `not_found` or
  `already_dispatching` (a batch is handing it to the provider), after the queue is saved and its
  update sent. Promote sends the message and everything queued before it, with `steer` or
  `interrupt`, and reopens a held queue.
- **Receipts.** A message admitted to the queue (any but a person's steer or interrupt) is
  answered at admission, once it is saved, with Paseo's receipt on `send_agent_message_response`:
  `deliveryStatus: "queued"`, `messageId`, `activeTurnBehavior` (`queue`, `steer` or
  `interrupt`, as resolved) and `guidance`, Paseo's words but "about 1 second" for Burrow's quiet
  window. A retry of the send while it waits gets the same receipt. A person's steer or interrupt
  is answered once it has its turn, with `turnId` (Burrow's, beside Paseo's fields). Agents'
  `send_agent_prompt` is answered the same way, with Paseo 0.19.1's guidance (plus the
  notification line when it will be told of the turn's end).
- **Behaviours** are Paseo's (`AgentActiveTurnBehaviorSchema`: `interrupt`, `steer`, `queue`);
  anything else does not validate. An agent's message with none steers (queued behind a turn whose
  provider cannot steer); a person's interrupts. A client that does not send
  `agent_active_turn_behaviors` gets Paseo's mapping for an agent's message: it queues unless it
  asks to interrupt (older CLIs and hosts sent `steer` meaning "wait"; `session.ts:9913-9921`,
  `COMPAT(agentActiveTurnBehaviors)`). Burrow's CLI, paseo-client (the desktop and Reef) and
  Paseo's own clients since 0.17.2 send it.

### Agent message markers

What a provider is handed when a prompt is not simply its user's, as Paseo 0.19.1 writes it
(`server/agent/agent-messages/envelope.ts`, `formatAgentMessage`). Burrow writes it from 0.3.0;
anything that reads provider transcripts or prompts (the fleet's timeline, Reef's records, a
classifier keyed on the old `<paseo-system` prefix) must read this form and the old one.

```
{text}

<paseo-message kind="…" message-id="…" [source-agent-id="…"] [source-server-id="…"] [source-agent-title="…"] [event="…"] [source-url="…"] length="N"/>
```

- The text comes **first**, raw (not escaped), with its leading whitespace removed; then one blank
  line; then the marker, last. `N` is the text's length in UTF-16 code units (JavaScript's
  `length`), so a marker-like string inside the text can never be mistaken for the end.
- Attribute values are XML-escaped (`&amp; &lt; &gt; &quot; &apos;`), in the order shown.
- `kind`: `agent-message` (another agent's message: `source-agent-id`, `source-agent-title` when
  it has a title), `agent-notification` (a notice about a child: also `event`, one of `finished`,
  `errored`, `permission-required`, `closed`), `user-message` (a person's text, marked only when
  it shares a provider prompt with other messages or itself holds `<paseo-message` or
  `<paseo-system`), `schedule` (a schedule's firing), `change-request-update` (`source-url`; Paseo
  only). A message from outside Burrow (`burrow send --from`) is an `agent-message` from
  `external:<name>`.
- A person's prompt alone, with no marker syntax in it, goes as typed, unmarked.
- **Batches.** Several messages delivered in one turn are each marked and joined with a blank line;
  a reader takes markers from the end, each claiming the `N` units before it. Text that is not
  entirely marked messages is a person's prompt.
- **The old form** (Paseo 0.12 to 0.18, Burrow before 0.3.0), still in older transcripts:
  `<paseo-system version="1" kind="…" source-agent-id="…" message-id="…" …>\n{escaped text}\n</paseo-system>`,
  several joined by newlines; a schedule's was a bare `<paseo-system>\n{text}\n</paseo-system>`.
  Paseo 0.19.1 still reads it (`COMPAT(leadingPaseoSystemEnvelope)`), and so does the fleet
  (`crates/fleet/src/agent_messages.rs`).

The timeline rows Burrow writes for these prompts are Paseo 0.19.1's (`projectAgentMessage`): an
`agent_message` tool call (`callId` `paseo-agent-message:<message id>`, `agentMessage: {event:
"message", sender: {id, serverId?, title?}, text}`) for another agent's message; for a notice a
plain call named for its event, `agent_finished`, `agent_errored`, `agent_needs_permission` or
`agent_closed` (same `callId`, `detail: {type: "plain_text", label: <sender's title, else id>,
text, icon: "bot"}`, no `agentMessage`; before 0.3.0 Burrow wrote notices as `agent_message` calls
with the event, which the fleet still reads); a `user_message` for a person's; a `heartbeat` call
for a schedule's.

### The daemon password and origins

Paseo 0.19.1's daemon password (`server/auth.ts`, `session-admission-auth.ts`,
`local-credential.ts`, `websocket-server.ts` `verifyWsUpgrade`, `attachAuthenticatedSocket`,
`rejectHello`), served from 0.3.0 (`auth.rs`; [install.md](install.md#give-it-a-password)). Checked
by `burrow-daemon/tests/password.rs` with a bare WebSocket, crusteo's `paseo-client` and
Burrow's own CLI client, and by `reef/tests/password.rs` with Reef in front.

- **Opt-in.** With no password every client is the owner, as before. A password comes from
  `PASEO_PASSWORD` (trimmed, as Paseo reads it; it wins) or the first line of `--password-file`
  (`BURROW_PASSWORD_FILE`), a file only its owner can read on Unix.
- **The hello.** `auth: {kind: "password", password}` is compared with the password, or
  `{kind: "localCredential", token}` with this run's local credential. No `auth` is refused
  `password_required`, a wrong one `incorrect_password`: a `hello.rejected {reason, accepts:
  ["password"]}` frame to a client that sent `auth` or the `hello_rejection` capability, then close
  4401 ("Password required" or "Incorrect password"). An `auth` of another shape fails Paseo's
  hello schema: close 4002 "Invalid hello", with or without a password. Paseo's order holds:
  protocol version, then auth, then the client id.
- **The upgrade** (`COMPAT(headerAuth)` in Paseo): `Authorization: Bearer <password>`, else a
  `paseo.bearer.<password>` subprotocol, stands for the hello's password; a wrong one is closed
  with 4401 "Incorrect password" before any hello. The subprotocol answered is Paseo's: the first
  offered without a password, the bearer one with a password, else none (Burrow answered none
  before 0.3.0, which a browser offering one refuses).
- **The local credential**: 32 random bytes, base64url (43 characters, the form Paseo's CLI
  checks), new at each start, written owner-only through a temporary file to `local-credential`
  in Burrow's state folder and, while Burrow holds Paseo's daemon lock, in Paseo's home; removed
  at stop when it is still this run's. Written only when there is a password. Paseo's CLI reads
  it when its target is the lock's address, as with Paseo's daemon; `burrow` commands read
  Burrow's own lock's first.
- **Differences.** Paseo keeps a bcrypt hash and Burrow the password's SHA-256, compared in
  constant time; so Paseo's `config.json` hash is not read, and a password set with `paseo daemon
  set-password` is given to Burrow again. Burrow serves no HTTP API beside `/ws` (and its MCP
  server on loopback, which has its tokens), so Paseo's bearer check on HTTP routes has nothing
  to guard. On Windows the password file's permissions are not checked.
- **Origins** are Paseo's (`isDaemonOriginAllowed`): none; `paseo://app` (Paseo's fixed
  origin); `http://<address>`, `http://localhost:<port>` and `http://127.0.0.1:<port>` for the
  address the upgrade came in on; `--allow-origin` values, `*` among them allowing any, or
  `https://app.paseo.sh` when none are given (Paseo's default `cors.allowedOrigins`, which a
  configured list replaces there too); else the same origin as `Host` (`http://` or `https://` the host, or
  loopback spelled two ways on one port). An `Origin: *` header, which Burrow took as any
  before 0.3.0, is refused, as Paseo refuses it.
- **Clients.** crusteo sends a host's saved password in its hello (Hosts, Add host), and shows
  a refusal as the host's state without retrying; Reef sends each host's (`hosts.json`) and adds
  it to the hello of a desktop it passes through. Both read a 4401 close as a refusal too.

### Known gaps in 0.3.0

Beyond what each section above says:

- **Sends to one agent are admitted one at a time,** in the order they came, each with its
  images written first, so none is queued or sent without them: a send with large images delays
  the next send to that agent, not sends to others.
- **Switch receipts are kept for the last 256 switches of an agent.** A retry of an older one runs
  again. After a restart, an ordinary send that reuses a switch's message id is not checked
  against the switch's receipt (Paseo keys both by agent and message id).
- **An ACP agent's error before it did anything** for a prompt refuses the prompt, where Paseo
  counts it taken. [Provider switching](#provider-switching) lists the switch's own differences.
- **Finish notices across hosts.** A child on another host that reports to its caller with
  `send_agent_prompt` still gets its caller Reef's notice of that turn: there is no way for the
  report to reach the caller's subscription across hosts. Paseo's notices that a host became
  unreachable or was removed are not ported. A cancel on a target on a stock Paseo daemon is told
  as `finished`.
- **Upgrading from an internal 0.3.0 build mid-switch.** A switch saved by a build before the
  `providerSwitchHandoff` field can lose its history handoff, and a queued switch saved by one
  can refuse an identical retry (`agent_request_key_conflict`). 0.2.x has no switches, so an
  upgrade from a release is not affected.

### Crash windows

Places where Burrow killed at the wrong moment (out of memory, a power loss) can lose or repeat
work, each needing the process to stop between two writes. A clean stop (SIGTERM,
`paseo daemon stop`, a restart request) saves everything first.

- **A prompt in the CLI's channel.** A batch's rows are written once the prompt is in the
  channel to the CLI, not once the CLI has read it. Killed in between, the queue restored at the
  next start counts the prompt delivered, though the CLI never got it. Paseo has the same window
  between its provider call and its record.
- **A switch's commit** writes the agent's record on the new provider and the `provider_switch`
  row in separate saves: the record is synced, the timeline flushed. A timeline write that fails
  while the record's succeeds, or a power loss between them, leaves the record on the new
  provider with no row and no intent to recover from, so the first prompt there carries no
  history.
- **A switch's pending receipt** is saved by the writer thread, not awaited, before the prompt
  goes to the new provider; killed in between, a retry finds no record that it was sent and sends
  it again.
- **A switch's history handoff** is cleared by an agent save that is not awaited once the new
  provider takes its first turn; killed in between, the next prompt carries the history again.

## Paseo 0.21.x (followed to 0.21.6)

What of it Burrow has, from Paseo's source: the Waiting state, finish notices
([agent tools](#agent-tools-mcp)), the archive and unarchiving
([below](#projects-and-workspaces)), and these fixes: history keeps a streamed reply whole across a
notice, Codex's sleeps and all its models, Pi's turns when an extension speaks first, top-level
clients that queue, `supportsActiveTurnSteering`, and a Stop that ends a CLI which ignores it.
From 0.21.6: Codex's web search hits (#12246), Claude's import previews without background-task
notices (#13425), a worktree archiving left behind counted toward its repository in project
suggestions (#13330), and a saved label colour Burrow does not know read as violet (#13573).
0.21.6's protocol changed only for plugins, which Burrow does not have.

How it was checked: read from Paseo's source at `v0.21.6`, cited by file and line, and covered by
`burrow-daemon` and `reef` tests. Paseo's 0.21 app was used against Burrow by hand, but not walked
through the table [above](#paseos-app-against-burrow), and crusteo's clients were last run against
a real Paseo daemon at 0.20.3 ([below](#crusteos-clients-against-a-real-0203)).

Differences:
- **A forced Stop** is every provider's, not only Codex's: 10 seconds after a Stop, or at once on
  another 2 seconds later, the CLI is ended with its turn.
- **Between a turn and the queued prompt that follows it** the agent is shown idle for a moment.
  Paseo hides that since 0.21.4.
- **Not served:** the background-work panel (`agent.background_work.*`) and undoing an archive.
- **Nothing to port:** Claude's system prompt on resume (#13170, Burrow never asks for a new one),
  Claude's tools in-process (#13427, Burrow passes them in a file every version reads), replayed
  Claude subagents (#12802, Burrow has no provider subagents), and a keyed create cut off by a
  restart (#13262, Burrow keeps no journal of them). From 0.21.6: Codex steers shown twice
  (#13571, Burrow records a prompt itself and drops Codex's echo of it) and Pi's import titles
  (#13577, Burrow has no Pi import).
- **Importing Paseo's state** still leaves out a label whose colour it does not know, where Paseo
  0.21.6 keeps it as violet.

## Paseo 0.20.x (checked against 0.20.3)

Read from `git diff v0.19.1 v0.20.3` of Paseo's `packages/protocol` and the server's auth and
WebSocket code, then crusteo's clients were run against a real 0.20.3 ([below](#crusteos-clients-against-a-real-0203)).
Steps 2 and 3 below, Paseo's clients against Burrow, have not been run. Nothing breaks in either
direction: `WS_PROTOCOL_VERSION` is still 1, and every protocol change is additive.

- **Login is unchanged.** A hello still carries `auth: {kind: "password"}` or
  `{kind: "localCredential"}`, or the upgrade carries a bearer token.
- **Rejections.** 0.20 has an open `hello.rejected` form, but sends it only to clients that list
  `evolvable_hello_rejection`. crusteo lists only `hello_rejection`, so it gets the old frame.
- **New closes.** Too many password checks at once close with 1013, and crusteo redials. A
  password changed while connected closes password sessions with 4401, and crusteo shows it as
  refused.
- **Flags Burrow does not advertise:** `discoveryQuery` (so a 0.20 app does not send
  `fetch_workspace_request` and finds workspaces the old way), `frameCodecs` (no compressed
  frames), and `daemonPasswordManagement` (the app's set-password UI is hidden, and the client
  says to update the host).
- **`paseo daemon set-password` against Burrow** still writes a bcrypt hash into Paseo's
  `config.json`, which Burrow does not read. Burrow refuses to start while that hash is there and
  it has no password of its own (unless run with `--no-paseo-lock`).

### crusteo's clients against a real 0.20.3

Run on 2026-12-10, against a host running Paseo 0.20.3 and reached as Reef reaches it, through
ssh. The `burrow` CLI (built on the same client code as Reef and the app) did all of this, and
Reef was connected to the same host throughout:

- `status`, `ls -a`, `inspect`, `rename` and `label`, and labels given at create.
- A create with a first prompt, and a follow-up send, each answered.
- A send with `--queue` while a turn runs: it waits behind the turn, does not interrupt it, and
  runs when the turn ends.
- `stop` mid-turn: the turn ends and never replies.
- Reef's Find finds what the agent said; `archive` takes it out of `ls`.

Two things it found, both fixed in 0.3.0:

- **Request ids repeated across runs.** Paseo keys a create on its `requestId` when there is no
  `idempotencyKey`, and keeps the key across restarts. The CLI counted its ids from 1 in every
  process, so a second `burrow run` got `agent_request_key_conflict` (or, with the same prompt,
  the first run's agent back). The app's and Reef's ids (a pid and a counter) could repeat the
  same way. Every client now sends random ids. Burrow only echoes the key, so this never showed
  against Burrow.
- **`burrow status` called Paseo "Burrow".** A daemon without Burrow's own
  `burrowFleetRouting` feature is now named Paseo.

## Checking a new Paseo release

1. Read the diff of `packages/protocol/src/messages.ts` and of the `features` that
   `websocket-server.ts` advertises, and search `packages/client` and `packages/app` for new
   `features?.` gates and "Update the host" messages.
2. Run `scripts/paseo-cli-compat.sh` with the new CLI.
3. Serve the new web build against a throwaway Burrow and walk through the table above.
4. Update this page: the tables above, and the sections below where behaviour changed.

## Which version's behaviour it follows

Where versions differ, Burrow follows the newest, unless the change would break an older
client.

| Behaviour | 0.11 | 0.12 | Burrow |
|---|---|---|---|
| A create whose first prompt fails | The create fails | The agent is created; the failure shows on its timeline | 0.12 |
| An `allow` answer to a question with no usable answers | Accepted | Refused (`question_answer_required`); the question stays pending | 0.12 |
| `internal: true` on create | Accepted | Refused | 0.12 (no client sends it) |
| `background` on create together with `workspaceId` | Accepted | Refused | 0.12 |
| Claude's `--version` probe | Any output | Only `x.y.z (Claude Code)` | 0.12 |
| Background workspaces (`features.backgroundWorkspaces`) | Absent | Present | 0.12 ([below](#background-workspaces)) |
| Agent-message provenance (`features.agentMessageProvenance`) | Absent | Present | 0.12, marked as 0.19 marks it: the prompt reaches the provider with a `<paseo-message kind="agent-message" …/>` marker after it ([below](#agent-message-markers)) and is recorded as an `agent_message` call from the sender |

## What changed from 0.11.2 to 0.12.0

These are read from `git diff v0.11.2 v0.12.0` of Paseo's `packages/protocol` and
`packages/server`.

- **Protocol.** `WS_PROTOCOL_VERSION` is still 1, and no message type was added or removed. The
  additions:
  - `tool_call.agentMessage`, for agent-to-agent messages, shown as a synthetic `agent_message`
    tool call;
  - `snapshot.internal`;
  - `includeBackground` on directory reads (a sequenced read with it uses the generation
    `<generation>:background`);
  - `sourceAgentId` on sends;
  - `background` on creates and workspace descriptors;
  - usage-report `lastSuccessful`;
  - the feature flags `backgroundWorkspaces` and `agentMessageProvenance` (and
    `hopliteProvider`, from 0.11.4).
- **Agent path.** The two rows marked 0.12 in the table above. Timeline storage, turn-id rules
  and coalescing did not change. On the Claude side, settings changes no longer restart an
  active turn, and the context meter reads `modelUsage[activeModel]`.
- **0.11.4 over 0.11.2.** Only the Hoplite provider, opt-in through configuration, and an
  ACP catalog change. The Agent SDK stays at 0.3.246, and the agent path does not change.

## Background workspaces

Paseo 0.12 can make a workspace a background one (`background` on `workspace.create.request`, or
on `agent.create.request` when it makes a new workspace). A 0.12 daemon then leaves that
workspace, and every agent in it, out of `fetch_workspaces_request`, `fetch_agents_request`,
directory sync, `emptyProjects` and the `workspace_update` and `agent_update` pushes, unless the
client sends `includeBackground: true`. The flag goes at the top level of the request or in
`filter`; a sequenced read refuses any `filter`, so it must be at the top level there. A read or
subscription that includes background workspaces is sequenced in the generation
`<generation>:background`, so a cursor from a read without them restarts as a snapshot.
Descriptors carry `background`, and `server_info.features.backgroundWorkspaces` says the daemon
does all this.

What Crusteo and `reef` send:
- **To a daemon that advertises `backgroundWorkspaces`** (Paseo 0.12, and Burrow): every
  workspace and agent read, first pages, later pages and sequenced reads alike, carries a top-level
  `includeBackground: true`, which also reaches the subscription it opens. They therefore hold
  every background workspace and agent, and filter them on the client by the descriptor's
  `background`, so hiding or showing them needs no new request.
- **To Paseo 0.10 and 0.11:** nothing new. Their directory request schemas are plain zod objects,
  which drop unknown keys (the one `.strict()` object in `messages.ts`, a skills selection, is
  not in these reads), so the flag would be harmless, but those daemons have no background
  workspaces to hide and are not sent it.

Burrow follows 0.12, read from its `session.ts`, `agent/directory.ts`,
`directory-sync/index.ts`, `workspace-directory.ts` and `workspace-provisioning-service.ts`:
- **Advertised:** `backgroundWorkspaces`.
- **Making one:** `workspace.create.request` with `background: true` makes a new background
  workspace, for a folder or a new worktree ([below](#projects-and-workspaces)). Without
  `background`, a workspace made with `callerAgentId` is background when the caller's workspace
  is. `agent.create.request` with `background: true` and no `workspaceId` always makes a new
  background workspace for the agent's `cwd`. A plain create's lookup by directory skips
  background workspaces, as Paseo's does.
- **Refused, as in 0.12:** `background` together with `workspaceId` on `agent.create.request`, or
  together with `callerAgentId` when no worktree is made; `internal: true` on
  `workspace.create.request`; `background` on its initial `agent`.
- **Saved:** `background` is kept on the workspace record in `workspaces.json` (left out when
  false) and comes back after a restart. `burrow import-paseo` carries it over from Paseo's registry.
- **Reads and pushes:** without `includeBackground` (top level or `filter`), workspace and agent
  reads leave background workspaces and their agents out, and a project with only background
  workspaces is in `emptyProjects`. With it, sequenced reads and the subscription's pushes use
  `<generation>:background`. Each subscription remembers which it asked for: an agent in a
  background workspace never reaches one that did not ask, and a background workspace's
  `workspace_update` neither.
- **Descriptors** always carry `background`, `false` or `true`, as Paseo's do.

Differences:
- `workspace_update` removals go to every workspace subscription, background or not; a client
  ignores the id of a workspace it never saw.

## Projects and workspaces

Adding projects and making workspaces, git worktrees included, follows Paseo 0.12.0's
`session.ts` handlers and the services behind them: `workspace-provisioning-service.ts`,
`worktree-session.ts`, `paseo-worktree-service.ts`, `worktree-core.ts`,
`resolve-worktree-creation-intent.ts`, `utils/worktree.ts`, `utils/worktree-metadata.ts`,
`utils/directory-suggestions.ts`, `project-key.ts` and `workspace-archive-service.ts`. It was
read from those sources and tested against real scratch repositories
(`burrow-daemon/tests/workspaces.rs`); no Paseo daemon was run for comparison.

Advertised: `projectAdd`, `stableProjectIdentity` (Paseo's app adds projects only with both),
`projectCreateDirectory`, `projectRemove` and `workspaceMultiplicity`.

| Request | Reply | What it does |
|---|---|---|
| `project.add.request {cwd}` | `project.add.response {project, error, errorCode?}` | Registers a folder, git or not, and makes no workspace |
| `project.create_directory.request {parentPath, name}` | `.response {directoryPath, project, error, errorCode}` | Makes a folder and registers it |
| `open_project_request {cwd}` | `open_project_response {workspace, error, errorCode?}` | The folder's own workspace, made with its project if missing |
| `directory_suggestions_request` | `directory_suggestions_response {directories, entries, error}` | The folder picker's search |
| `workspace.create.request` | `workspace.create.response {workspace, agent?, creation, error, errorCode?, setupTerminalId}` | A new workspace for a folder or a new worktree, with an initial agent if asked |
| `agent.create.request`, `create_agent_request` with `git`, `worktree` or `worktreeName` | as without them | An agent in a new worktree, or on a branch made or switched to in place |
| `branch_suggestions_request {cwd, query?, limit?}` | `.response {branches, branchDetails, error}` | The starting branches |
| `validate_branch_request {cwd, branchName}` | `.response {exists, resolvedRef, isRemote, error}` | Whether a branch exists here or on `origin` |
| `paseo_worktree_list_request {cwd? \| repoRoot?}` | `.response {worktrees, error}` | Burrow's worktrees of a repository |
| `workspace_setup_status_request {workspaceId}` | `.response {workspaceId, snapshot}` | The last setup snapshot |
| `workspace.title.set.request {workspaceId, title}` | `.response {workspaceId, accepted, title, error}` | Renames a workspace; a null or blank title goes back to the name it had |
| `archive_workspace_request {workspaceId}` | `.response {workspaceId, archivedAt, error}` | Archives a workspace and removes its worktree |
| `workspace.archive.list.request {limit, query?, workspaceId?, includeBackground?, before?}` | `.response {workspaces, hasMore}` | Archived workspaces, the latest first |
| `workspace.recovery.inspect.request {workspaceId}` | `.response {state}` | What unarchiving a workspace takes, or why it cannot be done |
| `workspace.recovery.restore.request {workspaceId}` | `.response {workspaceId, accepted, error}` | Unarchives a workspace |
| `project.remove.request {projectId}` | `.response {projectId, accepted, removedWorkspaceIds, error}` | Archives the project's open workspaces, then forgets the project |

**Projects.**
- A project's root is the folder as given, `~` expanded and resolved; it is not moved to the git
  top level. Its kind is `git` or `non_git`, its name the folder's.
- A folder that is already a project answers with it, its kind and key brought up to date. The
  push is `project.update` to event subscribers. Neither Paseo nor Burrow runs `git init`.
- A missing folder answers `Directory not found: <path>` with `errorCode: "directory_not_found"`.
  `project.create_directory` refuses with Paseo's codes and messages: `invalid_name`,
  `parent_directory_not_found`, `directory_exists`, `permission_denied`, `filesystem_error`. A
  folder made but not registered is removed again.
- **Keys** are Paseo's `deriveProjectKey`: `remote:<host>[:<port>]/<path>` for a checkout whose
  `origin` parses (the path lowercased on GitHub), with `#subdir:<path>` for a project inside a
  checkout; else `host:<serverId>:<real path>`. Clients merge projects by this key across hosts.
  New projects get it, and a project Burrow made before gets it the next time it is used to
  place a workspace or is added again. Agents placed by their directory use the same rule.

**`workspace.create.request`** never reuses a workspace.
- **`directory` source** (`path`, `projectId?`): a missing folder fails with `directory_not_found`.
  With `projectId` the workspace joins that project (`Unknown project: <id>` otherwise), else
  the project rooted at the folder, made if missing. A git checkout's workspace is
  `local_checkout`, or `worktree` when it is a linked worktree, and is named after its branch.
- **`worktree` source** (`cwd` or `projectId`, `action`, `refName`, `baseBranch`, `branchName`,
  `worktreeSlug`): neither `cwd` nor `projectId` fails with `source_required`. The worktree is
  cut from the checkout `cwd` is in (from its main checkout when `cwd` is in one of Burrow's
  own worktrees):
  - `action: "checkout"` checks out `refName`, fetching it from `origin` when only `origin` has
    it (`Unknown branch: <name>` otherwise). A branch already checked out elsewhere gets a new
    branch off it, `<name>-1`. Without `refName`: `action "checkout" requires refName or
    checkoutSource`.
  - Otherwise (`branch-off`, the default) a new branch is made off `refName`, else `baseBranch`,
    else the default branch (`origin/HEAD`, else `main`, else `master`). The base resolves as
    `refs/heads/<name>`, then `refs/remotes/origin/<name>`, then as given; a remote-tracking
    base is fetched first, for at most 15 s. The branch is `branchName`, else the slug. A slug
    not given is `slugify(branchName)`, else a random two-word name (`brisk-otter`; Paseo's
    words differ). A branch name that is taken gives a new branch named after the slug, off the
    taken one, as in Paseo. Names that clash with another branch's path get `-N`.
  - The workspace's directory is the same folder inside the new worktree as `cwd` is inside its
    checkout. Its project is `projectId`'s, else that of a workspace at `cwd` or at the
    repository, else the repository's own.
  - The workspace is `worktree`, named after its branch, with `worktreeSlug` (the worktree's folder
    name), `gitRuntime.isPaseoOwnedWorktree: true`, and `baseBranch` (the exact base ref, such as
    `refs/heads/main`) saved on its record.
  - A worktree whose workspace could not be made is removed again.
- **`title`** names the workspace; without it, the first line of the initial agent's prompt (or of
  `firstAgentContext.prompt`), cut at 60 characters.
- **`agent`** (`WorkspaceInitialAgentSchema`) is made in the new workspace once it is ready. Its
  `config.cwd` must be inside the source (`Agent directory must be inside the workspace source`
  otherwise); it then works in the workspace's directory, as Paseo 0.12 places agents made for a
  workspace. Its `agentId` is kept when given. A failed agent leaves the workspace.
- **`workspaceId`** is used as the new workspace's id when given; one that exists fails with
  `workspace_id_conflict`.
- **`creation`** goes through Paseo's phases, each bumping `revision`: `accepted` (0),
  `workspace_ready`, then with an agent `agent_ready` and `prompt_started` (when its first prompt
  went out), then `completed`. A failure is `phase: "failed"` with `failedStage` (`workspace` or
  `agent`) and `outcomeUnknown` (false only for `directory_not_found` and `source_required`, as in
  Paseo), and the reply's `error`, `errorCode` and, after `workspace_ready`, `workspace`. With
  `subscribe: true` each phase is also pushed to the requesting socket as `workspace.create.update`.
- **Pushes:** `workspace_update` and `project.update` as the records change, and
  `workspace_setup_progress` (event subscription) for a worktree's setup.
- **`idempotencyKey`:** a retry with the same request gets the same reply, with its own
  `requestId`; a different request under the same key gets `workspace_request_key_conflict`.

**Where worktrees go**, as in Paseo with Burrow's home in place of `~/.paseo`:
`<home>/worktrees/<project hash>/<slug>`, or `--worktrees-root` (`BURROW_WORKTREES_ROOT`) in
place of `<home>/worktrees`. The hash is Paseo's: eight base-36 digits of a SHA-256 of the main
checkout's real path. A taken folder gets `-1`, `-2`, ... Each worktree gets Paseo's metadata
file, `<its git dir>/paseo/worktree.json` (`baseRefName`, `baseRef`,
`changeRequestLookupTarget`), and the source's `paseo.json` when git did not bring one.

**Setup scripts.** `paseo.json`'s `worktree.setup` (a command or a list) runs in the new
workspace's directory once it is made, through `bash -c` (PowerShell on Windows), with Paseo's
variables `PASEO_SOURCE_CHECKOUT_PATH`, `PASEO_ROOT_PATH`, `PASEO_WORKTREE_PATH`,
`PASEO_BRANCH_NAME` and `PASEO_WORKTREE_PORT` (a free port, kept in the metadata file). The first
command that fails stops the rest.
- For `workspace.create` and `agent.create`'s `worktree` target, progress goes to
  `workspace_setup_progress` subscribers as `{workspaceId, status, detail, error}`: `running`, then
  `completed` or `failed`, with Paseo's `worktree_setup` detail and log
  (`==> [1/2] Running: ...`, `<== [1/2] Exit 0 in 1.20s`). The last snapshot answers
  `workspace_setup_status_request`.
- For `agent.create`'s `git` options and `worktreeName`, as in Paseo, the outcome lands on the
  agent's timeline as one `paseo_worktree_setup` tool call, also when there are no commands.

**`agent.create.request` with git options** (`normalizeAgentCreationGitOptions`):
- `git: {createWorktree, createNewBranch, newBranchName, baseBranch, worktreeSlug, refName,
  action}`, the legacy `worktreeName` (a new branch and slug of that name), or
  `worktree: {mode: "branch-off", newBranch, base?} | {mode: "checkout-branch", branch}`.
  `worktree` and `git` together are refused. Names are slugified and validated with Paseo's
  messages (`Invalid branch name: ...`, `Invalid worktree name: ...`).
- With `createWorktree`, the agent is made in a new worktree workspace, as above, titled after its
  prompt; if the agent then cannot start, the workspace is archived and its worktree removed.
- Without it, `createNewBranch` makes the branch off `baseBranch` (else the default branch) in the
  checkout itself, and `baseBranch` alone switches to it; both refuse a checkout with uncommitted
  changes (`Working directory has uncommitted changes. Commit or stash before switching
  branches.`).
- `callerAgentId` names the asking agent (`Caller agent <id> not found` otherwise): without a
  workspace the new agent joins the caller's workspace and directory, labelled
  `paseo.parent-agent-id`.

**The folder search** (`directory_suggestions_request`) is Paseo's ported, ranking included. Without
`cwd` it searches the user's home and answers absolute paths; a query names a place when it
starts with `~`, `./` or is absolute inside the home, and an empty query answers nothing. With
`cwd` it searches that folder and answers relative paths, skipping gitignored entries and
walking a few dot folders (`.github`, `.claude`, ...); an empty query lists the top level. Both
skip `node_modules`, `target`, `build` and Paseo's other output folders. 0.12's two fixes are kept:
- **No hang in `~/Library`.** On macOS a home search never walks into `~/Library`, whose
  protected folders block a read forever for a daemon that cannot ask for consent; typing a path
  inside it still lists it.
- **No memory blow-up when searches overlap.** The walk goes round-robin a level at a time and
  lists a folder only when its turn comes, so it holds at most what the 20,000-entry scan budget
  reaches (a home search also stops after 5,000 entries once it has a good match). Every listing
  and `realpath` goes through two shared slots, and searches that need the same folder share one
  pending read, so a stuck mount holds one thread, not one per keystroke.

**Archiving** (`archive_workspace_request`): the workspace's agents are archived, then the
workspace; it leaves the directory with a `workspace_update` removal (with `emptyProject` when its
project has no workspace left) and is kept, archived, in `workspaces.json`. A worktree Burrow
made is then removed, once no other workspace uses it: `paseo.json`'s `worktree.teardown` runs
first, then `git worktree remove --force`, the folder (retried), and `git worktree prune`. The
branch stays. The teardown commands share one deadline, as in Paseo: 60 seconds, or
`worktree.teardownTimeoutMs` (whole milliseconds, 1 to 2147483647). A teardown or removal that
fails or runs out of time leaves the folder and logs why; the workspace stays archived. The answer
comes after the teardown, and Paseo's 0.17 app and CLI wait for it with no limit of their own. Archiving again answers the first `archivedAt`; an unknown id answers `Workspace not
found: <id>`.

**Unarchiving** (`workspace.recovery.*`, Paseo 0.21.5's `workspace-recovery-service.ts`) puts the
workspace back in the directory, and with it the agents archived along with it (it lists them; for
one archived before 0.3.1, those of the minute before), not ones archived before or since. A
worktree that was removed is made again at the same path, on the branch (or at the commit) it had
checked out when it was archived; a commit on no branch is kept meanwhile under
`refs/burrow/archived/<workspace id>`. Refused, with Paseo's words, when the branch is checked out
elsewhere or gone, or when a folder Burrow did not make is missing. A restore waits for an archive
of the same folder to finish.

Archiving deletes only the worktree Burrow made, which its metadata file tells from one made by hand
in the same place. Anything else is left on disk, as is a worktree that git cannot read or whose
checkout changed while it was torn down. A new worktree never takes the folder of an archived
workspace.

**The archive** (`archivedAgentsFilter`, `workspaceArchiveList`, `archiveHeads`) is what Paseo
0.21's app shows in place of History: `workspace.archive.list`, `fetch_agent_history_request` with
`archivedOnly`, `excludeSubagents`, `search` and the `archived_at` sort, and two synced collections,
`workspace.archive` and `agent.archive`, of the latest 100. Searches match as Paseo's do, typos
included. The flags and `workspaceRecovery` go together: the app's archived rows offer to unarchive
whatever the host says about recovery.

**Removing a project** (`project.remove.request`) follows `handleProjectRemoveRequest`, which is
the same in Paseo 0.10.0, 0.11.0 and 0.12.0 (the request dates from 0.1.97, behind `projectRemove`):
- **Open workspaces are archived first, not refused.** Each of the project's workspaces still in the
  directory has its agents archived (a running one is stopped), then is archived itself and kept in
  `workspaces.json` with its `projectId`. Workspaces archived before stay as they are.
- **Nothing on disk changes.** Unlike `archive_workspace_request`, no worktree is removed and no
  `worktree.teardown` runs: worktrees, branches and files stay, as Paseo's app promises ("Files on
  disk will not be changed").
- **The project is forgotten** and `projects.json` saved without it. Adding the folder again makes
  a new project, with a new id.
- **Reply:** `{requestId, projectId, accepted: true, removedWorkspaceIds, error: null}`, the ids of
  the workspaces it archived. An unknown id is accepted too, with nothing removed, as in Paseo; a
  request without `projectId` does not validate (`unknown_schema`).
- **Pushes,** before the reply: `workspace_update {kind: "remove", id, removedProjectId}` for each
  workspace archived (sequenced on synced subscriptions, with no `emptyProject`); with none, one
  unsequenced removal naming the project's first archived workspace, else the project's own id, so
  clients drop an empty project; then `project.update {kind: "remove", projectId}` to event
  subscribers, when the project existed. Agent removals and workspace updates come first, as the
  agents are archived.

Differences:
- **Removing a project** does not first push the workspaces with `archivingAt`, and Paseo's failure
  path (`accepted: false` with an `activity_log` error) cannot happen, since Burrow's writes do
  not fail the request. "First archived workspace" is the lowest id, where Paseo takes its
  registry's first.
- **Change requests are not checked out.** `checkoutSource`, `githubPrNumber` and
  `worktree: {mode: "checkout-pr"}` are refused with "Checking out a change request needs a forge,
  which this daemon does not offer", and `forge.search.request` and `github_search_request` are
  not served. Paseo resolves a pull or merge request through its forge services: the remote's
  forge, then `gh`, `glab` or `tea` with GraphQL queries, cross-repository push remotes, auth
  states and caches, some 7,000 lines. That is more than shelling out, so it waits.
- **No first-agent naming.** Paseo asks a model for a title and branch name after the first prompt
  and renames the placeholder branch. Burrow makes no model calls: the branch keeps its
  name, and the title is the prompt's first line.
- **Setup reports less often:** when each command starts and ends, not per output chunk. On an
  agent's timeline only the final tool call is written (Paseo also streams a live running one).
  `worktree.terminals` are not started (Burrow opens terminals only when a client asks), and service scripts do not
  apply.
- The first push of a workspace made with an initial agent is not marked `running` ahead of the
  agent, as Paseo's optimistic status does; the agent's own push follows at once.
- **Idempotency receipts live in memory**, so a retry after a restart makes a new workspace.
  `workspaceRequestReceipts` is therefore not advertised, and `creation.subscribe.request` is not
  served.
- **Archiving** does not first push the workspace with `archivingAt`. `paseo_worktree_archive_request`
  (archive by path or by worktree) and undoing an archive (`workspace.archive.undo`, which can stop
  one halfway) are not served; the app offers the undo only where `workspaceArchiveUndo` is set.
  Without `force`, Burrow also keeps a worktree with another one inside it, where Paseo deletes both
  if git ignores the inner one; checks for uncommitted changes before the teardown commands too, and
  runs none in a worktree it keeps; and does not count the `paseo.json` it copied in as a change. A
  worktree kept because its teardown failed is named in `directoryLeftBehind`; Paseo only logs it.
- **`archivedOnly` on `fetch_agents_request`** filters the read, but its subscription says nothing of
  agents archived later. Paseo's app reads archived agents from history and the synced collections.
- The folder search keeps no listing cache between keystrokes, and compares paths exactly, where
  Paseo folds case on Windows.
- An `agent.create.request` with a `workspaceId` keeps its own `cwd`; Paseo 0.12 moves the agent
  to the workspace's directory. Without a `workspaceId` Burrow still reuses the directory's
  workspace, where Paseo 0.12 makes a new one.
- A failed `agent.create.request` answers without a `creation` snapshot, as before.

## Differential testing

The same scenario ran through Burrow and through throwaway Paseo 0.12.0 and 0.11.4 daemons,
each with its own scratch `PASEO_HOME` on a spare loopback port. The scenario: create a Claude
agent on Haiku 4.5, a plain turn, a Bash call that needs permission, a question, an interrupted
turn, then a daemon restart and a resumed turn. The driver is `crates/burrow-daemon/examples/smoke.rs`,
which uses Crusteo's `paseo-client` and `fleet`. It logs every frame; the logs were compared
message type by message type, as JSON key paths, and as push order per turn.

What came out:
- **Paseo 0.12.0 and 0.11.4 sent identical shapes** for this scenario.
- **The conversation was the same on all three**: the same replies, the permission and the
  question answered the same way, the same interrupt.
- **After a restart, Paseo rebuilt the timeline under a new epoch**, with renumbered seqs
  (16 rows became 14), which invalidates every client's cursor. Burrow kept the epoch and
  carried on from seq 17. Both resumed the Claude session, and the model remembered the earlier
  turns.
- **Push order matched.** Differences that remain:
  - Paseo sends more `agent_update` upserts during a turn; Burrow sends fewer.
  - Burrow's `send_agent_message_response` arrives right after the user-message row; in
    Paseo, one more `agent_update` usually comes first.
- **Shapes Burrow lacked, now fixed:**
  - git placement for a workspace in a checkout (`isGit`, branch, worktree root, `gitRuntime`);
  - `thinkingOptionId` and `effectiveThinkingOptionId` sent as `null`;
  - `runtimeInfo` from creation, with `extra.runtimeModel`;
  - `persistence.metadata`;
  - `fetchedAt` as a map per provider;
  - an unrecognised tool's result wrapped as `{"output": ...}`;
  - a permission reply that follows its resolution events.
- **Left as they are, on purpose:**
  - `capabilities.supportsRewind*` and `supportsSessionListing` are not sent, because Burrow
    has neither feature.
  - `lastUsage` is present, where Paseo omitted it in this run.

## Claude Code upgrading itself

Claude Code's native installer updates it in the background (`~/.local/bin/claude` is repointed at
a new `~/.local/share/claude/versions/<v>`, and old versions are deleted), so a host's Claude is
often newer than the Burrow that runs it. Burrow follows without a release or a restart:

- **Models come from the CLI**, as Codex's and Cursor's do. At discovery (start-up, when
  `claude`'s file changes, the hourly probe, and a client's refresh) Burrow runs `claude -p
  --input-format stream-json --output-format stream-json --verbose --no-session-persistence
  --settings '{"disableAllHooks":true}'`, sends one
  `{"type":"control_request","request":{"subtype":"initialize"}}` and reads the `models` of the
  reply. No user message is sent, so no model is called and no transcript is written. The
  user's hooks do not run: the probe is not a session, and a `SessionStart` hook that records
  sessions would record one per probe that no `SessionEnd` ever closes. (`--bare` also skips
  hooks, but it skips the subscription sign-in too.) The probe is killed once it answers, after
  30 s at most.
- **Aliases are folded.** Each entry is offered under the model it resolves to
  (`resolvedModel`), once: `opus` and `fable` become `claude-opus-5-5` and `claude-fable-5-1`,
  next to the full ids the CLI lists (`claude-fable-5-2`). An entry listed under its own full id
  wins over an alias of the same model. The model the `default` alias resolves to is the default.
  Labels and descriptions are the CLI's `displayName` and `description`; thinking options come
  from `supportedEffortLevels` and `supportsThinkingOff` (with `ultracode` wherever `xhigh`
  exists, as before). The reply gives no context window: Burrow's own table has it for models it
  knows (a dated id counts as its undated name), a `[1m]` id has a million, any other model 200k.
- **The fixed manifest is the fallback** when the probe fails, times out, or an old CLI's reply
  lists no models.
- **Versions are visible.** Each Claude and Codex entry of the providers snapshot carries
  `version` (`2.1.317`) and `installKind`: `native` for a path under `claude/versions/`,
  `package` for npm, Homebrew, apt, WinGet, Nix and the like, else `unknown`. Both are Burrow's,
  not Paseo's: Paseo's apps drop unknown keys of a snapshot entry. A version change publishes
  `providers_snapshot_update` even when the models did not change.
- **Each running agent says which CLI it runs.** Its snapshot has `cli: {version,
  newerInstalled}` (Burrow's, absent without a process). `newerInstalled` is true once the host's
  Claude is newer than the process the agent started: the agent keeps running its turn on the old
  binary, and its next prompt, when it is idle, restarts it on the same session with the new one
  (`restart_superseded`). The field goes when the process is released or closed.

Whether a headless `-p` launch checks for updates itself is not stated by Claude Code's docs,
which say only that it "checks for updates on startup and periodically while running", and
`DISABLE_AUTOUPDATER` / `DISABLE_UPDATES` / `autoUpdatesChannel` are the settings that govern it.
Burrow therefore does not run `claude update` itself.

## Codex

The Codex adapter (`crates/burrow-provider-codex`) follows Paseo 0.12's
`codex-app-server-agent.ts` and its `codex/` mappers, which are unchanged at Paseo's newer HEAD. It
was verified against codex-cli 0.162.1 (see [README.md](README.md#verified-against-a-real-model))
and against Paseo's sources, not diffed against a running Paseo daemon.

What clients get, as Paseo sends it:
- **Provider entry:** id `codex`, Paseo's label, description and mode list with icons and colour
  tiers (`auto`, `auto-review`, `full-access`; `auto-review` and the default only from Codex
  0.115). Models are Codex's `model/list`, with the configured default model and effort applied,
  labels such as `GPT-6.1-Sol`, thinking options with their descriptions, `metadata`, and no
  `isSelectable`.
- **Turns:** `codex-turn-N` turn ids; `turn_canceled` with reason `interrupted`; a failed turn's
  error is Codex's message.
- **Timeline items:** streamed assistant text keyed by Codex's item id, only the missing suffix on
  completion, and Paseo's `---` rule before a turn's second message; reasoning summaries; `shell`
  calls with the shell wrapper removed; `apply_patch` calls as `edit` details with paths relative
  to the workspace; MCP calls named `server.tool`; `web_search`; plans; `todo` items from plan
  updates; compaction rows; `request_user_input` question rows; a failed row for a denied command.
- **Permissions:** `CodexBash`, `CodexFileChange` and `CodexMcpElicitation` requests of kind
  `tool`, and `request_user_input` of kind `question`, in Paseo's shapes. Answers become Codex's
  `accept`, `decline` or (with `interrupt`) `cancel`; question answers are keyed by header.
- **Agent state:** `runtimeInfo` is Codex's (resolved model, `thinkingOptionId`, `modeId`,
  `extra.collaborationMode`), which also sets `effectiveThinkingOptionId`; `lastUsage` follows
  `thread/tokenUsage/updated` during a turn, so the context meter moves while Codex works.

For this the provider interface gained, as default methods and new event variants that other
providers need not use: `Provider::foreground_turn_id`, `Provider::model_fields`,
`ProviderEvent::UsageUpdated` and `ProviderEvent::RuntimeInfo`.

Differences that remain:
- **Turn numbering.** Codex turns are numbered from 1 and continue across restarts with the
  Burrow's counter. Paseo's start at `codex-turn-0` in each process.
- **Thread start.** Paseo starts the Codex thread before `agent.create` answers; Burrow starts
  it in the background, so `thread_started` can arrive during the first turn.
- **Not offered yet:** the agent features (Speed and the Plan toggle, so no plan mode and no plan
  approvals; turns always ask for the default service tier), slash commands (`/compact`, `/goal`,
  skills, custom prompts), the "applies next turn" notices for mode and thinking changes, and
  archiving the Codex thread when an agent is archived.
- **Not mapped yet:** Codex sub-agent threads (`provider_subagent` events; their notifications are
  dropped), image items and image results of MCP calls, asynchronous questions, terminal
  interaction rows.
- **Persistence.** `persistence.metadata` has Burrow's common fields, not Paseo's Codex extras
  (`threadId`, `thinkingOptionId`, `systemPrompt`, ...).
- **Permission ids** are Burrow's `permission-<uuid>`, as for Claude; Paseo uses
  `permission-<itemId>`. The failed row of a denied command uses Paseo's form.
- **Resume** asks Codex for the thread without its turns (`excludeTurns`), since Burrow keeps
  its own timeline. Paseo reads the full thread back, which Codex now marks as deprecated.
- **Withdrawn approvals.** Codex's `serverRequest/resolved` withdraws any pending request; Paseo
  handles it only for MCP elicitations.

## Antigravity

The `antigravity` provider (`crates/burrow-provider-antigravity`) runs the user's `agy acp`, as
Paseo's bundled plugin has since 0.17.0, through the ACP client Cursor's agent runs through
(`crates/burrow-provider-acp`). Until 0.3.1 Burrow drove agy's stream-json print mode, as Paseo did
before, which could not take a message during a turn.

The daemon offers it when `agy --version` prints `x.y.z`, 1.5.31 or later (`--agy-bin`,
`--no-agy`). Paseo asks for 1.5.1.

| | Paseo 0.21.5 | Burrow |
|---|---|---|
| Provider | `antigravity`, "Antigravity", "Antigravity CLI on your host" | Same |
| Launch | `agy acp`, in its own process group | `agy --dangerously-skip-permissions acp`, the same |
| A message during a turn | Joins only while the agent has replied and waits on a background command; otherwise it is refused, and an agent's message waits for the turn's end | Joins the turn at any point. agy reads it after its current step: a running command finishes first, and so does a reply being written |
| Models | The session's, with thinking levels beside them | `agy models`: effort is part of the id (`gemini-4-neon-high`), as before, so saved agents and scripts keep their model. Read at startup, and again when a session starts while there are none (not signed in yet) |
| Model change | At once | Same |
| Modes | agy's own (`default`, `plan`, `accept-edits`, `auto`) and `full-access`, the default, in which Paseo says yes to each request | `full-access` only: skipping the requests is how the CLI was started. Any other mode is refused |
| Questions | Question cards (`elicitation`) | None: agy asks in its reply |
| Text | `assistant_message` deltas, `messageId` agy's step | Same |
| Tools | `tool_call`, with details read from agy's own tool names | The same details, under agy's name for the tool; an MCP call is named `mcp__<server>__<tool>`. An `edit` has the text replaced and its replacement, where agy's diff has the whole file twice. A subagent's own calls, which agy relays, are left out, as in Paseo |
| Agent tools (MCP) | Paseo's server, in `mcpServers` | Burrow's, the same way ([Agent tools](#agent-tools-mcp)) |
| System prompt | Appended to agy's own (`_meta.antigravity.systemPrompt`) | Same |
| Interrupt | `session/cancel`; `turn_canceled` | Same. The CLI runs on, so the next prompt does not wait for a new one |
| Resuming | `session/load` | `session/resume`, which replays nothing, then `session/load` if that fails. If both fail the prompt fails with the reason; the agent never carries on in a new, empty conversation |
| Persistence | `sessionId` is agy's id. The `plugin:{"version":1,"data":{"conversationId":"…"}}` of before 0.17.0 is still read | The `plugin:` form is still written, and both are read, so agents made before carry on and an older Burrow can open newer ones |
| An internal error, which agy tells as text in a turn that ends well | Fails the turn | Same |
| Usage | Per turn, on `turn_completed`; the context meter from `usage_update` | Same, summed over the messages that joined the turn |
| Turn ids | A UUID per turn | `foreground-turn-N`, as for Claude. Clients treat turn ids as opaque |
| `agy` not signed in | Opening the session fails, so the create fails | The agent is created and its first prompt fails with Paseo's sign-in message |

**How a steer ends a turn.** agy answers the running `session/prompt` with `end_turn` the moment
another joins it, and goes on under the new one. Burrow takes that answer as word that the message
was read into the turn, and ends the turn with the last prompt's answer. Ending it with the first
would send a finish notice for an agent still at work.

**Live test.** On agy 1.5.32 and 1.6.0 with a Gemini 4 Neon model, `agy acp` by itself: two
messages during a command, one during a long reply, one as the turn ended, one with a background
command open, and a stop just after one. Then on 1.5.32 through a throwaway Burrow: an agent made by the
build before, carrying on with its memory; an agent steering another with `send_agent_prompt`,
which skipped the rest of its commands; a stop during a command, which ended the command, and a
turn after it.

## Cursor (ACP)

Paseo has no built-in Cursor provider. Its app adds one from its ACP catalog as a custom provider:
id `cursor`, label `Cursor`, description `Cursor's coding agent`, command `cursor-agent acp`,
run through its generic ACP client (`acp-agent.ts`, `cursor-acp-agent.ts`). Burrow offers
that provider when `cursor-agent` is on PATH, with the same shapes:

- **Catalog.** At startup a throwaway session is opened (`initialize`, `session/new` in the home
  directory) and Cursor's `cursor/list_available_models` extension lists the models, each with its
  own thinking options. Modes are the session's (`agent`, `plan`, `ask` in 2026.10.01), without
  icons; there is no default mode. Burrow adds one of its own, not in Paseo: **`full-access`**,
  which starts that agent's CLI as `cursor-agent --force acp` and puts Cursor in `agent`. Cursor
  then runs commands outside its configured allowlist without a permission request, while a
  command its configuration's `deny` names is still refused, without asking (checked against
  cursor-agent 2026.11.22). It is chosen when the agent is created: it needs a CLI started for it,
  so a running session started otherwise refuses it and keeps its mode, and lists it only when it
  was started that way. Such a session shows Cursor's `agent` as `full-access`, can switch to
  `plan` or `ask` and back, and comes back in full access when its CLI restarts. It is the mode
  marked unattended, so an unattended caller's Cursor child gets it. Until the probe ends, the providers snapshot says `loading`;
  then subscribers to `providers_snapshot_update` get the new snapshot, as Paseo pushes it when a
  probe lands (in each client's own encoding, without `requestId`).
- **Agents.** Turn ids are UUIDs and permission request ids are bare UUIDs, as in Paseo. The
  snapshot's modes, current mode and `runtimeInfo` (`model`, `thinkingOptionId`, `modeId`,
  `extra.title`, `extra.updatedAt`) come from the session. Requests name `provider: "acp"` inside,
  because Paseo renames only the outer events of its generic client.
- **Timeline.** Message and thought chunks, tool calls merged from `tool_call` and
  `tool_call_update` with Paseo's detail per ACP `kind`, plans as `todo` items, and calls still
  running when a turn is canceled shown as canceled. Cursor gives chunks no message id, so each
  message gets a UUID.
- **Settings.** The configured mode, model and thinking option are applied with
  `session/set_mode`, `session/set_model` and `session/set_config_option` before the first prompt
  goes out. Selecting a model in Cursor also changes the Cursor CLI's own default model.
- **Resume.** After a restart the agent's next use starts `cursor-agent acp` again and calls
  `session/load`. Cursor replays the conversation, which Burrow does not show again: its own
  timeline already has it.

Its MCP calls (and those of OpenCode and Gemini) are named by server and tool, where Paseo names
them `other` ([above](#agent-tools-mcp)); checked with `cursor-agent` 2026.10.22.

Verified against `cursor-agent` 2026.10.01 on GPT-5 Mini through
`crates/burrow-daemon/examples/smoke.rs`: a plain turn, a shell command allowed through a
permission prompt that really wrote its file, an interrupted turn, then a daemon restart and a
resumed turn that remembered the first answer. That session is recorded, scrubbed, in
`burrow-provider-acp/tests/fixtures/real_cursor_*.jsonl`. No Paseo daemon was run for
comparison; the shapes come from Paseo's sources.

For this the provider interface gained `ProviderEvent::ModesAvailable` and
`Provider::loading`, and uses the `foreground_turn_id`, `RuntimeInfo` and `UsageUpdated` that Codex
added. A permission request may keep the id its adapter chose.

Where Burrow differs from Paseo on purpose:
- A session Cursor can no longer load is replaced by a new one, where Paseo fails to load the
  agent. A mode, model or thinking option the session refuses is logged and skipped, where Paseo
  fails the create.
- `runtimeInfo.provider` is always `cursor`. Paseo sends `acp` in the ones its `model_changed`
  events carry, and `cursor` after its next refresh.
- Tool calls replayed by `session/load` are not kept, so a later cancel never marks them canceled.

Not yet: the composer features Paseo lists for ACP agents (`auto_accept`, and Cursor's `fast`),
and slash commands (`available_commands_update`). Sessions get Burrow's `paseo` MCP server
([above](#agent-tools-mcp)), where Paseo's get none.

## OpenCode and Gemini (ACP)

Two more ACP agents, through the same client as Cursor and offered when their CLI is on PATH
(`--opencode-bin`, `--gemini-bin`; `--no-opencode`, `--no-gemini`):
- **OpenCode**, `opencode acp`: id `opencode`, label `OpenCode`, Paseo's provider id. Paseo drives
  OpenCode through `opencode serve` and its HTTP API instead, so the timeline, models and
  resume are not Paseo's; an OpenCode agent made under Paseo does not resume under Burrow.
- **Gemini**, `gemini --acp`: id `gemini`, label `Gemini`. Paseo has no Gemini provider; there it
  is a custom ACP provider with the same command.
- Models and modes come from the probe session's answer (`models`, else its `model` option),
  with no default mode. Checked with OpenCode 1.18.33 (261 models, 2 modes) and Gemini CLI
  0.64.0 (4 modes), each answering a turn that called Burrow's MCP tools.

## Deleting agents

`delete_agent_request` follows Paseo 0.12's `handleDeleteAgentRequest`, read from its sources:
- **What goes:** the agent, active or archived, by its exact id: its record and its timeline file.
  A running session is closed, as Paseo's `closeAgent` closes it, not interrupted, so no
  `turn_canceled` or attention is sent for it. The provider's own session files (Claude's
  transcript, Codex's thread) are left, as in Paseo. The workspace stays and is described again
  without the agent, even when it was the last one.
- **The reply** is `agent_deleted {agentId, requestId}`, to the requesting socket only. An id the
  Burrow does not know gets the same reply, as in Paseo; there is no error.
- **Pushes:** `agent_update {kind: "remove", agentId}` (with `generation` and `seq` on synced
  subscriptions, and a tombstone for sync reads), then `workspace_update` for its workspace.

Differences:
- Burrow pushes the removal to every agent subscription that showed the agent, on every
  socket. Paseo sends it only to the deleting session's subscriptions; other sessions get an
  upsert with the closed snapshot and see the deletion at their next directory resync.
- Paseo also pushes a removal, without `seq`, for an id it does not know; Burrow pushes
  nothing then.

## Workspace labels

The label requests follow Paseo 0.12's `workspace-labels/` service and its protocol schemas,
unchanged since 0.11.2. `server_info.features.workspaceLabels` is advertised.

| Request | Reply | What it does |
|---|---|---|
| `workspace.label.list.request` (`subscribe`, `sync`) | `.list.response {labels, sync, subscriptionId?}` | The catalog, or with a cursor only the changes since it |
| `workspace.label.assignment.set.request {workspaceId, label: {name, color}, assigned}` | `.assignment.set.response {label, workspaceLabels}` | Puts a label on a workspace or takes it off |
| `workspace.label.update.request {name, newName?, color?}` | `.update.response {label, affectedWorkspaceCount}` | Renames or recolours a label |
| `workspace.label.delete.request {name}` | `.delete.response {affectedWorkspaceCount}` | Deletes a label and takes it off every workspace |
| `workspace.label.delete.inspect.request {name}` | `.delete.inspect.response {affectedWorkspaceCount}` | How many workspaces a delete would change |

The same as Paseo:
- **Labels have no ids.** Names are matched with whitespace collapsed and without case, and are
  stored trimmed. A colour is one of Paseo's ten names (`violet`, `sky`, `emerald`, `orange`,
  `pink`, `indigo`, `teal`, `red`, `amber`, `blue`); any other does not validate
  (`unknown_schema`).
- **There is no create request.** Assigning a label the catalog lacks makes it, with the request's
  colour, at the end of the catalog. For a label the catalog has, its own name and colour win.
  Unassigning makes nothing.
- **Renames** rewrite every workspace's assignment in place; a recolour changes only the
  catalog; a delete takes the label off every workspace. Renaming onto another label's name is
  refused.
- **Refusals** are `rpc_error` with Paseo's codes and messages: `workspace_not_found`,
  `label_name_empty`, `label_not_found`, `label_name_taken`.
- **Pushes** go to every socket's label subscription, whoever made the change:
  `workspace.label.update {kind: "upsert", label, previousName?}` (`previousName` only on a
  rename) or `{kind: "remove", name}`, each with `generation` and `seq`. A workspace whose labels
  changed gets a `workspace_update`. A change that changes nothing pushes nothing.
- **Catching up:** a cursor is answered from a journal of the last 256 changes, folded as Paseo
  folds them (the last upsert per name; a rename removes the old name; a label made and removed
  within the window leaves nothing). Removals are keyed by `name`, and there is no `reason`. An
  older or foreign cursor gets the whole catalog.
- **Workspace descriptors** carry `labels` (names, in the order assigned) and leave the field out
  when there are none.
- **Persistence:** the catalog is `workspace-labels.json`, a bare `[{name, color}]` array as in
  Paseo; assignments are on the workspace records in `workspaces.json`.

Differences:
- Paseo writes the catalog and the workspace registry as one transaction, with a journal file to
  roll back. Burrow writes them as two files, the catalog first when a label is made. A crash
  between the two can leave a new label in the catalog without its assignment, or a deleted
  label still on a workspace, which shows it in the client's default colour.
- The label journal's `generation` is the directory generation the other collections share. Both
  are one UUID per process.
- A `sync` cursor without `generation` or `afterSeq` reads as no cursor. Paseo refuses it as a
  malformed request.
- Burrow cannot archive workspaces, so counts and rewrites cover only the workspaces it has.

## Prompt images

Paseo 0.10 to 0.12 sends a prompt's images to the provider and records only its text: the
`user_message` row has no images, so no client but the sender ever shows them. Burrow keeps
them, on purpose:
- Each image is written once to `<home>/attachments/<sha256>.<ext>` (a temporary directory without
  a home), and the `user_message` lists them as `images: [{path, mimeType}]`. Paseo's clients drop
  the unknown field; crusteo shows them.
- `file_explorer_request` (mode `file`) serves the files in `attachments` (these, and the
  [pictures in replies](#pictures-in-replies)) and nothing else, base64 in the JSON reply, `maxBytes`
  honoured, as Paseo serves the image files its agents save. Any other path is refused with Paseo's
  "Access outside of workspace is not allowed", and a listing with an error.
- Images that cannot be decoded, or are not of an image type, are left out of the list; the
  prompt still goes through.

## Pictures in replies

A reply that names an image file, `![a chart](/tmp/chart.png)`, shows the picture in crusteo and Skiff.
As the reply is recorded, Burrow copies the file to `<home>/attachments`, as it keeps a
prompt's images, and points the link at the copy. Unless the agent gave the picture a title, its title
is then the path the agent wrote. Each reply so keeps the picture it was written with, whatever becomes of the file.

- **Which files:** PNG, JPEG, GIF or WebP by their contents, of at most 8 MB, inside the agent's
  folder or workspace, the temporary folder, or where Antigravity, Cursor and Codex put the pictures
  they make (`~/.gemini`, `~/.cursor/projects`, `~/.codex/generated_images`). Links are followed first.
  For any other, the link stays as it was and clients show a placeholder.
- **Where it looks:** Markdown images outside code. An `<img>` tag, a web address or a `data:` URL is
  left alone.
- **While a reply streams,** an image link is sent once it is whole, not in pieces, or after two
  seconds without more of it.
- **Agents are told** that they can, in the instructions of the agent tools' MCP server. Paseo's says
  nothing there.

Not done: the images a tool returns (an MCP screenshot, say) without the reply naming a file.
Not tried: Paseo's apps, which read a reply's images with the same request.

## Open incompatibilities

- **Interrupts.** Burrow interrupts with `cancel_queued: true`, which also withdraws
  messages still queued in the CLI. It does not withdraw single messages
  (`cancel_async_message`), which Paseo does before the CLI has started a turn.
- **Provider subagents.** Claude's Task subagent frames are not mapped
  (`agent.provider_subagents.*` is unanswered).
- **Notifications** are Paseo's (`agent-attention-policy.ts`, `push/`). A client that asked for
  them (`session.events.set_subscription.request` with `notifications: true`) and whose last
  `client_heartbeat` is under three minutes old is present. When an agent needs attention, a
  present client that is visible and focused on it stops everything; otherwise the most recently
  active present client gets `shouldNotify: true`; with nobody present, every phone that
  registered a token (`register_push_token`, leased for 48 hours and renewed by that phone's
  heartbeats) gets a push through Expo's push service, as from Paseo's daemon, except for an
  error. Expo's `DeviceNotRegistered` and `InvalidCredentials` drop a token, and so does
  `push.unregister.request` (`pushTokenRevocation`). Tokens are kept in `push-tokens.json` in
  Paseo's format, and `import-paseo` brings Paseo's over. `--push-url` sends elsewhere and
  `--no-push` sends none. Terminals' attention, which Paseo also pushes, is not sent: Burrow
  does not track terminal activity.
- **Not offered yet:** ACP agents other than Cursor, OpenCode, Gemini and Antigravity, checking out
  change requests and
  forge search ([above](#projects-and-workspaces)), `list_commands` content, search in the agent
  history list (it lists every agent, unfiltered), rewind and fork, commit, branch and
  pull-request diffs, file editing, voice, connected hosts and relay pairing.
- **Antigravity:** the differences in [the table above](#antigravity): one mode, Burrow turn ids,
  and no question cards. Antigravity's child conversations show only as `sub_agent` tool calls, as
  in Paseo 0.21.5.
- **Mode name.** Claude Code 2.1.303 no longer lists `default` as a `--permission-mode` choice.
  Burrow leaves the flag out for `default`. At runtime it falls back to `manual` if the CLI
  refuses `default`; Paseo 0.12 still sends `default`, and the CLI accepted it in testing.

## pi

Burrow's pi provider follows Paseo 0.12.0's (`providers/pi/`), checked against pi 1.0.3. Paseo's
pi files did not change after 0.12.0.

**The same as Paseo:**
- The providers entry: id `pi`, label, description, no modes, `defaultModeId` null, and
  `supportsMcpServers` false.
- Models: read from a pi process (`get_available_models`) at startup. Ids are `<provider>/<id>`,
  labels and descriptions are made the same way, and the default is the model a fresh pi starts
  on. Thinking options are pi's levels the model supports, defaulting to `medium` or the next one
  up.
- The launch: `pi --mode rpc` with `--model` and `--thinking`. A resumed session starts with
  `--session` on its own model, and is then switched to the agent's model if pi still has it.
- Timeline items: text and reasoning deltas, tool calls with Paseo's details for `bash`, `read`,
  `edit`, `write`, `find`, `grep` and `ls`, compaction, provider retries as `error` items,
  extension notifications, and extension messages as synthetic tool rows.
- Questions: an extension's `select`, `confirm`, `input` or `editor` dialog becomes a
  `kind: "question"` request with one `Response` question, and the answer goes back as pi's
  `extension_ui_response`.
- Interrupts: `clear_queue`, then `abort`; the turn ends `turn_canceled` with reason
  `interrupted`. A failed run's error reads like Paseo's (`<error> (stopReason=..., model=...)`).
- `thread_started` at the start of every run.

**Different, on purpose or for now:**
- Turn ids are Burrow's `foreground-turn-N`; Paseo's pi provider uses random UUIDs.
- Usage is read with `get_session_stats` when a run ends and sent on `turn_completed`, which also
  sets `lastUsage`. Paseo sends `turn_completed` without usage, sets `lastUsage` from a separate
  update, and also polls every 3 s during a turn.
- `user_message` rows are Burrow's, with the client's message id. Paseo takes them from its
  own pi extension, with pi's entry id as `messageId`.
- `persistence.nativeHandle` is pi's session id; Paseo's is the session file. pi 1.0 resumes from
  either.
- Paseo loads an extension of its own into pi (system prompt, MCP servers, user entry capture,
  rewind). Burrow's only registers the session's MCP servers ([above](#agent-tools-mcp)): the
  system prompt goes in with `--append-system-prompt`, and it has no rewind to offer.
- Paseo's adapters for third-party pi extensions are not ported: `pi-ask-user`'s combined
  question with a comment, the subagent extensions (`provider_subagent` events), the todo and
  goal extensions, and `pi-mcp-adapter`'s tool names. Their dialogs still come through as plain
  questions.
- Model entries have no `metadata` (`provider`, `modelId`), and thinking options no
  `description`: the provider interface has no field for them.
- `/compact` and `/autocompact` go to pi as typed instead of through Paseo's out-of-band handling,
  and `list_commands` content, pi session listing and import are not offered.
- The model list is read once, when the daemon starts.

**Smoke test.** pi 1.0.3 on `google/gemini-2.5-flash-lite` with thinking off, through Burrow
and `examples/smoke.rs` (`pi` phase, then `resume` twice):
- a plain answer;
- a bash call that wrote its file, shown as a completed `shell` tool call;
- a turn interrupted after its first text, ended `turn_canceled`;
- after each of two daemon restarts the agent came back `closed`, its next turn resumed the pi
  session (same epoch, seqs carried on), and the model named the file it had written before the
  first restart.

The first run's pi frames, scrubbed, are the `real_gemini_session.jsonl` replay fixture. No
Paseo daemon ran for this one, so there is no differential log yet.
