# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Agents can show you pictures.** A reply from an agent on a Burrow that names an image file, such as
  a chart or a screenshot, shows the picture in crusteo and Skiff. Burrow keeps a copy, so it is still
  there when the file is overwritten or deleted, and tells agents they can do this.
- **Burrow serves `wss://`**, beside `ws://` on the same port: TLS 1.3, always with a post-quantum key
  exchange (ML-KEM-1024 with P-384). It makes its own certificate, and `burrow pin` prints the pin
  that goes in its address, `wss://<host>:<port>?pin=…`, in crusteo, Reef and `burrow --host`.
  `--require-tls` refuses `ws://` from other machines. See
  [Encrypt it](docs/burrow/install.md#encrypt-it).
- **Reef takes encrypted connections from the desktop app** the same way: `reef --pin` prints its pin,
  and `reef.json` takes `https://<reef>:<port>?pin=…`. Reef has `--require-tls` too. A Reef behind an
  HTTPS proxy works for the desktop app as well. Phones still need such a proxy for HTTPS. See
  [Encrypt the desktop app](docs/reef/install.md#encrypt-the-desktop-app).
- **Click a workspace's name in an agent's details to rename it**, as an agent's title already does.
- **Burrow renames workspaces** for crusteo, the Paseo app and `paseo workspace rename`. It refused
  before.

### Fixed

- On macOS, typing a space in a label field no longer closes it.

### Security

- rustls, rustls-webpki and webpki-roots are updated past their advisories of October 2026
  (RUSTSEC-2026-0346 to 0349, 0381 and 0382).

### Changed

- `reef --demo` files each workspace's agents in one lane, so the Board's cards name a lane that
  fits the workspace; one workspace spans two lanes and one has no t1.

## [0.3.3] - 2026-12-18

0.3.3 names each Board card's lane and filters the Board by t1, and makes terminals easier to
start and to find: a New terminal dialog, a Terminal choice in Lanes' Tool filter, and terminals
listed under an open card.

### Added

- **Lanes' Tool filter has Terminal.** Chosen, it shows the workspaces that have terminals, with
  or without the agents of the other tools chosen beside it; with only agents' tools chosen,
  terminals stay out of the way.
- **New terminal has a dialog: New agent's, switched to Terminal.** An Agent | Terminal switch tops
  the dialog; a terminal needs only where it opens, in a workspace or a new one. Every way to start
  one opens it there, as New agent does: the app menu, Ctrl/Cmd+Shift+T, the Paseo view's +, and a
  lane's workspace menu. In Lanes, Ctrl/Cmd+T and Ctrl/Cmd+Shift+T start in the lane and workspace
  in use, not the Paseo view's, and what is made opens in that lane.
- **A Board card names its lane, as Lanes does, and the Board filters by t1.** A card shows the
  lane of its agent that most needs you, in that lane's colour, with "+N" when its agents are in
  other lanes too; the toolbar's t1 picker keeps the cards with an agent in any t1 chosen, or with
  none. The Board said what state a workspace was in but not what it was for, so finding the
  work of one area meant switching to Lanes.

### Fixed

- **A workspace's terminals show in Lanes while one of its cards is open.** Under an open card a
  lane listed only its other cards, so a terminal whose workspace's agents were all open could not
  be found. They now follow the open card, its own workspace's first.
- **Skiff's notifications appear under its bars, not over them.** They covered the top bar, and
  the filters when open; they now sit at the top of the view below.
- **An open Skiff sheet no longer flickers as its agent works.** An agent's details were built anew
  whenever anything in them changed, such as its context or how long it had worked, every few
  seconds for a running one; the sheet now changes only what differs.

## [0.3.2] - 2026-12-17

0.3.2 follows Paseo 0.21.6, and puts a workspace's labels in an agent's details, to see and edit,
in crusteo and Skiff.

### Changed

- **An agent's details show its workspace's labels, and edit them, in crusteo and Skiff.** They have
  their own row under its workspace, with a button that opens their editor; crusteo's Labels row
  further down is the agent's own. They were mixed into that row, marked "(workspace)", changing
  them meant finding the workspace's box in Lanes, and Skiff did not show them at all. Reef takes
  the change as a new action, `set_workspace_labels`.

### Fixed

- **A phone cannot act on an agent an extension keeps off its screen.** Reef checked that the
  agent existed, not that the phone was shown it, so one whose id a phone knew from before could
  still be renamed, archived or stopped from it.

From Paseo 0.21.6:

- **Codex's web searches show what they found.** Burrow passed on only the query; the pages Codex
  found now come with it, each linked once.
- **A background task's notice is no longer an imported Claude session's name.** Claude writes
  the notice as a user line, so the import sheet could show it as the session's title or prompt.
- **A worktree that archiving left behind is no longer suggested as a project.** Its sessions
  count toward the repository it came from, and any other such folder among the worktrees is left
  out.
- **Burrow starts when a saved label has a colour it does not know.** It reads as violet; one such
  label used to keep Burrow from starting.

## [0.3.1] - 2026-12-17

0.3.1 follows Paseo 0.21.5: the Waiting state, Paseo 0.21's archive lists, and its fixes to finish
notices and providers, together with tighter handling of passwords, files and secrets. Highlights:

- **Drop images into a message**, in the desktop app and Skiff, or paste copied image files.
- **Waiting:** an agent between turns that still waits on a background command, or on another
  agent, shows as Waiting instead of done.
- **Antigravity agents take a message mid-turn**, and the button says Interrupt for agents that
  can't.
- **Paseo 0.21's archive works with Burrow**, and an archived workspace can be unarchived.
- **Safer by default:** Burrow's password stays out of agents' terminals and scripts, conversations
  on disk are readable only by their owner, and Reef scrubs more secrets from what it records.

### Added

- **A Waiting state, as Paseo 0.21 has it.** An agent between turns that still waits on a background
  command, or on another agent it asked to hear from, now shows as Waiting in crusteo, Skiff and
  `burrow ls` instead of done or ready to review. Burrow counts what each agent waits on and sends
  it as Paseo does; a client that does not know the state is told "running", as Paseo tells it.
- **Burrow knows what Claude runs in the background.** A command or monitor Claude left running now
  keeps its CLI alive while the agent is idle (an idle release used to stop both), shows the agent
  as Waiting, and makes a finish notice to another agent say there is more to come.
- **Paseo's archive works with Burrow.** Paseo 0.21's app replaced its History page with lists of
  archived workspaces and agents, which a Burrow host left empty. They now fill, search and stay up
  to date, and **an archived workspace can be unarchived**, with the agents archived along with it.
  A worktree that archiving removed is made again on the branch it was last on; changes that were
  never committed are gone, as they were when it was archived.
- **Manage Reef's hosts from the desktop Hosts pane.** Reef now accepts `POST /api/hosts` (`add`,
  `update`, `remove`) with the same device-token and `Origin` checks as `/api/labels` and
  `/api/settings`, and supports a `disabled` flag in `hosts.json` so a host can be paused without
  losing its address or password. In reef mode, the Hosts pane shows each host's upstream address
  and lets you add, edit, pause/enable, or remove Reef's hosts directly, with actions grouped into
  two rows so host details stay readable.
- **An extension can keep hosts and agents off the screen.** A crusteo or Reef built with an
  extension of its own can give a filter by name. What it covers leaves every view, Find, History
  and notification in crusteo and Skiff, with the agents it started; the agents carry on, and
  archiving a workspace or restarting a host still counts them. Reef can also be run as a library
  with an extension that answers at `/api/extensions/<name>`, and an extension can put switches of
  its own in Settings.
- **Drop images into a message.** Image files dropped anywhere on a conversation, or on New Agent in
  crusteo, are attached as pasted ones are; Skiff takes them in a desktop browser too. Pasting image
  files copied in Explorer or Finder now attaches them in crusteo, where it pasted their paths.

### Changed

- **Antigravity agents take a message mid-turn.** A message sent to one while it worked waited for
  its turn to end, and steering it stopped the turn. It now joins the turn, as it does for Claude
  and Codex: agy finishes the step it is on, reads it and carries on. Burrow runs `agy acp` for this,
  as Paseo does, instead of agy's print mode. It **needs agy 1.5.31 or later**; existing agents
  carry on with their conversations. Stopping an Antigravity agent no longer restarts its CLI, its
  thinking and context use show, and Burrow removes the plugin it kept in `~/.gemini`.
- **"Interrupt" where a message would stop the turn.** For an agent that can't take a message
  mid-turn (Cursor, OpenCode, Gemini), "Send now" in crusteo and "Steer" in Skiff stop its turn and
  start another. The button now says so, as does crusteo's hint beside the composer.
- **Messages between agents name the other agent wherever it is.** crusteo and Skiff looked only on
  the conversation's own host and only for a full id, so a message to an agent on another host, or
  one sent by a short id or a name, showed eight characters of the id. They now find the agent as
  Reef does when it delivers the message, and the name opens it. One that was archived since is
  named from Reef's search index (`GET /api/agents/<id>`).
- **Skiff's details are short boxes that scroll down, not sideways.** Opening a tool call, a thought
  or a message between agents in Skiff shows its text wrapped in a box about six lines tall that
  scrolls by itself and keeps its place while the conversation updates. Text in it can be selected;
  a tap elsewhere in the conversation, or on another row, closes it, and typing a reply doesn't.
- **Gemini's gauge shows its own weekly limit.** It showed whichever limit was being spent fastest,
  so a little use of the Claude and GPT models Antigravity also offers, which have a small limit of
  their own, turned the needle red while Gemini's week was on pace. Every limit is still in the
  table. A usage feed that sends its own pace still chooses its own headline.
- **The "use" badge only appears when the account's headline slack is above +5.** Local
  `use_before_reset` now checks that the constraining window has a known pace with unrounded slack
  above +5 before offering an expiring window, so an account running behind on its weekly limit no
  longer shows "use" beside a negative headline number; a served `use_before` from a usage feed is
  still taken as sent.
- **Usage gauges draw the usage feed's own pace when it sends one.** When a usage feed includes
  `pace` on a pool and its windows, crusteo's title bar and Reef's `usage` view use the feed's
  binding window, severity, slack, dial angle, per-window table pace and `use_before` decision
  while the reading is fresh, and fall back to local pace math when `pace` is absent, malformed,
  stale, retained, or after merge/dedupe changes a pool's windows.
- **Find and History rank matching agent names first.** Typing a literal query in Find (`Cmd/Ctrl+F`)
  now puts matching agent names (including agents in collapsed lanes) above labels, hosts,
  workspaces and body-text matches, and splits multi-word queries across name and host the way
  History's grep does. Docked History (`Ctrl+H`) and Paseo's History screen lift agent-name matches
  above reply/workspace/host matches while preserving the active sort within each tier; `?` Ask
  queries are unchanged.

### Fixed

- **Archiving a workspace no longer throws away uncommitted work.** Burrow removed the worktree
  whatever was in it, so an agent or a script that archived a workspace could delete changes nobody
  had been asked about. As Paseo does since 0.19, it now keeps a worktree that has uncommitted
  changes or new files, says where it is and why, and removes it only when the request says
  `force`; a worktree with another one inside it is kept too. The `archive_workspace` tool agents
  have takes `force` as well. crusteo forces only what its confirmation listed, and says so when a
  worktree was kept.
- **A new terminal keeps the name it was made with.** Burrow called every one "Terminal 1", "Terminal
  2" and so on, so `paseo terminal create --name build` made one that `paseo terminal capture build`
  could not find.
- **Reef's record of a turn says what began it.** A turn another agent's message or notice began was
  recorded with no prompt, and marked as begun before Reef was reading, so most turns in a fleet
  of agents that talk to each other had none. `turn_finished` records now have the message as their
  `prompt`, and a new `prompt_from` says whose words it is.
- **A second Burrow on the same state is refused.** Running `burrow` with no command while it was
  already running, on another port, started a second one that sent agents their waiting messages
  again and mixed its own entries into their conversations, which then lost their end at the next
  restart. It now stops at once and says which Burrow has it.
- **Reef no longer skips an agent whose history lost its end.** After Burrow set aside the damaged end
  of a conversation, Reef recorded nothing more of it until it had grown past where it was. Burrow
  now marks such a history as a new one, and Reef notices one that got shorter.
- **Archiving a workspace only deletes the worktree Burrow made.** If you had replaced its folder with
  something else, archiving deleted that instead. Commits made on no branch, or while the workspace
  was being archived, are kept too.
- **Claude reads a steer while its command runs.** A steer into a Claude agent joined the turn at
  once, but Claude read it only when the command it was running ended, minutes later for a build.
  Burrow now has Claude Code move that command to the background, as Ctrl+B does in its terminal:
  the command keeps running, and Claude reads the message within seconds.
- **Stop always stops.** When an agent's CLI ignored Stop, Burrow gave up after 15 seconds and the turn
  ran on, however often you pressed it. Now Burrow ends the CLI with the turn after 10 seconds, or at
  once if you press Stop again after 2. Your next prompt picks the conversation up. That holds for
  a Claude that has stopped reading what Burrow sends it, too.
- **A reply is one message again when something lands while it streams.** A notice, or a prompt that
  joined the turn, split the reply around it in the saved conversation, as Paseo 0.21.5 fixed too.
- **Codex shows when it sleeps.** An agent waiting out a timer showed nothing; it now says how long.
- **Pi's turns no longer end before they begin.** An extension that added a message while Pi prepared
  a prompt made Burrow take the turn for finished.
- **A CLI that answers its version check with nothing is asked again** within minutes, not once its
  file changes.
- **A tool client that is no agent can queue a prompt** behind a running turn (`send_agent_prompt` with
  `activeTurnBehavior: "queue"`), as in Paseo 0.21.4.
- **An agent that fails just as its background work ends is reported as failed.** In a narrow window
  the agent following it was told it had finished.
- **Removing a project also stops agents that came back while it was being removed.**
- **All of Codex's models are offered.** Burrow asked Codex for its list once, and Codex now sends a
  long one in pages.
- **Burrow keeps its password to itself.** With a password set through the environment, worktree setup
  scripts, git hooks, the terminals ACP agents open and the checks of each CLI's version could all
  read it. Agents themselves never could.
- **Conversations on disk are readable only by their owner.** On Linux and macOS, Burrow's folders of
  agents, timelines, queues, schedules and images were readable by other users of the machine where
  the home folder was. Burrow closes them when it starts, and Reef makes its log folder private.
- **Reef scrubs more secrets from what it records.** Passwords and tokens written as JSON, or in a tool
  call's field of that name, and those in agent and workspace titles. Long tool text is now scrubbed
  before it is cut short, so a secret at the cut is not left half there.
- **Idle agents keep their CLI when it was not upgraded.** Burrow looks at each CLI again every hour,
  and took each look for an upgrade, so an idle agent's next prompt started its CLI again for nothing.
- **A base branch that starts with `-` is refused** when making a worktree or comparing changes. Git
  would have read it as an option.
- **An agent hears when its queued prompt will never be delivered.** Archiving or deleting an agent
  drops what is queued for it; an agent that sent one of those prompts and asked to hear how it went
  was told nothing. It now gets one notice for each, naming the prompt, as in Paseo 0.21.4, and
  still gets it if Burrow restarts in between.
- **Deleting an agent just as it takes a prompt no longer leaves the sender waiting.** Rarely, an agent
  that asked to hear how the prompt went was told nothing for up to a day.
- **Two agents that wait on each other no longer keep waking each other.** Each one's finish notice
  started a turn in the other, and that turn counted as work still to come, so both were told "not
  done yet" again and again. A turn that only acknowledges notices, and a notice still queued, no
  longer count, as in Paseo 0.21; a real prompt that joins such a turn makes it count again.
- **A popped-out window's title bar buttons work on Windows.** Putting it back in its lane,
  renaming, agent details, labels and colour all lay over the part of the bar that drags the
  window, so Windows took the press and the click never came. When a window can't be put back, it
  now says why; that message was set but never shown.
- **Reef clears a host's saved password when its endpoint changes without a new password.**
  Updating a host in Reef (`POST /api/hosts` `"update"`) no longer forwards the old address's saved
  password to a new endpoint; re-sending the same endpoint keeps the saved password, supplying a
  new password uses it, and the Hosts pane edit form states this explicitly.
- **Enter on a full agent-name match in Find opens the chat without jumping.** When every query
  term matches an agent's title and its loaded chat also mentions those words, Find now keeps the
  snippet but opens the chat where it is instead of scrolling back to the oldest mention; partial
  and text-only matches still jump to the matching message.
- **Band bar buttons line up with lane headers on wide boards.** Column widths from `fit_width` are
  now snapped to device pixels before computing band spans so cumulative rounding drift no longer
  pushes band collapse buttons past the right edge of their band.

## [0.3.0] - 2026-12-11

0.3.0 follows Paseo 0.19.1: each agent's queue lives on its host, saved across restarts, and
every client uses it; a send is answered with Paseo's receipt; finish notices follow 0.19.1's
rule; a chat can move to another provider and keep its conversation; and Burrow takes Paseo's
daemon password. On the desktop, lanes come from each agent's own tiers. Highlights:

- **The host keeps the queue.** A message to a busy agent waits on its host, saved to disk, and
  every client shows the same queue, with Send now and Cancel. The desktop's and Reef's own
  queues are gone.
- **Switch a chat's provider** from the desktop's composer or Skiff, as Paseo 0.19.1 does: the new
  provider gets the conversation so far.
- **Finish notices follow Paseo 0.19.1:** one at every turn's end, none when the child already
  reported, and they steer into the caller's turn.
- **A daemon password**, opt-in, as Paseo's: `PASEO_PASSWORD` or `--password-file`.
- **Find and Ask across the fleet:** search older conversations from the desktop, Skiff, `burrow search`/`ask`, and agents (`fleet_search`/`fleet_ask`), backed by Reef's built-in SQLite FTS5 index or an external backend.
- **Tier lanes:** an agent's lane is its `t1 > t2 > t3` path, edited from its card.

Before you upgrade:

- **The password is off until you set one**, so hosts can move over one at a time. Give
  crusteo and Reef a host's password before setting it there, or they are refused. See "Give it
  a password" in the install guide.
- **Messages to agents carry Paseo 0.19's trailing `<paseo-message …/>` marker** instead of the
  leading `<paseo-system>` envelope. Anything that reads agents' prompts or transcripts by the old
  prefix must read the new form too; the fleet's timeline reads both.
- **Workspace labels no longer decide lanes.** An agent without tier labels shows under
  Unplaced until it is given a lane.
- **A message sent mid-turn to a host without the host queue** (Paseo before 0.19, Burrow before
  0.3.0) steers into the running turn, as Paseo's app sends it there.

### Added

- **The host's queue, as Paseo 0.19.1 keeps it.** A message to an agent mid-turn waits on its
  host until the turn ends, from a person or an agent alike, up to 100 per agent. It is saved
  (`<home>/queues/<agent>.json`) before its sender is answered and restored when Burrow starts, so
  a restart loses none; one that was on its way to the CLI is sent again only when its row is
  missing from the conversation. Burrow serves it on the wire (`agent.queue.sync`,
  `agent.queue.update`, `agent.queue.withdraw`, `agent.queue.promote`) and advertises
  `agentMessageQueue`, `nonAgentMessageQueue` and `agentActiveTurnBehaviors`, as Paseo's 0.19 app
  and CLI ask of a host.
- **Receipts at admission.** A send that is queued is answered as soon as it is saved, with
  Paseo's receipt: `deliveryStatus: "queued"`, its `messageId`, the behaviour it got and Paseo's
  guidance, on `send_agent_message_response` and the agents' `send_agent_prompt` alike. Paseo's
  CLI prints the guidance; `burrow send` prints it and waits on the queued prompt by its id.
- **Switch a chat to another provider**, as Paseo 0.19.1 does (`agent.provider.switch.request`,
  `providerSwitching`). The new provider's session opens first, and nothing changes if it cannot;
  its first turn gets the chat's last 80 entries ahead of the prompt. A switch waits behind a
  running turn on request, is answered once its first turn started, and a retry of the same
  message is answered again without a second switch. A switch cut short by a crash is finished
  or dropped at the next start. On the desktop, the composer shows the provider beside the model
  on a host that can switch; Skiff's agent details have a provider picker; both show where the
  chat moved as a divider ("Switched provider: claude → codex · 42 items carried").
- **A daemon password, as Paseo's.** With `PASEO_PASSWORD` or `--password-file`
  (`BURROW_PASSWORD_FILE`), a client's hello must carry the password, or the local credential
  Burrow writes beside each lock it holds, which lets `burrow` and Paseo's CLI in on the host
  itself; Paseo's bearer header and `paseo.bearer.*` subprotocol work too. A refusal is
  `hello.rejected` and close 4401, as from Paseo's daemon. crusteo's Add host takes a password,
  Reef gives each host's from `hosts.json`, and `burrow` commands take `PASEO_PASSWORD` or a
  `tcp://host:port?password=…` address. Off when not set.
- **Find and Ask across the fleet (through Reef).** Reef serves `POST /api/search` and
  `POST /api/ask` (`docs/reef/search.md`) over a built-in SQLite FTS5 index (live records first,
  throttled resumable backfill behind, deleted agents filtered out) or configured external search
  and Q&A backends, plus `/api/proxy/<name>/*` for private panels and an example Elasticsearch
  adapter (`packaging/reef/search/elasticsearch/`). On the desktop, Find on the board shows matches
  from older conversations below the live list, supports `?` / Ask and Ctrl/Cmd+Shift+F, and jumps
  to the matching entry; History attaches hits to each agent's row. Skiff adds Find and Ask in its
  search box. Connected Burrows expose `fleet_search` and `fleet_ask` MCP tools and `burrow search`
  / `burrow ask` CLI commands over the Reef channel when routing is on.
- **Find in the open chat.** With a chat open on the board, Ctrl/Cmd+F shows a second pane, "In
  this chat", beside the fleet's results. Tab switches between the panes. Up and Down step through
  the chat's matches, newest first, scrolling to each and reading older history in the background.
  Enter leaves the chat there, and Esc puts it back where it was.
- **Agents carry `lastActivityAt`**: when a turn last started, took a prompt or ended, which a
  label or title write leaves alone. The desktop's cards, lane order, lists and history, and
  Reef's rows, use it, so moving an agent to another lane no longer makes a weeks-old agent read
  as active minutes ago. From a daemon without it, `updatedAt` as before.
- **Tier lanes.** An agent's lane is the path of its `crusteo_t1`, `crusteo_t2` and `crusteo_t3`
  labels (`home > search > testing`); one without is Unplaced. The label picker on a card, a box
  and a popped-out agent edits the tiers (a field each, offering the values in use, and Unplace),
  and the board follows the card to its new lane. A box's tag still edits its workspace's own
  labels, which Paseo's app shows and which decide no lane; moving its agents is "Move … to
  another lane" in its menu. An agent's details say which lane each other agent in its
  workspace is in.
- **Lane colours and order are shared through Reef.** A lane takes its colour from its t2, else
  its t1, so lanes under one t1 differ; a colour picked on a t3 lane is that lane's alone. In reef
  mode a picked colour and a band's place are kept at Reef, so every desktop and Skiff shows and
  sorts them alike; a colour stays the desktop's own until Reef has it.
- **Skiff groups by tier lane**, under t1 bands and the t2 bands that hold more than one lane,
  each in its colour. Its filter takes a band, a lane, Unplaced or Background; an agent's lane
  button opens a tier editor; a new agent starts in the lane the map is in.
- **Skiff's map can be drawn to t1 or t2** instead of every tier, so a phone has room: the lanes
  under each t1 (or t2) are one block, and a card in it names its own lane below the block.
  The choice is kept per device.
- **The gap between columns is a setting**, 0 to 15 px, 6 px by default (it was 12 px), for
  Lanes, Board and Fleet.
- **An agent's details, from its card or its popped-out window.** Clicking where a card says it
  is ("workspace · host"), or the info button on a card inside its workspace's box, opens a
  popover: its Paseo workspace, working directory, branch and host; the other agents in its
  workspace, each a click away, in a list that scrolls past five so a busy workspace does not
  make it tall; its model, effort, mode, CLI and how full its context is; when it was created
  and last active, who started it, its labels and its id. Each value has a copy button, and
  "Copy all details" copies everything as text. Hovering still names the workspace and working
  directory in full; the click no longer copies the directory itself. The agent id stays on one
  line, fading at the right; hovering shows it whole.
- **An agent in a workspace gets `PASEO_WORKSPACE_ID`**, as under Paseo's daemon, next to
  `PASEO_AGENT_ID` and `PASEO_AGENT_CWD`. Several workspaces can share one directory, so the
  directory alone does not say which one the agent is in.

- **Cursor agents can run with full access.** A Cursor agent created in the new `full-access` mode
  starts its CLI with Cursor's `--force`: commands run without asking, so an unattended agent does
  not stall on a permission prompt for each command outside Cursor's allowlist. Commands your
  Cursor configuration denies are still refused. The mode is chosen when the agent is created; a
  child that an unattended agent makes on Cursor gets it.

### Changed

- **Sends follow Paseo 0.19.1's delivery rules**, for every client. A person's prompt to a busy
  agent interrupts and runs alone, and what was queued drains after it; an agent's message
  steers into the running turn, and waits for the turn's end on a provider that cannot steer, or
  when the turn will not take it, instead of replacing it. A person's queued prompt skips the
  one-second quiet window; agents' messages and notices still gather in it. A dispatch that fails
  goes back in place, held until the agent's next prompt. `activeTurnBehavior` is Paseo's
  (`interrupt`, `steer`, `queue`); anything else is refused, and Burrow's own `auto` is gone. An
  agent's message from a client that does not announce the behaviours (an older CLI) queues
  unless it asks to interrupt, as in Paseo.
- **Finish notices follow Paseo 0.19.1** (`finish-subscriptions`, ported as written). A caller is
  told as it happens of an error, a close, a cancel or a permission request, and of each turn's
  end as `finished` with its reply; while the child has more work pending the notice says so
  and the child is followed until it settles, for up to 24 hours. A turn the child reported
  itself, by messaging its caller, is not told. A notice steers into the caller's turn after the
  quiet window, never unarchives it, and is told once: a repeat is refused as a duplicate.
  Subscriptions are saved in `finish-subscriptions.json`. Through Reef, a child on another host is
  followed the same way, and the route is saved before its prompt goes.
- **A prompt's turn starts only once the CLI has the prompt**: Codex once it answers
  `turn/start`, Claude once the prompt is in its input, pi once it answers, Antigravity once the
  prompt is written, an ACP agent once it works on it. A prompt refused or lost before then
  fails without a turn, and a queued batch whose turn never started stays queued, held.
- **Messages to agents carry Paseo 0.19's trailing marker**: the text first, as written, then a
  `<paseo-message kind=… message-id=… length=…/>` line, in place of the leading
  `<paseo-system>` envelope with escaped text. A person's prompt alone still goes as typed. The
  format is in `docs/burrow/compatibility.md`.
- **Reef keeps no queue.** A phone's message to an agent mid-turn goes to the host with
  `activeTurnBehavior: "queue"` and waits there; Steer and Drop on a queued message are the host's
  promote and withdraw, and Skiff shows the host's queue for the conversations it has open.
  Agents' messages to other hosts go through the target's receipt.
- **The desktop uses the host's queue.** A message typed with Cmd/Ctrl+Enter during a turn is
  queued on the host, where every client sees it and a closed app loses nothing; the queue strip
  shows who sent each message, with Send now and Cancel until it is on its way, and says when a
  Stop holds the queue. On a host without the queue it steers, as Paseo's app does.
- **Lane headers name only what their bands do not**: `docs` under home's band, not
  `home › docs`; the tooltip, tab, Find and Skiff's lane view keep the whole path. The label-mode
  toolbar control is gone with the label modes.
- **Collapsed tabs nest by tier.** Neighbouring collapsed tabs under the same t2 share a box
  inside their t1's box, and so on down.
- **Find filters the board only when asked**, from its "Filter the board to" row. Enter and hover
  on a label or host no longer filter, and the app always starts unfiltered.
- **A card opened from Find or Ask blinks its outline**, as one opened from a notification does.
- **Loading earlier messages keeps your place** instead of jumping to the top.
- **The subprotocol a client offers is answered**, as Paseo answers it: the first offered, or with
  a password the `paseo.bearer.*` one. Burrow answered none, which a browser offering one refuses.
- **The desktop runs one of two ways: on its own, or through Reef.** With a `reef.json` it takes
  its hosts from Reef and reaches every daemon through Reef, always; on its own it keeps its own
  host list and connects to each daemon. `reef.json`'s `direct` and `overrides` are gone, and so
  is reaching daemons directly for a Reef at an `https://` address or from before 0.2.1: such a
  Reef is refused, saying why. A `reef.json` that does not read, or still has `direct` or
  `overrides`, is shown as an error on the Hosts screen instead of the desktop quietly using its
  own host list. `reef-hosts.json` (the last list Reef gave) is no longer kept, and
  `CRUSTEO_HOSTS` applies only without Reef.
- **An agent whose CLI is stopped is idle, and `burrow ls` lists it.** Paseo calls such an agent
  `closed`: its CLI was released after going idle, or has not resumed since its Burrow restarted.
  It takes a prompt as any idle agent does, and nothing about it is closed until it is archived.
  `burrow ls` now hides only archived agents, as `paseo ls` does, and shows these as `idle`
  (`--state closed` asks for `idle` too); `burrow inspect` adds that the CLI is stopped.
  `list_agents`' compact rows say `idle`, and its `statuses: ["idle"]` finds them. Full snapshots
  keep Paseo's `closed`, so Paseo's apps and CLI see what they expect. Right after a fleet
  restart, `burrow ls --fleet` showed 12 of 147 agents.

### Fixed

- **Bold text no longer runs past the conversation's edge.** A paragraph with inline code
  measured its lines in the regular font, so a line ending in bold ran a few pixels wide and was
  cut off. Skiff's map no longer breaks a narrow name mid-word in Firefox: it breaks after a
  hyphen, underscore, slash or dot first.
- **A colour picked on a t3 lane colours that lane**, not every lane under its t2.
- **Skiff's map no longer hides a block's tiles under the block** when the block appears after
  them: a new lane, or switching the grouping and back.
- **Skiff's sign-in form stays up** until a token is given. A redraw every 30 seconds put the map
  over it, and coming back to the page reconnected and emptied it. A browser that refuses to
  store the token keeps it for the visit.
- **Skiff can switch provider with a photo attached.** Only a send or a steer could carry a frame
  that big, and the refusal named no request, so Send and Steer stayed disabled until a reload.
  Any frame refused as too big is now answered as its request's error.
- **A schedule that starts a new agent no longer stops every schedule on its host.** One without
  `archiveOnFinish`, as `create_schedule` makes them, crashed Burrow's schedule loop when Burrow
  started, and no schedule on that host ran again.
- **A plain-mode `exec` sink no longer stalls when its program writes to stdout.** Reef never read
  it, so once the pipe filled the program stopped, and with it the records. What it writes now
  goes to Reef's log, as stderr does, and a program that stops reading is restarted.
- **The example Elasticsearch adapter starts without asking DNS for its own name**, which Python's
  HTTP server does before it listens, for a name only its logs use. A slow resolver kept it from
  listening for over 30 seconds.
- **Records carry an agent's tiers as its labels**, t1 first, as the lists show them, so a sink's
  and Find's label filters match tiered agents. An agent in no tier keeps the older labels.
- **Find in a conversation, and opening an older Find hit, no longer re-ask a host that cannot
  answer.** When reading older history failed (the host offline, say), the app asked again at
  once, without end.
- **A queued prompt no longer also shows as a "Sending…" message in the chat**, where it stayed
  after it was dropped from the queue. It shows in the queue, as a queued message from elsewhere
  does.
- **A question card no longer sticks on "Sending…"** when its host is offline or the answer times
  out, and a refused answer frees the card in every view, not only after something else redraws
  it.
- **A second `burrow run` against a Paseo host creates an agent.** Paseo keys a create on its
  request id and keeps it across restarts, and the CLI counted its ids from 1 in every run, so
  the second run was refused with `agent_request_key_conflict`. The app's and Reef's ids could
  repeat the same way, more rarely. Request ids are random now.
- **`burrow status` names a Paseo daemon Paseo**, not Burrow.
- **The desktop's queue strip keeps up with a host that answers fast.** Updates that came before
  the sync naming their subscription were dropped, and two overlapping syncs could rewind the
  strip.
- **A message to a pi agent busy with a run of its own is no longer lost.** pi starts runs by
  itself (an extension's message, a background result) and says so only once they begin; a prompt
  that arrived just before was refused ("Agent is already processing"). Prompts now go as
  follow-ups, as Paseo 0.18.1 sends them, so pi folds one into the run it is busy with.
- **Fleet listings are no longer cut short without a word.** `burrow ls --fleet` (and `-a`) and
  finding a fleet agent by name ask for the whole fleet instead of its first 200. `list_agents`
  says how many agents matched (`total`), on one host and, through Reef, for the fleet; a list
  cut to its `limit` carries a `note` saying how many more there are and how to narrow it.
- **Paseo's app and CLI can create an agent with saved provider options against Burrow.** Since
  Paseo 0.16 they first ask the host for the provider's feature toggles
  (`list_provider_features_request`) and give up on the create if that fails; Burrow refused the
  request as unknown. It now answers with no toggles, so the options are sent as provider options,
  as Paseo does for a host without provider option controls.
- **Archiving a worktree workspace no longer waits up to an hour on a stuck teardown.** A
  worktree's `paseo.json` teardown commands now share one deadline, 60 seconds unless
  `worktree.teardownTimeoutMs` sets it, as in Paseo; each command used to get an hour of its own.
  A teardown that runs out of time fails, and the worktree is kept. Since 0.17, Paseo's app and
  CLI wait for an archive's answer with no time limit of their own.
- **A whole agent id names only that agent.** When no agent has it, Burrow (its requests, its
  agent tools and `burrow` commands) says it is not found, as Paseo does, instead of falling back
  to an id prefix or to an agent whose name happens to be that id. A key padded with spaces is
  trimmed, and a blank key names nobody; it used to match the only agent there was.
- **Paseo's app can archive a worktree workspace on a Burrow host.** Before it archives one, its
  sidebar asks the host for the checkout's git status (`checkout_status_request`), to warn about
  uncommitted files and unpushed commits, and it refuses to archive when that fails. Burrow
  refused the request. It now answers as Paseo does: whether the checkout is dirty (untracked
  files included), its branch, how it relates to its upstream (`upstreamState`, ahead and behind),
  where a first push would go, and, for a worktree cut by Burrow, the branch it was cut from and
  the commits since. It is the status only: no diffs, and no updates while the checkout changes.
- **Schedules read cron days as Paseo and standard cron do.** When both the day of the month and
  the day of the week are restricted (`0 9 1 * 1`), a day matching either one runs; Burrow
  required both. A field starting with `*` still leaves the other to decide.
- **A cron step needs `*` or a range before it** (`*/15`, `0-30/15`), as in Paseo. `0/15` reads as
  minute 0 alone, so a new or changed schedule using it is refused with Paseo's message instead of
  quietly running once an hour; one saved before keeps running as it did.
- **Pi models keep their whole name when it is free text.** A name such as
  `Qwen3 IQ3_S (tail skip: on, 52/56)` was cut to its last `/` part, with its underscores turned
  into spaces; as in Paseo, only a path-like name (no spaces) is shortened that way, and only a
  leading `Vendor: ` is dropped, not a colon inside the name.
- **`paseo send` says "queued" when Burrow queued the message.** A send that waits behind the
  running turn now carries Paseo's `deliveryStatus: "queued"`; Paseo's CLI printed "sent" for
  every send.
- **A resumed Codex agent works in its own directory.** Resuming a Codex thread now names the
  agent's working directory, as Paseo does since 0.17; the thread otherwise kept the directory it
  was started in.
- **A provider that could not be used is checked again when it is needed.** A CLI signed out when
  Burrow probed it (Cursor's "Authentication required") stayed unavailable until the next hourly
  probe, even after signing in. Making an agent on it, or inspecting it, now probes it again first,
  at most every 30 seconds.
- **One process out of memory no longer stops Burrow and every agent with it.** The example
  systemd units set `OOMPolicy=continue`: agents' CLIs and what they run are in Burrow's unit, and
  systemd's default stopped the whole unit when the kernel killed one of them. A unit installed
  from an earlier release wants the same line.
- **An agent no longer reads as asking for good after Burrow was killed.** A permission or question
  pending when the daemon was killed (out of memory, say) came back with it, though the CLI that
  asked was gone: nothing could answer it, and an answer was refused. Burrow drops them when it
  starts.
- **A refused answer to a question says so.** When the daemon refuses an answer (a question it no
  longer has), the desktop's question card now shows why and can be used again, and a notice says
  the agent did not get it; before, the card faded and came back with no word.
- **`burrow` commands reach Burrow on a host that also runs Paseo.** Without `--host`, a command
  found its daemon through Paseo's daemon lock, which a running Paseo holds, so it talked to
  Paseo. Burrow now keeps a lock of its own in its state directory (`burrow.pid`), and commands
  read it first.
- **An API key in an agent's environment, named in another case, counts on Windows.** Windows
  does not tell `anthropic_api_key` from `ANTHROPIC_API_KEY`, so the CLI signs in with it ahead of
  the token file, but Burrow did not see it there and blamed a refused sign-in on the token. An
  agent's own `CLAUDE_CODE_OAUTH_TOKEN` in another case also wins over the token file now.
- **A conversation Burrow cannot read is kept, not replaced by an empty one.** A timeline file
  that failed to read (a line torn inside a character by a full disk or a power loss, a header
  from another version, a read error) was written over with a new, empty timeline. A torn line
  now only ends the rows read, and a file that cannot be read at all is kept beside the new one
  as `<agent>.jsonl.unreadable-<time>`.
- **A conversation keeps what is written after a torn line or a failed write.** Burrow stopped
  reading a timeline at a damaged line but went on writing behind it, so every row after it was
  dropped at each restart; a write that failed (a full disk) was only logged, with the same end.
  What follows a timeline's last whole row is now cut off when it is loaded, and kept as
  `<agent>.jsonl.damaged-<time>`; rows that could not be written are kept and written again, with
  the agent's next rows and at every save.
- **`--env` reaches the agent between Paseo and Burrow.** Paseo sends a new agent's environment
  as the create request's own `env`; Burrow read it only inside `config`, where `burrow run` put
  it and Paseo drops it. So `paseo run --env` against Burrow, and `burrow run --env` against
  Paseo, started the agent without the variables and said nothing. Burrow reads Paseo's place
  (for a workspace's first agent too), and `burrow run` sends it there.
- **`paseo run --workspace <id>` finds the workspace on Burrow**, and so does a bare `paseo run`
  in one of Burrow's terminals, which names its workspace in `PASEO_WORKSPACE_ID`. Paseo's CLI
  looks the workspace up by searching for its id, and Burrow searched workspace names only, so
  both failed with "Workspace not found". A workspace search now covers the id, folder, title,
  project and labels, as Paseo's does.
- **The desktop keeps a `hosts.json` it cannot read.** One with a typo from an edit by hand, or
  cut short, read as "no hosts saved", and the bundled defaults were written over it: every saved
  host and password was gone at the next launch. It is now kept beside it as
  `hosts.json.unreadable-<time>`, and the launch says so on stderr.
- **The desktop's queue strip recovers from a sync that failed.** A queue sync that timed out or
  was refused after a reconnect was only logged, and the open chat's queue stayed as it was, with
  Cancel and Send now acting on rows the host no longer had, until the next reconnect. It is asked
  again after three seconds, as Reef does, and a subscription the desktop did not take is released.

### Security

- **Claude's MCP token is no longer on its command line.** Each Claude agent's MCP config, with
  the token its tools sign in with, was passed inline to `--mcp-config`, where any user of the
  host could read it in the process list. It is now written to a file only its owner can read
  (mode 600; on Windows the temporary folder's ACL), passed by path, and removed when the CLI is
  launched again or its session ends. The other providers already took theirs over stdin or in
  the environment.
- **An `Origin: *` header is refused**, as Paseo refuses it; Burrow took it as any origin. Origins
  are otherwise Paseo's: none, Paseo's app's, the localhost forms of the port it came in on, the
  same as the host, or those `--allow-origin` names (`*` among them allows any).
- **A daemon password** (see Added).

### Removed

- **The desktop's own queue and Reef's**, for the host's.
- **Label lanes' modes** (Labels, Combinations, Both), raising labels to bands, and relabelling
  agents through the catalog: tiers say outright what those recovered from a flat list of labels.
- **Burrow's `auto` turn behaviour**, for Paseo's three.
- **The names from before 0.1.0-beta.1.** Burrow no longer moves a `~/.carapace` state folder to
  `~/.burrow` or reads `CARAPACE_*` variables, and Reef no longer renames crusteo-hub's `hub`
  data folder and `hub-*` files or reads `CRUSTEO_HUB_PAGE`; Skiff no longer moves its old
  `hub-*` browser storage. They were kept for one release. To upgrade from carapace or
  crusteo-hub, start a 0.2.x release once first.
- **Shims from before 0.2.0.** `--mcp-tokenless` (`BURROW_MCP_TOKENLESS`): the agent tools always
  need a token. Reef reads a device token in the URL (`?t=`) only for images now, not for its
  API, and the desktop no longer falls back to sending it there. Reef no longer rewords an old
  Burrow's "try upgrading the daemon" error; the error comes through as that Burrow gives it.

### Known issues

The rest of what 0.3.0 does differently from Paseo 0.19.1 is in `docs/burrow/compatibility.md`
("Known gaps in 0.3.0", "Crash windows").

- **A crash at the wrong moment can lose or repeat work.** Killed (not stopped) just after a
  prompt went into the CLI's input, Burrow counts it delivered at the next start though the CLI
  never read it, as Paseo does. Killed in the middle of a provider switch's writes, the chat can
  come back on the new provider without the old one's history, or hand that history over twice.
  A clean stop saves everything first.
- **On Windows the password file's and the token file's permissions are not checked.**
- **A switch's retry is remembered for the agent's last 256 switches**; an older one runs again.

## [0.2.2] - 2026-11-19

The last 0.2 release: fixes, mostly to messages between agents, and a token file that keeps a
host's Claude agents signed in. Highlights:

- **A token file keeps Claude agents signed in** (`~/.burrow/claude-token`), and a turn that
  fails for want of a sign-in says where to sign in instead of the API's raw 401.
- **`burrow send --from <name>`** for prompts from scripts and assistants outside Burrow, and
  `burrow send` says the prompt was delivered before it waits.
- **Messages between agents:** fewer doubled finish notices, and fewer sends reported delivered
  that the agent never got. Some races remain; see Known issues below.
- **A new agent's mode must be one its provider has**, as in Paseo.
- Skiff no longer notifies you about the agent on screen, and opening an agent no longer moves
  it to the top of "most recent".

Before you upgrade:

- **`burrow send --from` needs the target's Burrow at 0.2.2**; it refuses an older one, which
  would show the prompt as its user's.
- **Burrow still has no passwords.** Keep it on loopback or a private network such as a VPN.
- **This is the last 0.2 release.** 0.3.0 comes next, with Paseo 0.16 compatibility and a
  restructure of how Burrow and Reef track turns and notices.

### Added

- **`burrow send --from <name>`** for prompts that come from neither the agent's user nor another
  agent: a script, a CI job, an assistant outside Burrow. The agent and every client see a message
  "From <name>", as from another agent, instead of the user's own prompt. It needs a Burrow
  from 0.2.2 on and refuses an older one, which would show the prompt as its user's.
- **A token file keeps a host's Claude agents signed in.** A token from `claude setup-token`,
  saved in `~/.burrow/claude-token` (`chmod 600`), is given to each Claude agent Burrow starts,
  ahead of the host's own sign-in, so a Mac's agents keep working when its keychain login lapses
  and no one can reach the Mac. Burrow reads the file at each start, so a new token needs no
  restart. On Linux and macOS a file others can read is not used; on Windows Burrow does not
  check. See "Keep Claude agents signed in" in the install guide.

### Changed

- **A Claude turn that fails for want of a sign-in says where to sign in**: "Claude Code is not
  signed in on <host>, or its sign-in has expired. Run `claude auth login` on <host>, then send
  this again", with the keychain step on a Mac, instead of the API's raw 401. When the token
  file's token was refused, it says that instead, unless an `ANTHROPIC_API_KEY` came ahead of it.
  The failure's code is `authentication_failed`.
- **`burrow send` says the prompt was delivered before it waits** ("Delivered to Builder
  (aa11bb22): queued (next) behind its running turn."), and a timeout says "Delivered; no reply
  within 5 s (it is still working)", with the agent's `burrow wait` (and its `--host`), so a
  timeout is not read as a failed delivery. `burrow wait` waits for the turn running then, which
  for a queued prompt may still be the one before it, and the hint says so. It still exits 3.
  `--no-wait` prints the same receipt.

### Fixed

- **A new agent's mode must be one its provider has**, as in Paseo. Burrow used to take any mode,
  so an agent asked to make a Codex agent in Claude's `bypassPermissions` got one that asked for
  permission at every command. Now it refuses with the provider's modes. An agent that makes
  another without a mode passes on its own when both use the same provider (one its provider
  doesn't have, which an earlier Burrow took, is not passed on). A caller that runs
  without asking gets the other provider's full-access mode for its child, and otherwise must
  name one. A schedule's run without a mode gets the provider's full-access mode.
- **Skiff no longer notifies you about the agent you are looking at.** A finished turn,
  permission request or message for the conversation on screen showed a card and buzzed the
  phone; now it doesn't, as crusteo's desktop already did. With the page in the background, or
  the list over the conversation, the notice comes as before.
- **Opening an agent no longer moves it to the top of "most recent".** Burrow bumped an agent's
  `updatedAt` when its attention was cleared, when its idle CLI was let go of, when it was
  closed and when its CLI version changed, so lists sorted by it (Skiff's Most recent, crusteo's,
  Paseo's) showed an agent nobody had worked with as the newest. As in Paseo, these now leave it
  where its last activity put it.
- **Fewer doubled finish notices between two agents.** A second prompt from the same agent,
  steered into the turn the first started, got the sender two "finished" notices for one turn;
  one that cut the turn off got a "finished" for the cancelled turn before the real one. Reef and
  Burrow now drop the old notice before a prompt that interrupts or steers, so the sender hears
  once. A queued prompt still waits behind the turn before it, and each is told, also when a
  later prompt steers into or cuts off the turn before it. Some orders of events can still lose
  or double a notice (see Known issues). Routes Reef reloads after a restart are kept on disk
  again until told.
- **Recorded turns carry the labels you gave the agent.** Reef's recorder put only the workspace's
  Paseo labels on each record, so labels set in crusteo or Skiff, which live on the agent, never
  reached a sink. Records now carry the labels the lists show for the agent.
- **A prompt sent as an agent's CLI exits no longer leaves the agent "running".** A send, or the
  next queued prompt, that started a turn just as the agent's CLI ended left a turn nothing would
  finish: the agent stayed running and a wait on that prompt never answered. Now the agent is
  closed, the send says it is not running, and a wait on that prompt, even one asked later, says
  it was not delivered. A prompt sent as the CLI exits starts a new one, or fails "not running"
  if it reached the old one first, and the old session's end no longer marks a new one closed.
  The next prompt starts its CLI again, as for any closed agent.
- **Fewer sends reported delivered that the agent never got.** A prompt steered into a turn whose
  CLI had gone was reported delivered; it now fails "not running". A send refused (the agent's
  queue was full) could not be sent again with the same message id: the retry was taken for a
  duplicate and dropped. An interrupt that came as the turn ended waited 15 s and failed.
- **The desktop in reef mode reaches hosts Reef opens through ssh.** Reef opens such a host only
  once the desktop has connected to it, and ssh may take up to 30 s, but the desktop gave the
  host 15 s to answer and then started again, so a slow ssh host never connected. Through Reef
  the desktop now waits 45 s.

### Known issues

These come from how Burrow tracks a session's turns and Reef its notices, which 0.3.0
restructures; each needs events to land within moments of each other.

- **A finish notice between two agents can be lost or doubled.** A prompt that steers into or
  cuts off an agent's next turn just after the turn before it finished, before that turn's notice
  went out, can drop that notice. A queued prompt that is stopped or steered into once it has
  started can bring an extra notice.
- **A stop that lands as one turn ends and the next starts** can be reported done while the next
  turn still runs, so a prompt meant to replace the turn reaches the agent while it runs.
- **A send or stop that lands as an agent's CLI exits** can fail "not running", or return the
  agent as still running; sending again starts its CLI. A prompt Burrow accepted just as it shut
  the CLI down (a refresh, close or idle release) can be lost.
- **On Windows the token file's permissions are not checked.**

## [0.2.1] - 2026-11-16

Fixes, mostly to messages between agents and to connections, compact agent lists, and the desktop
in reef mode connecting through Reef alone. Highlights:

- **The desktop in reef mode needs to reach Reef and nothing else:** Reef passes each daemon
  through to it, with its own address, ssh and password for it.
- **History from the keyboard** (Ctrl+H; ⇧⌘H on a Mac), and Skiff's top bar shows up to four
  usage dials.
- **Messages between agents** go where they are sent: a prompt that names another host goes to
  that host's agent only, a prompt that could not be delivered is reported as such, and Reef
  keeps a route it has answered for across a restart.
- **Agent lists are compact:** `list_agents` gives each agent's short id, name, state, model,
  labels and age (`verbose: true` for the full snapshot), and `burrow ls` filters by state and
  host, shows labels and counts, and finds other hosts' agents for `inspect`, `logs` and `wait`.
- **Connections come back after a network drop:** a write that a dropped path holds no longer
  keeps a connection from noticing it is dead, so Reef's links to the hosts, and the desktop's,
  reconnect within seconds instead of minutes.
- "Just now" labels keep up, and a desktop or daemon that stops reading no longer holds Reef's
  pass-through open.

Before you upgrade:

- **Upgrade Reef before the Burrows.** A 0.2.1 Burrow sends a prompt for a named host's agent
  only there through a 0.2.1 Reef; a Reef from before 0.2.1 ignores the host and looks on every
  host, as before.
- **Burrow still has no passwords.** Keep it on loopback or a private network such as a VPN.

### Added

- **The desktop in reef mode connects only to Reef.** Reef passes each daemon through to it
  (`/daemon/<id>/ws`, with the device token), reaching the daemon as it does for Skiff: its
  address, its ssh and its password. A desktop then needs to reach Reef and nothing else, no ssh
  keys or passwords for the hosts. A host with an `overrides` address is still connected to
  directly, and `"direct": true` in `reef.json` connects to all of them directly, as before. A Reef
  from before this, or one at an `https://` address, gives addresses as before and the desktop
  connects to each daemon itself. The Hosts screen says "through Reef".
- **`burrow inspect`, `logs` and `wait` reach another host's agent by name**, through the Reef
  that routes for this host: the CLI finds the agent in the fleet's list, and `logs` and `wait`
  run on the agent's own host (`wait_for_finish` joins the read-only tools a host runs for agents
  elsewhere, and a waiting tool passes its own timeout to the Reef, up to 24 hours).
- **`burrow ls`:** `--state` (several allowed) and `--on <host>` filters, a LABELS column (the
  workspace's label names, then the agent's own `key=value` labels), `--group-by host|label|state`
  for counts per group, and `--json --brief` for the compact shape. Without `-a`, closed and
  archived agents are left out and a footer says how many.

### Changed

- **`list_agents` is compact by default:** each agent is its `shortId`, `host` on a fleet list,
  `title`, `status`, `attention`, `model` as provider/model, `workspaceLabels`, its own labels
  (`paseo.*` and `crusteo.*` keys hidden) and `updated` as a short age, with empty fields left
  out; `verbose: true` gives the full snapshots, with ids. Address an agent by its short id or
  name. Hosts still answer the Reef with full snapshots, so an older Burrow or CLI reads them as
  before.

- **History from the keyboard.** Ctrl+H opens and closes History on Linux and Windows (it was
  Ctrl+Shift+H; a Mac keeps ⇧⌘H, since ⌘H hides the app). However History is opened, the cursor
  goes to its Grep box, and while it is there a ring marks the top agent: Up and Down move it,
  Enter opens that agent as a click does. A new grep puts the ring back on the top row. Escape
  empties the box, and in an empty box closes History.
- Skiff's top bar always shows the **usage dials** (up to four accounts), full size side by side
  when the bar has room and quarter size, two by two, when it doesn't. The single dial and the
  `?usage=` parameter are gone.

### Fixed

- **"Just now" kept saying so.** A quiet agent's timeline, Lanes in a window without focus, the
  Fleet layout's columns and Skiff's lists only reworked their "3m ago" labels when something
  changed, so an agent that stopped hours ago could still read "just now". They now keep up on
  their own.
- **A wrong Reef token stops asking.** A desktop whose device token Reef refuses (HTTP 401) says
  so on the host and waits for Reconnect or a new token, instead of retrying forever. A 403, which
  a proxy in front may answer for a while, is shown and tried again.
- **Connections notice a dropped network.** The client every desktop and Reef uses waited on
  each socket write with no deadline, so after a network drop without a reset (a VPN path that
  went away) one pending write kept it from checking its heartbeat, and the link stayed dead for
  minutes. Every write now has a time limit, and a connection that cannot write is dropped and
  dialled again.
- **Reef's pass-through lets go of a stuck peer.** A desktop or daemon that stops reading, as a
  desktop whose network dropped without a reset does, no longer holds the connection open: Reef
  gives up on a frame not taken within a minute and closes both sides. When Reef cannot reach a
  daemon over ssh, the desktop shows what ssh said.
- **Messages between agents:**
  - Reef saves a routed prompt's route before it answers the sender, so a Reef stopped in between
    still sends the notice it owes.
  - A prompt sent to replace a running turn that then fails to get through is reported to the
    sender as `errored`, on the same host or through Reef, instead of leaving it waiting.
  - A queued prompt lost when its agent restarts is reported as dropped, not as finished with the
    previous turn's reply. Wait answers also say which turn they are of (`turnId`).
  - A `serverId` naming the agent's own host, by its server id or its name in any case, runs the
    tool on that host; `cancel_agent` and `respond_to_permission` take another host's `serverId`
    and go through Reef.
  - `send_agent_prompt` with another host's `serverId` goes to that host's agent only. It used to
    take an agent on the sender's own host that had the same name, and Reef looked on every host.
    Reef finds a host by its name, server id or reported hostname, in any case.
  - A sender that asked for no finish notice (`notifyOnFinish: false`) is not sent one when its
    replacing prompt fails.
  - A queued prompt dropped before it ran is reported through Reef as not delivered, with why,
    instead of only "was closed".
  - `cancel_agent` by an id prefix or a name answers `success: true` when it stopped a turn, and
    `get_agent_activity` by one shows the agent's activity (it showed none).
  - A host's server id names it in any case, on Burrow as on Reef.
- **Skiff's usage dials** shrink when a "host down" note or the unseen count needs the room.
- **An archived or deleted agent's tools token stops working** at once, not at the next restart.
- A Claude turn that fails with an API error no longer ends with "code: success".

## [0.2.0] - 2026-11-11

The first release without a pre-release tag. Highlights:

- **Agents can message agents on other hosts**, through Reef, once you turn it on (off by
  default): prompts, follow-ups by id, and the fleet's hosts and agents in the agent tools.
- **Burrow serves workspace terminals and session import**, so Paseo's app has both against it.
- **A light theme** for the desktop app (#1).
- Extensions can offer settings and right-click menus, and a scrolling box inside a conversation
  scrolls on its own.

Before you rely on it:

- **Burrow has no passwords.** Keep it on loopback or a private network such as a VPN.
- **Messaging between hosts adds no reach beyond Reef's:** an agent reaches only the hosts Reef
  already connects to, and only through the agent tools Reef allows.
- **Terminals end when Burrow stops,** so upgrading or restarting Burrow closes open terminals.
- **Session import lists Claude Code and Codex sessions only.**
- **Paseo's app against Burrow** still lacks diffs, file editing, voice, connected hosts and relay
  pairing. See docs/burrow/compatibility.md.

### Added

- **A light theme for the desktop app** (#1). Settings → Window → Theme: Match system (the
  default), Light or Dark. Match system follows the system's setting, and switches when it does;
  a switch repaints every window at once, popped-out ones included. The light palette is
  Paseo's, with terminal colours, dialog shadows and scroll fades made to read on white.
- **Agents can message agents on other hosts, through Reef**, once you turn it on: a new
  setting, "Agents can message agents on other hosts", in Skiff's and crusteo's settings, off by
  default and for the whole fleet. With it on, an agent's `send_agent_prompt` for an agent its
  Burrow does not have goes to the Reef, which finds it on any host by id, a unique id prefix
  (seven characters or more) or its name, and delivers it there as a local prompt would be:
  steered into a running turn where the provider can, else queued behind it, never cut off unless
  asked. The receipt names the target's host. When the turn ends, errors or needs permission, the
  sender gets the same finish notice a local child sends, with a `Host:` line. Reef keeps each
  route under way in `routes.json` until the sender's Burrow has the notice, so a restart of
  either Burrow or of Reef loses none. A name several agents share is refused with the
  candidates listed. A pair of agents may route 20 prompts in ten minutes. With the setting off,
  or no Reef connected, nothing changes, and the sender is told which, and what would help.
  With it on, the other agent tools reach other hosts too. `list_hosts` lists the fleet's
  hosts. `list_agents` with `fleet: true`, and `burrow ls --fleet`, list every host's agents,
  each with its host. `get_agent_status`, `get_agent_activity`, `cancel_agent` and
  `respond_to_permission` work on an agent anywhere by its id or name, so the follow-ups a
  finish notice points to (a cut-off reply, a waiting permission) need no host. Nothing that
  creates, archives or reconfigures an agent goes across, and Reef's allowlist enforces that.
  **It is not a lock**: Burrow has no passwords, so anything that reaches a host can prompt its
  agents with the setting on or off; routing adds no reach beyond Reef's own. Reef also answers
  `GET`/`POST /api/settings` for a desktop in reef mode.

- **Extensions can offer settings:** a Rust extension's `Contributions::settings` show in
  Settings under Extensions, one line of text each (such as a service's address), with Change to
  edit or clear it. crusteo keeps them in `integrations.json`, leaving its other keys as they are,
  and tells the extension, so a new value can apply without a restart.

- **Toolbar items can have a right-click menu:** a `ToolbarItem`'s `menu()` entries come first
  when the item is right-clicked, above the bars' own (Customize toolbars…), in any bar,
  the title bar included. `crusteo::extensions::open_settings` opens Settings at its Extensions
  section, for an entry such as "… settings".

- **Terminals on Burrow hosts.** Burrow runs workspace terminals, as Paseo's daemon does, so
  crusteo's terminals (and Paseo's app's) work on hosts that moved to Burrow. Before, they
  worked only on hosts still running Paseo's daemon.
  - A terminal is a PTY on the host, running the user's shell (or a command) in the
    workspace's folder.
  - Clients list and watch a workspace's terminals, make them, attach to them, type into them,
    resize, rename, read them back and kill them.
  - Attaching brings back the screen as it is, history and modes included (from crusteo's own
    emulator, serialized), then the output as it comes. Burrow answers the program's own
    queries (cursor position, device attributes).
  - A socket that falls behind gets a fresh screen once it catches up, rather than everything
    it missed.
  - The client that claimed a terminal's size keeps it.
  - Archiving a workspace closes its terminals. Burrow advertises `workspaceTerminals`,
    `terminal-restore-modes` and `terminal-size-ownership`.
  - **Terminals do not survive a restart of Burrow**; an upgrade closes them.
  - crusteo now keeps a terminal's frames that arrive before the reply naming their slot,
    which a fast host can send.

- **Project suggestions for Paseo 0.15's app:** Burrow answers `project.suggestions.request` and
  advertises `projectSuggestions`. The app's first-run setup lists the folders agents already
  ran in on that host, from Claude Code's transcripts and Codex's threads of the last 30 days. A
  worktree or subfolder counts toward its repository's main checkout. Projects already added,
  the home folder and title-only sessions are left out.

- **Import a session, for Paseo's app:** Burrow answers `fetch_recent_provider_sessions_request`
  and `import_agent_request`, and advertises `importSessionWorkspaceTarget` and
  `importSessionSearch`. The app's Import session sheet lists the Claude Code and Codex sessions
  on that host, with their names and first and last prompts, for a folder or a search, and
  leaves out those an agent already has. Importing one makes an agent in the folder's workspace
  (made when there is none) with the session's conversation as its timeline; its first prompt
  resumes the session. An archived agent of the session comes back in place of a new one. Other
  providers' sessions are not listed.

- **Agents by workspace label:** `burrow ls --label billing` lists the agents whose workspace has
  that label (several `--label`s must all match; `--label key=value` matches an agent's own
  label), and the agent tool `list_agents` takes `workspaceLabels` the same way, across every
  directory, with each agent's `workspaceLabels` in the result. Before, only an agent's own
  `key=value` labels could be matched, and workspace labels are the ones the app shows.

- **Agents can run `burrow`:** Burrow puts its own folder on each agent's `PATH` when no `burrow`
  is on it, as it does for the Paseo app's `paseo`. A Burrow installed outside `PATH` (as in
  `~/burrow/burrow`) left its agents with no `burrow` command.

- **`burrow run`, `burrow wait` and `burrow logs`**, with `paseo run`'s flags (`--provider
  codex/gpt-5.4`, `--model`, `--thinking`, `--mode`, `--title`, `--cwd`, `--workspace`, `--env`,
  `--label`, `--no-wait`, `--wait-timeout 5m`), so an agent needs only Burrow's CLI to start a
  helper, wait for it and read what it did. Run from an agent, the new one is its child in its
  workspace. `run` and `wait` exit 2 when the agent waits on a permission and 3 when it is still
  working at the limit, as `send` does.

- **Restart a host from crusteo:** the Hosts list has Restart beside Reconnect. Burrow answers
  Paseo's `restart_server_request`: it stops as it does on SIGTERM, then starts its own program
  again in the same process, so systemd, launchd or an init script sees no change, and an upgraded
  program on disk is the one that starts. With agents mid-turn, crusteo says how many it would
  interrupt and asks first. A Burrow from before this says it does not know the request.

- On Linux, every coding-agent CLI Burrow starts gets the **desktop's session bus as it is at
  that moment**, so a CLI that keeps its login in the desktop keyring (Antigravity's `agy`)
  can read it under a Burrow started at boot by a service manager, and after a new desktop login.
  Burrow's own `DBUS_SESSION_BUS_ADDRESS` while its socket is there, else systemd's per-user bus,
  else the one the user's running keyring or desktop session uses. Before, such a Burrow had none
  (or a dead one), and `agy` failed until the service was given the address by hand. `burrow
  status` on the host says which bus the CLIs get, or that there is none until someone logs in to
  the desktop.

- **Hosts through SSH**, as Paseo's desktop app and CLI reach them. A host's address can be
  `ssh://[user@]host[:port]` (`?daemonPort=N` when its daemon is not on 6767). It works in the
  desktop's Hosts screen, Reef's `hosts.json` and a phone's Add host, and `burrow --host`. Each
  connection runs the system `ssh` with Paseo's arguments (`-W 127.0.0.1:<daemonPort>`,
  `BatchMode`, no forwardings), with the keys, agent and `~/.ssh/config` of whoever runs it. That
  covers aliases, `ProxyJump` and ports, and reaches a daemon that listens only on its host's
  loopback with no port opened or tunnel kept up. A host it cannot reach shows what ssh said
  ("Permission denied (publickey)", "stdio forwarding failed"). Each reconnect starts ssh again,
  and closing the connection ends it.

- History has **Grep** and **Sort**. Grep narrows the docked History as you type, to agents whose
  name, workspace, host, tool or model, state, labels (`key=value` or the key alone), question or
  error line, or latest reply holds every word typed; the header says "12 of 136", Esc empties the
  box, and Ctrl+G (Cmd+G) docks History and puts the cursor in it. Sort orders it by Recent (the
  latest change, as before), Needs you first, Last prompt, Newest agent, Oldest agent or Name A–Z,
  and is kept across restarts.
- Burrow sends each agent's latest reply with the agent (`lastReplyPreview`, the 220-character
  preview its notifications use), updated as each turn ends, so History shows and greps every
  agent's reply without reading each one's conversation. A Burrow started after this upgrade
  fills it in once for agents it already had, from their saved conversations, without counting
  that as a change to them. Agents on Paseo's own daemon, which sends none, still have their
  replies read as before.
- Skiff has **micro usage dials**, to try on a device with `?usage=micro` (`?usage=dial` goes
  back). Up to four accounts share the top bar's room in a 2×2 block, each dial showing two
  numbers. The needle is how fast the account is burning: up is on pace, left is room to spare,
  right is too fast, moving as far for ten times the room as for ten times too fast. The centre's
  colour, solid at the middle and fading out before the rim, is how much is left in that window:
  blue when full, then green, yellow, orange and red, to dark red when spent; indigo means
  nothing in it is used yet. The rim is in the account's colour. In the usage drawer, a button at
  the end of each account's heading, in its dial's colour while it shows, slides open that
  account's settings: whether it shows (four at most), its place in the block, and its colour.
  These choices belong to that device.
- Burrow asks Claude Code which models it offers, so a new Claude model needs no Burrow release
  and no restart. At discovery (start, a change of the `claude` file, the hourly probe) it starts
  the CLI in print mode with `--no-session-persistence` and the user's hooks turned off (a
  `SessionStart` hook would otherwise count every probe as a session), sends an `initialize` request and no
  message, and reads the `models` of the reply: labels, thinking levels and the default come from
  the CLI, and an alias such as `opus` or `fable` is offered under the model it resolves to
  (`claude-fable-5-1`), once. Models Burrow's table does not know get a 200k context window until
  it does. The built-in list stays as the fallback when the CLI does not answer.
- Providers snapshot entries for Claude and Codex carry the CLI's `version` and `installKind`
  (`native`, `package` or `unknown`), and each running agent carries `cli`: the version its
  process runs and whether a newer one is installed, which it switches to at its next prompt
  when idle. Paseo's apps ignore these fields.
- Reef tells Skiff when a coding-agent CLI upgrades or a model appears, once for the fleet: one
  notification per new version ("Claude Code 2.1.320, on 7 of 10 hosts · new: Fable 5.2") that
  is sent again under the same id as more hosts upgrade, two minutes after the first change. A
  model that appears with no version change is announced on its own. A setting, **Notify on CLI
  updates and new models**, turns it off. Skiff's Hosts sheet lists each host's CLIs, marking
  those behind the newest version in the fleet. The desktop app shows the same as a toast and
  on its Hosts screen.
- Skiff's map has bands when grouped by combination too, as crusteo's Lanes does: the raised
  labels an agent has, together, are its band ("billing", or "billing + metrics" when both are
  raised), holding one lane of its other labels' combination, or "just" the band. A combination's
  box offers each of its labels to raise ("Raise billing", "Raise metrics"), a band's lane lowers
  every label of its band, and the Bands menu shows by combination as by label. Before, bands
  existed only by label, and a combination's box offered nothing.
- Skiff's notification cards can be pinned, so one stays until you dismiss it, and dismissed with
  the x at their top right or a sideways swipe; a tap still opens the agent. A thin line along a
  card's top drains as its seven seconds run out, and stops while a finger is on it. Pinned cards
  survive a fifth arriving; Skiff's own banners are the same cards.
- Rename an agent from Skiff: the agent's details have a Rename button beside its name, which
  becomes the name to edit (Enter or Save renames it, Esc keeps it). Reef sends the daemon one
  `update_agent_request` with the new name alone, as crusteo's rename does, checked field by
  field like the labels one; a blank name or one over 200 characters is refused before anything
  is sent. The new name shows at once.
- `burrow status` asks the running Burrow what it is: version, pid, providers and agent counts,
  and on Linux where its log goes (a file, the journal, or a closed terminal). It connects and says hello as a client does, so a Burrow whose
  port answers but whose sessions fail shows as failing (exit 1). It finds Burrow through Paseo's
  daemon lock, `--listen` or the default; `--host` or `PASEO_HOST` names it.
- Burrow's own agent commands, for hosts without Paseo's CLI and for agents that look for one:
  `burrow ls` (`-a` adds archived ones), `inspect`, `send` (waits for the reply and prints the
  agent's last message; `--no-wait`, `--timeout`, `--prompt-file`), `rename`, `label key=value`,
  `stop` and `archive` (which stops a running agent first, as archiving one mid-turn does not
  stick). An agent is its id, a unique prefix of it, or its name; an ambiguous prefix lists the
  matches. They talk to this host's Burrow, or to another with `--host <host[:port]>` (port 6767
  when left out) or `PASEO_HOST`; `--json` prints snapshots. `burrow --help` lists them first,
  then what Paseo's CLI is still for, and why Burrow should run under a service manager.
- A prompt for an agent mid-turn whose provider cannot take a message mid-turn (Cursor, OpenCode,
  Gemini, Antigravity) can wait behind the turn instead of cutting it off: it starts when the turn
  ends, in order, up to 20 at a time. That is now the default for prompts from agents (the
  `send_agent_prompt` tool and `burrow send`), for finish notices and for schedules; agents whose
  provider can be steered are still steered. `activeTurnBehavior` gains `queue` (always wait) and
  `auto` (the new default); `steer` keeps Paseo's meaning, falling back to interrupting, and a
  prompt from a person (Paseo's apps, crusteo, Skiff) still replaces the turn unless it asks
  otherwise. `burrow send` has `--queue`, `--interrupt` and `--steer`. Stopping or archiving the
  agent drops what waits.
- `send_agent_prompt`'s receipt says what became of the prompt (`disposition`: started, steered,
  queued with its `queuePosition`, or interrupting) and who got it (`target`: id, title and host),
  and a queued prompt's finish notice comes when its own turn ends, with that turn's reply. The
  protocol's `send_agent_message_response` carries the disposition, message id and turn id, and
  `wait_for_finish_request` takes a `turnId` or a queued prompt's `messageId` to wait for that
  turn rather than whichever is running.
- Reef's recording puts every record's searchable text in one field, `body`: a reply's `text`, a
  tool call's name, input and output, a finished turn's prompt and reply, a to-do list's items.
  An index that searches `body` reaches them all, where one that searched `text` reached about a
  seventh of the records. It is scrubbed as the other fields are and leaves out what `redact.drop`
  drops (no tool output in it while `tool_output` is dropped). The Elasticsearch example through
  Vector maps it as text.
- A recording sink can start `from: "start"`: an agent it has no cursor for is read from the
  beginning of its timeline, as far back as the daemon holds it, so a search index made today holds
  yesterday's work. It is read a few agents at a time, and waits while the sink is far behind. A
  sink without `from` starts at each agent's end, as before. Archived agents are left out.
- Reef's recording tells each sink when an agent is deleted: a `forget` record, sent whatever the
  sink's `kinds` say, after which the sink's cursor for it goes. A daemon says `remove` for an
  archived agent as well as a deleted one, so Reef asks the daemon for the agent by id, and only
  one it no longer has is forgotten; archiving sends nothing. A deletion Reef missed, because the
  host was down or Reef was off, is caught up when Reef connects to the host.
- Recording has an `http` sink: Reef POSTs each batch of `reef-sink/1` to a URL, with the token
  from the environment variable `token_env` names as `Authorization: Bearer`, for a plugin that is
  not on Reef's machine. Any `2xx` is the ack; a `429` or `503` with `Retry-After` is a retry; any
  other answer is logged and tried again after a pause that grows to a minute, and nothing is
  dropped. See docs/reef/record.md.

### Changed

- **Hosts slides in as a pane** over any layout, as Settings does, sized for its list, instead of
  taking over the Paseo layout's whole screen with its buttons far from the hosts' names.

- Skiff's views go round: the map, the current conversation (the one last opened, from the map or
  the list), the list, and back to the map. A swipe left goes on round and a swipe right goes back
  round, so a swipe left on the map reopens the current conversation, one on the list goes to the
  map, and a swipe right on the list reopens the conversation. With no conversation opened yet,
  or its agent gone from the map, it is the map and the list. A trackpad's two-finger swipe does
  the same. In a lane a swipe right still goes back, and a conversation's back button still goes
  back to where it was opened from.
- Skiff puts the filters panel away while a conversation is open, however it was opened, and
  brings it back with the map or the list, which its filters are for.
- The docked History's Grep box and Sort sit in its header row, beside the count, rather than in
  a row of their own under it, so the list starts a row higher.
- Builds between releases call themselves `0.2.0-internal-<commit>` (`crusteo --version`, About, the
  settings screen, `burrow --version` and `reef --version`) rather than the last release's version
  with the commit beside it; a release still says `0.2.0 (<commit>)`. A Windows build from a
  checkout whose git directory Windows' git cannot open (a worktree made from WSL) now finds its
  commit from git's files rather than saying "unknown".
- Such a build of Burrow tells clients it is `0.2.0-internal-<commit>-burrow`, so `burrow status`,
  Reef's Hosts screen and Paseo's apps can tell two of them apart; they all said
  `0.2.0-internal-burrow`. A release still says `0.2.0-burrow`.

### Fixed

- **A scrolling box inside a conversation scrolls alone.** The wheel over a tool's details, or
  any box with its own scroll inside a conversation or a lane, moved the box and the
  conversation (or the lane) together. Now the box scrolls until it reaches its end, and only
  then does the conversation or lane behind it, as in a browser.

- **Burrow no longer signs Claude out.** Its model check (at start, and hourly) killed `claude`
  the moment it had listed its models. A CLI that starts after its sign-in has expired renews it
  first, and one killed mid-renewal left the old refresh token spent and the new one unsaved:
  every Claude agent on the host then failed with "OAuth session expired and could not be
  refreshed" until someone signed in again. It struck hosts where no agent had run for longer
  than a sign-in lasts, where the check was the first to renew it. The check now closes the CLI's
  input and lets it exit by itself, which takes a third of a second; it is killed only if it is
  still running a minute later.
- **Burrow listens as soon as it starts**, and finds its providers meanwhile. It used to listen
  only once every provider had said what it offers, which takes over 30 seconds on a host where
  one is slow (Antigravity timing out, pi still loading its models), so an upgrade that waited 30
  seconds for the port put the old binary back though the new one was fine. Each provider now
  joins the providers snapshot as it is found, pushed to `providers_snapshot_update` subscribers.
  Creating an agent, sending to one, or changing its mode, model or thinking while its provider
  is still being found waits for it rather than failing. `burrow status` and
  `daemon.get_status` say "not looked for yet" for a provider not reached yet.
- The macOS upgrade script (`upgrade-macos.sh`) gives a started Burrow 90 seconds to listen
  before it puts `burrow.prev` back (`BURROW_LISTEN_WAIT_SECONDS` to change it), and its log says
  how long it took.
- A recording sink's cursor never goes back when another sink, further behind, makes Reef read an
  agent again from its own place; it could be put back and sent records it had had. A turn's
  summary is also no longer sent again to a sink that is past the turn.
- A finish notice, `burrow send` and a schedule run report the end of the turn they started or
  joined, with that turn's reply. Before, they waited for the agent to go idle, so when another
  prompt started a turn straight after, they could report that turn and its reply instead.

- Burrow keeps serving when its standard output and error go away, as when it was started from a
  terminal that has since closed. Each log line it could not write made the logging library
  report the failure on stderr, which panicked once stderr was gone too: every new connection
  died on its first log line (Paseo's CLI saw "Transport closed (code 1006)") while the daemon
  and its agents kept running. A line that cannot be written is now dropped. Its log also has no
  colour codes when it goes to a file.
- An Antigravity agent's finished reply no longer ends in a "[System Error]" its run did not
  have. agy can end a turn whose reply has already come with an ERROR result carrying an old
  error (a 5 minute stream timeout reported after an 80 second turn its own transcript marks
  DONE). Burrow now keeps such a turn as completed, with agy's error as a separate note; an
  ERROR before the reply still fails the turn. A failed turn's "[System Error]" is a message of
  its own, so it no longer runs on from the reply's last line.

### Security

- Burrow's agent tools (its MCP server) no longer serve a client with no token. A request without
  one was a "top-level client" with the full tools, so any program on the host that found the
  loopback port could create and prompt agents. Such a client now sends the token Burrow writes to
  `~/.burrow/mcp-token` (readable by its user alone, kept across restarts) as `Authorization:
  Bearer`; `burrow mcp-bridge`, given an address and no token, reads it. Agents are unaffected:
  every provider hands each its own token, and none of Paseo's apps or CLI uses this server.
  `--mcp-tokenless` (`BURROW_MCP_TOKENLESS=1`) accepts a client with no token again, for a script
  not yet changed.
- Reef's `/api/hosts` and `/api/labels` take the device token in an `Authorization: Bearer` header,
  and the desktop in reef mode sends it there, so it no longer goes in a URL that a proxy's or
  Reef's own log keeps. `?t=` is still read on them for a desktop from before this, and a desktop
  asks again with it of a Reef that answers its header with a 401. `/image/` keeps `?t=`, as an
  `<img>` cannot send a header.

## [0.1.0-beta.6] - 2026-11-06

### Added

- Skiff shows which agents finished a turn you haven't looked at: a blue dot on their rows and
  boxes and a blue ring on their map tiles. "Unseen" is the host's "ready to review", so it is
  the same everywhere: opening an agent in Skiff marks it seen for crusteo too, and focusing its
  prompt in crusteo marks it seen for Skiff. A turn that ends while you have it open in Skiff is
  seen too.
- Skiff's list: every agent in one flat list over the map, looked at as Unseen (blocked agents
  first, then the unseen), Most recent or Blocked, through the same filters as the map. It comes
  in with the Map/List switch, a swipe left on the map, the handle on the map's right edge, a
  sideways two-finger trackpad swipe or L, and goes with the same the other way, Back or Esc. An
  agent opened from it comes back to it.
- Skiff shows subagents (agents another agent made through its agent tools), which it used to
  leave out: on the map and in the list, each with "↳ <parent>" under its name, a tap on which
  opens the parent.
- Skiff's agent details: a tap on the left of a conversation's header (its name and the lines
  under it) opens what the agent runs on (provider, model, effort, mode, how full its context
  is), where (host, workspace, project, its directory to copy), whose it is and the subagents it
  made (each opens with a tap), when it was made, last active, how long it has been working or
  its last turn took, its last error, its labels and bell, and its id to copy. The header shows
  the agent's state as a dot before its name instead of a word, and ↳ before its host when it
  is a subagent.
- A tap on Skiff's boat opens About: a line on what Skiff is, the Reef it talks to (its version and
  commit, its address), how many hosts are online and agents on the map, and the keys and
  gestures.

### Changed

- crusteo's History docks at the window's right instead of sliding in over the layout: the
  History button (or Ctrl+Shift+H, ⇧⌘H on a Mac) shows it beside whatever layout is up, which
  keeps scrolling on its own, until the button is pressed again. Its left edge drags its width.
  Both are kept across restarts. The counts' lists ("56 ready to review") still slide in.
  A click on an agent in the docked History shows it in the layout already up, which it does
  not leave: Fleet marks its card and scrolls to its host and to it, Board marks its
  workspace's card and scrolls to it, Lanes reveals its card and Paseo opens its tab. The row
  picked stays marked. Its rows name hosts as the rest of crusteo does, not by their ids.
- Skiff has one bar on top: its new boat icon (also the browser tab's), the host dots, the
  Map/List switch with the count of agents waiting on you, usage, the view's options, + and
  Settings. The Needs you and Agents tabs and the History button are gone: the list does what
  they did. The map's filters, grouping, bands and key are under the options button, and the
  filters apply to the list too.

### Fixed

- Paseo's desktop app connects to Burrow again. Burrow refused its WebSocket because of the
  origin it sends, `paseo://app`, which Paseo's own daemon always accepts; the app showed
  "Transport closed (code 1006)" or kept reconnecting. Burrow now accepts the origins Paseo's
  daemon does without being told: `paseo://app`, `https://app.paseo.sh`, and
  `http://localhost:<port>` and `http://127.0.0.1:<port>` on its own port.
- In Lanes, a band's name and its buttons (move, collapse, stop banding) stay in sight as you
  scroll along a band wider than the window: the name at the left of the part of the band in
  view and the buttons at its right, back at the band's own ends once those are in view. They
  used to sit on the band's first lane, and scrolled away with it.
- Text in a Skiff conversation can be selected and copied again (a long press on a phone): it
  opens over the map now, which turns selection off so a drag pans. Thoughts and tool calls can
  be selected too, their rows and what they unfold to; selecting is not a tap that folds them.
  While text is selected the conversation waits to redraw (a working agent's updates come once
  you let go), so the selection stays, and a swipe does not start.
- On Skiff's map, spreading two fingers (or a trackpad pinch) over an agent's box in a lane opens
  it again, and a closing conversation shrinks back into its box rather than into a corner.
- Archiving a workspace is saved before Burrow answers and before it removes the worktree, so
  a restart no longer brings the workspace back. A Burrow that has shut down saves nothing
  more, so a worktree setup still finishing cannot overwrite what the next start saved. On
  Windows a save waits out a file that a virus scanner or indexer holds open. A save that fails
  is tried again, and shutting down reports what could not be saved instead of only logging it.

## [0.1.0-beta.5] - 2026-11-06

### Added

- Text selected in a conversation takes the keyboard, and one blinking caret shows where keys
  go. Shift with the arrows, Home and End moves the selection's end (Ctrl, or Option on a Mac,
  a word at a time), within its turn; Ctrl/Cmd+A selects the turn, and Esc clears it and goes
  back to the message box. Typing or pasting goes back to the message box too. The selection
  that doesn't have the keyboard, in the conversation or the message box, stays in grey.
- Reef records the fleet: with `record.json` in its data dir it follows every agent and sends
  each prompt, reply, thought, tool call and finished turn, as `fleet-event/1` records scrubbed
  of keys, tokens and email addresses, to any number of sinks. A sink is a file a day of JSON
  lines, or a program Reef starts and feeds over stdin: one that acknowledges each batch
  (`reef-sink/1`), or any tool that reads JSON lines, such as Vector, which reaches
  Elasticsearch, S3 and R2, Kafka, Loki and more. Each sink has a cursor per agent, so after the
  sink, the store behind it or Reef itself was down, recording resumes from the daemon's
  timeline where it stopped. The file is read again on every change; `reef --demo --data-dir`
  records the demo fleet. See `docs/reef/record.md`; `packaging/reef/record/` has Vector into
  Elasticsearch, in Docker.
- Skiff's map can raise a label to a band, as crusteo's Lanes does: its agents sit together in
  one framed cell under the label's name, split into lanes by their other labels ("just <label>"
  for those with none), instead of in those labels' own lanes. Filters has a Bands choice that
  raises any label or lowers a raised one; a lane's heading has "Raise to band", and a band's
  lanes "Lower band". Bands are kept on the device, like its other map choices. Each band is a
  section of the map of its own, above the other lanes (beside them on a wide screen), and no
  lane is packed thinner than its name and a tile where the map has room.
- Skiff: History, every agent with the latest activity first, from a History button at the
  right of the tabs (after Filters) or a swipe left from a conversation. Its order holds still for five seconds at a time, so a row stays where it was while you
  reach for it: a line under the heading fills while a re-sort is coming, stops while you touch
  the list, and sorts now when tapped; rows slide to their new places.
- Skiff's map tiles show how fresh each agent is as well as its state: each tile is split on
  the diagonal, its state colour above and, below, white for just now darkening to black at two
  weeks on a log scale (a week is nearly black). A key in a strip above the map explains it; ×
  hides it and the new help button (?) beside Settings brings it back. Idle tiles are a muted
  blue rather than grey, to stand apart from the grey of age, and in the light theme the map's
  lanes are a stone grey, so the white of a fresh tile shows.

### Changed

- Skiff's map: a group opened from the map is a grid of boxes, two across on a phone, the most
  recently active agent first (top left), strictly by activity. Each box has the agent's name,
  how it is and since when ("Done · 3m"), and its host, in its tile's state colour with its age
  along the bottom; one waiting on you has an amber outline. The boxes hold their order as
  Recent's rows do: they move once the line under the group's heading has filled, never under a
  finger, and tapping the line sorts now (one shared implementation for both).
- The map's group names sit on a strip of the label's colour, dark text in light mode and light
  in dark, with the count beside them; a name too long for its group wraps to two lines instead
  of being cut short.
- Skiff: a swipe right from the map's open card goes all the way out to the whole map, rather
  than to its lane, and the agent's tile pulses to show where it was.
- Lanes: a card's last line keeps how long ago its agent was active at its right edge when it
  shows a status ("Finished", "Needs permission") or the agent's last reply, rather than losing
  it.

### Fixed

- Burrow: a prompt to a Claude agent no longer ends its turn at once, with a "finished"
  notification in crusteo and Skiff as it starts and the work then shown as a turn of its own.
  When a background task's notification woke Claude Code just as the prompt arrived, the
  notification's query ran first and its result was taken for the prompt's. Burrow now starts
  Claude with `--replay-user-messages` and follows the prompt through Claude's queue
  (`command_lifecycle`), so only the prompt's own result ends its turn.
- The Reef and Burrow archives for macOS and Linux build again: the packaging script copied
  `packaging/<component>/` with `install`, which stopped at `packaging/reef/record/`, the
  Vector example. Subfolders are copied now, and the Windows zip has the example's files too
  rather than an empty folder.
- Skiff no longer shows another agent's thinking. A thought's text, once opened, was kept by
  its id alone, and every agent's timeline numbers its thoughts the same way (`thought_1`,
  `thought_2`, ...), so opening a second agent showed the first one's thought under the same
  number. Opened details now belong to the open agent and are dropped when another opens, and a
  thought opened while it was still streaming is read again once it has grown. Reef's demo fleet
  gives each agent a thought of its own.
- Burrow no longer offers a provider that cannot run. An ACP agent whose probe has never
  succeeded since Burrow started, such as Gemini's CLI signed in with a personal Google account
  ("This client is no longer supported for Gemini Code Assist for individuals"), is listed as
  `error` with that reason: crusteo's New agent dialog leaves it out, Skiff names it under "Not
  ready here" with the reason, and creating an agent on it is refused at once instead of failing
  at its first prompt. A provider that has probed well once stays offered through later
  failures. A CLI that cannot even start no longer leaves its provider "loading" for good.
- Burrow: `/clear` on a Claude agent empties its context meter, rather than leaving the cleared
  conversation's size until the next reply.
- Burrow: a message that interrupts a busy Claude agent (as another agent's send does) no longer
  shows a `[System Error] … error_during_execution` and marks the new turn failed while the agent
  works on. That error was the interrupted turn's own aborted result, arriving after the new
  prompt; it is now dropped.
- Burrow no longer fills the temporary directory with OpenCode's native library. Burrow ran every
  provider's CLI for its `--version` each 5 minutes, and OpenCode, built with Bun, unpacks a 4 MB
  library into `/tmp` at each launch and never removes it: about 2 GB a day, in memory where
  `/tmp` is a RAM disk. A CLI is now run for its version only when its file changed, and
  OpenCode's probes and sessions unpack into Burrow's home (`tmp/bun`), where each probe clears
  copies over an hour old.
- Ctrl/Cmd+C after selecting text in a conversation copies it, rather than the message box's
  selection, or nothing, over the clipboard.

## [0.1.0-beta.4] - 2026-10-31

### Added

- Burrow gives Claude, Codex, pi, Cursor, OpenCode, Gemini and Antigravity agents Paseo's MCP
  tools (`mcp__paseo__create_agent`, `send_agent_prompt`, `create_heartbeat`, `list_agents`, …), 32
  of Paseo's 40, with Paseo 0.14's own catalogue of names, descriptions and schemas. The server
  listens only on loopback and knows each agent by a token of its own. An agent that makes or
  prompts another is told when that one finishes, errors or needs permission, as under Paseo.
  ACP agents get the tools too, which Paseo does not give them: over HTTP when the agent takes
  that, else through `burrow mcp-bridge` on its stdio. pi gets them from a small extension for
  that session only, leaving its `mcp.json` alone. Antigravity gets them from a `burrow` plugin
  Burrow keeps in `~/.gemini/config/plugins`, which has no tools when `agy` runs outside Burrow.
  Their MCP calls show as the tool they call ("List hosts"), not as "Other" or "call_mcp_tool".
- Burrow runs OpenCode (`opencode acp`) and Gemini CLI (`gemini --acp`) agents over the Agent
  Client Protocol, through the client that runs Cursor's: models and modes from the agent, tool
  calls and permissions. `--opencode-bin`/`--no-opencode` and `--gemini-bin`/`--no-gemini` choose
  them.
- A History button in the title bar (Ctrl/Cmd+Shift+H): every agent in one list, the latest
  change first, in the rows the state counts' lists use, each with its state and what it is
  about. It slides in from the edge nearest the button, or the right for the key.
- Lanes' one-line rows, under an open card and wherever cards show as one line, end with how long
  ago their agent last did something ("5h ago"), as a conversation's turns do.
- Burrow sends Paseo's notifications: when an agent finishes or needs permission, the one Paseo
  app that is in use is told to show a notification (`shouldNotify`, from its
  `client_heartbeat`s), and with no app in use, phones that registered get a push through Expo,
  as from Paseo's daemon; an app looking at that agent gets neither. Push tokens are leased for 48
  hours, dropped when Expo or the phone says so (`push.unregister.request`), kept in
  `push-tokens.json` in Paseo's format, and brought over by `import-paseo`. `--push-url` and
  `--no-push` change where they go.
- Burrow runs Paseo's schedules: `paseo schedule create/ls/inspect/logs/pause/resume/update/
  run-once/delete` and an agent's own `paseo heartbeat` work against it. A schedule sends its
  prompt every N minutes or on a five-field cron in any time zone, to an agent (as a system
  notice, shown as a heartbeat in its timeline) or to a new agent in a new workspace each time,
  archived after. Each slot runs once, a busy agent skips it, run limits and expiry end it, and
  so does archiving its agent. Schedules are kept in Paseo's format, and `import-paseo` brings
  Paseo's over.

### Changed

- Settings slides in as a pane over whatever layout is showing, instead of switching to the Paseo
  layout's Settings screen; closing it (Escape, ×, or a click outside) leaves the layout as it
  was. Opened from the Paseo sidebar it comes in from the left, from the menu or Ctrl/Cmd+, from
  the right. Its changes still apply as they are made, visible behind it.
- Usage bars keep what is left at the right, so use drains them from the left.

## [0.1.0-beta.3] - 2026-10-29

### Added

- Lanes can show any label as a band: from a lane header's right-click menu, the label's agents'
  lanes gather under a strip in its colour, split by their other labels, with "just *label*"
  for agents that have only that one. Each band moves as a unit, collapses into one tab, and can
  be put back to plain lanes from its strip. The label picker lists banded labels first.
- Skiff groups by combination, as crusteo's Combinations lanes do: each agent is in one group
  under all its labels ("Billing + infra"), so the map and the board show it once.
- A conversation shows when each step began (an agent's message and the tool calls under it)
  at the right of the step's last line, so it costs no height. A turn's last step leaves it to
  the turn's footer.
- Skiff shows how full an open agent's context is at the end of the line under its title
  ("Claude · Opus 5.5 · High · 42% context"), amber from 80% and red from 90%. crusteo's
  composer colours its "% context" the same way.
- Burrow serves whole-turn timeline pages (`wholeTurnTimeline`), which Paseo 0.14's app asks for
  to fold finished turns into summaries: a page of history never starts or ends partway into a
  turn.
- Burrow stops the CLI of an agent that has been idle for an hour, as Paseo 0.14 does, and the
  agent's next prompt resumes its session in a new one. An agent keeps its CLI while a turn,
  a question, a busy subagent or an ACP agent's terminal is still running.
- `upgrade-macos.sh` in Burrow's examples upgrades Burrow on a Mac from anywhere, an agent Burrow
  runs included: a one-off launchd job waits until no agent is mid-turn, swaps the binary (keeping
  `burrow.prev`, and putting it back if the new one does not listen) and signs it with your
  certificate. Signing with the same certificate and identifier keeps macOS's Local Network
  access across upgrades; an ad-hoc build is a new program to macOS, and its agents lose the LAN
  and VPN until access is allowed again. The install guide explains it.

### Changed

- Lane headers are a quarter shorter: a lane's state counts sit at the right end of its hosts'
  row instead of a row of their own, and the header's padding above and below is tighter. The
  host chips give way to the counts, from two chips to one to "N hosts", each naming its hosts
  on hover.
- Skiff's conversation header splits in two: the title and the two lines under it on the left,
  and on the right the agent's buttons, larger, with its labels beneath them. When the labels
  don't all fit, a chevron opens a full-width row with every one.
- Burrow starts Claude Code as `CLAUDE_CODE_ENTRYPOINT=Burrow` rather than `sdk-ts`, and clears
  the variables of a Claude session it was started from, as Paseo 0.14 does for itself. Paseo
  made the change because `sdk-ts` sessions used up subscription limits faster.
- Paseo 0.14.0-beta.2's CLI is checked against Burrow: every agent command works, as with 0.12
  and 0.13.
- Burrow folds timeline history as Paseo does: a tool call's updates are one entry, and so are
  an assistant message's or a reasoning block's chunks. A page of 40 now holds 40 of those
  rather than 40 raw rows, and a whole timeline (what `paseo logs` and `paseo wait` read) comes
  as a quarter to a third as many entries and about a third fewer bytes. Pages match Paseo
  0.14's, checked against its own code on real timelines. `projection: "canonical"` still
  gets one entry per row.

- A usage gauge's menu in crusteo, and each account in Skiff's usage panel, is a table: a
  heading per group of limits ("Gemini Models", "Fable", "All models"), a line per period
  ("weekly", "5h", "session") with what is left as a bar and a number, when it resets and its
  pace ("1.8× room", "1.6× too fast"), and a dot on the window the dial shows. The models a
  group covers, which usage feeds list with each limit, show on hover in crusteo and are left
  out of Skiff.
- The pace dials stretch their room side up to 99× on a log scale, so 10× and 30× to spare
  read apart; the too-fast side still stops at 10×.

### Fixed

- Sending a prompt in Skiff scrolls the conversation to the end, even if you'd scrolled up to
  read. The keyboard opening, the composer growing or an image loading no longer leave the end
  of the conversation out of sight.
- Skiff no longer shows the previous agent's conversation, thoughts included, under the title of
  the one just opened while that one loads. From a slow host it could read as the new agent's
  for seconds.
- Burrow's agents get what Paseo gives its agents: `PASEO_AGENT_ID`, `PASEO_AGENT_CWD`, and
  `PASEO_HOST` at Burrow's own address. Without them a `paseo` command run inside an agent said
  "Daemon is not running", a message one agent sent another arrived from nobody and cancelled the
  other's turn if it was busy, and `paseo run` made unparented agents in new workspaces.
  `paseo run --env` is applied too.
- A Burrow that has replaced Paseo on its port holds Paseo's daemon lock (`~/.paseo/paseo.pid`),
  so Paseo's CLI without `--host` (in a shell, a cron job, an agent's own script) finds it, and
  `paseo daemon start` no longer offers to start a second daemon. Never over a running Paseo's
  lock; `--no-paseo-lock` turns it off.
- Ending an agent's CLI ends its process tree and group, `SIGTERM` then `SIGKILL`, as Paseo does:
  its MCP servers, running tools and background tasks used to outlive it. Burrow ends its agents'
  CLIs before it exits.
- `paseo status`, `paseo daemon status`, `paseo provider models`, `paseo provider diagnostic`,
  `paseo daemon pair` (relay pairing off) and `paseo agent update --thinking` work against Burrow.
  Models in the providers snapshot carry their provider, as Paseo's schema requires.
- Providers no longer say they support MCP servers that Burrow does not pass on.
- `burrow import-paseo` gives a Burrow that has no server id yet Paseo's, so clients see the same
  host after the switch. It used to leave that to a manual copy; a Burrow first started without
  one made its own.
- A Codex agent's first message after Codex updated itself no longer fails with "Failed to resume
  Codex thread …: already has an active writer". Burrow restarts an idle agent on the new CLI at
  its next message; it now waits for the old CLI to let go of the thread first, and tries a
  resume that still finds the thread busy again a few times over about four seconds. A thread
  that stays open elsewhere (the Codex app, another daemon) fails the message with that reason.
- A Codex or Gemini account that a usage feed names one way ("personal") and a daemon another
  (its email) no longer shows two gauges when the two read it either side of a reset. The feed's
  `account_fingerprint` is matched against the one the daemon's email gives; until now only the
  numbers could match them, and those differ until both have read the reset.

## [0.1.0-beta.2] - 2026-10-27

### Added

- Burrow's `--listen` can be given more than once (or `BURROW_LISTEN` comma-separated), so it can
  serve loopback and a VPN's address and nothing else. An address that cannot be bound yet, such
  as a VPN's just after boot, is tried again every few seconds until it can.
- Images in a reply open full size on a click in crusteo, as a prompt's do, read from the host
  when it keeps the file.
- Skiff shows the images in an agent's replies, and a prompt's images sent from another client
  or loaded from history: Reef reads the files a Burrow keeps a prompt's images in, and the files
  a reply's images name, from the host. A tap opens one full size. Only files a conversation
  names are read, never a path a phone gives.

### Changed

- An image pasted into crusteo's composer is sent at most 2000 px on its longest side, as Skiff
  sends them, and as a JPEG when a PNG would be over 8 MB, so other clients can read it back
  from the daemon's copy.
- `burrow import-paseo` brings over the agents of every provider Burrow runs, not just Claude's:
  Codex, Cursor, pi and Antigravity agents keep their sessions, which their next prompt resumes,
  and Codex and pi agents their conversations too (Codex's read through `codex app-server`).
  Only OpenCode and custom ACP agents are left in `~/.paseo`. Run it again on a host that has
  switched to bring the rest over; what is already in Burrow stays as it is.

### Fixed

- An agent can message another agent on a Burrow host with Paseo 0.12's CLI (`paseo send` from
  inside an agent), which refused with "Update the Paseo host to send messages with agent
  provenance". Burrow takes the sender (`sourceAgentId`) as Paseo does: the agent gets the
  message in Paseo's envelope naming the sender, and the conversation shows it as from that
  agent. A child agent's first prompt from `paseo run` is shown the same way.
- Paseo's CLI commands that wait work against Burrow: `paseo send` (unless `--no-wait`),
  `paseo run` and `paseo wait` asked for `wait_for_finish_request`, which Burrow did not answer,
  so they failed right after sending. Burrow answers as Paseo does: when the turn ends, the agent
  asks for a permission, or the wait times out. `paseo delete --all` / `--cwd` (the agent
  history), `paseo detach`, and a send's `sessionMode` (Paseo 0.13) work too.
- Paseo's 0.13 app against a Burrow host: its sidebar's created and last-prompt sorts work (the
  app turned them off for every host when one lacked them), and its workspace setup panel shows
  a setup's progress instead of "Update the host to view workspace setup details". Workspaces
  carry when they were made (an older one takes its first agent's time), their agents' latest
  prompt, and their setup's status.
- Paseo's app could not start an agent on a Burrow host: its tool and model pickers stayed on
  "Loading..." because Burrow did not advertise `providersSnapshot`, which it already served.
- `paseo ls -a` (and any read asking for archived agents) now lists a Burrow's archived agents.
- `docs/burrow/compatibility.md` sets out how Burrow and Paseo work together in each direction,
  which versions were checked and how; `scripts/paseo-cli-compat.sh` runs Paseo's own CLI against
  a Burrow and reports each command.
- The open card's bar in Lanes, and a popped-out window's, always show the host: a long
  workspace name is cut short instead of pushing the host out of sight.
- Skiff: a thought's details wrap as prose instead of running off to the right.
- A tall image in a prompt, such as a phone screenshot, no longer draws down over the messages
  below it; it fits its thumbnail, and clicking anywhere on it opens it full size. The same goes
  for the composer's thumbnails.

## [0.1.0-beta.1] - 2026-10-26

### Added

- **New agent is one centered dialog**, wherever it starts: a lane's or a workspace's +, the
  workspace menus, the Paseo layout's tab row, Ctrl/Cmd+T and the usage chip. In Skiff's order:
  where it works (a workspace on a host, a new workspace, or a **new project**, found and added
  right there), the tool, model, mode and thinking, the agent's own labels in reef mode, and the
  first message (images can be pasted). Enter creates; Esc closes and keeps what was typed for
  next time. What an agent was made with on a host starts the next one there. It replaces the
  draft card in Lanes and the New Agent tab in the Paseo layout.
- **Burrow picks up CLI upgrades and new models without a restart.** It checks each coding
  agent's CLI version every 5 minutes, probes again for new models every hour and when a client
  asks (`refresh_providers_snapshot_request`), and tells clients what changed. New agents use the
  new CLI, and an idle agent switches to it at its next prompt.
- **Pop out** an open Lanes card into a window of its own (the button left of Focus on its bar):
  the conversation and its composer, in a window you can move, resize, snap beside another
  (Win+Left / Win+Right) or put on another screen. It has crusteo's own title bar: the agent's
  state and title (click the title to rename it), its workspace and host, its labels, a button
  that puts the card back in its lane, and its colour. The bar takes the colour of the agent's
  first label's lane, or one you pick from the colour dot (the open card's bar in Lanes then
  matches); the button beside it goes back to the label's. Each agent's window reopens where it
  was last. While it's out, its card in the lane is marked, and clicking it brings the window
  forward.
- **Labels belong to agents** with a Reef. Reef keeps the fleet's labels: each has an id that
  never changes, a name and a colour, made once from the labels your hosts already have (where
  hosts colour one differently, most hosts win), and labels made later on any host join it. An
  agent's own labels travel with it, on its host, so two agents in one workspace can be labelled
  differently; an agent without its own still shows its workspace's labels, as before. On the
  phone, an agent's Labels panel changes that agent alone, and a new agent starts with the labels
  the agents in its workspace share. A desktop on a Reef places agents in Lanes by their own
  labels: a card's label picker changes that agent, a workspace box's changes the agents in that
  box, and a draft started in a label's lane makes an agent with that label. The label filter
  and find work by agent too. Paseo's apps keep showing workspace labels, untouched.
- **Add project** and a real **New workspace**, in the Lanes draft composer and on the Paseo
  layout's New workspace screen. Add project (the Project picker's "Add project…", the sidebar's
  footer and empty state, or the command palette) picks a host, then searches that host's folders
  as you type: a name searches its home, a path such as `~/code/` lists what is inside; arrows pick,
  Tab looks inside, Enter adds. A folder that is not a git repository is added too, as Paseo adds
  it, and its workspaces open in the folder until `git init` is run there. New workspace chooses
  the project (on its own host, never simply the first one), Folder or Worktree, the branch (one
  you type, an existing one to check out, or, left blank, one named after the first prompt), and
  what the worktree starts from: the default branch, a branch, or an open pull or merge request on
  hosts that list them. A line under it says what will be made, such as "New worktree on new branch
  feat/x from origin/main on devbox". The workspace and its first agent are made together; a
  blank prompt makes the workspace alone. Each project remembers how its last workspace was made.
  A branch you name stays as named, where Paseo would rename it after the first agent's work.
  Problems show in the draft, which keeps what was typed; when the workspace is made but its agent
  fails, the draft stays, in the new workspace, and Enter tries the agent again. Hosts without
  Paseo's project and worktree requests get the folder workspace and a typed path. Drafts say
  "Host offline" rather than "Loading providers…" for a host that is gone.
- **Remove project**, from the sidebar project row's menu (its "⋮" or a right-click), the
  right-click menu of a Lanes lane grouped by project, or the command palette ("Remove project app
  (devbox)"), on hosts that can remove projects. It removes one host's project: an entry merged
  across hosts offers "Remove from devbox…" per host. A dialog says what will happen: the project
  leaves that host's list, its open workspaces are archived with their agents, and files,
  worktrees and branches stay on disk. While an agent in it is working or waiting for input, the
  dialog names them and asks to stop or archive them first, where Paseo would stop them. It also
  waits while the host is offline or still loading its workspaces and agents, after a reconnect
  too, so an agent that started meanwhile is not missed. A host's refusal shows in the dialog; the
  project leaves every view when the host says it is gone.
- `burrow` removes projects as Paseo does (`project.remove.request`, `projectRemove`): the
  project's open workspaces are archived with their agents, nothing on disk is touched, and the
  project is forgotten for good, so projects left over from testing no longer need deleting from
  `projects.json` by hand.
- `burrow` adds projects and makes workspaces as Paseo 0.12 does: projects git or not, with
  Paseo's project keys; workspaces for a folder or a new git worktree, checking out a branch or
  branching off a starting ref, with an initial agent; agents made with git options; `paseo.json`
  setup scripts; the folder search and the starting branches a new-project or new-workspace form
  reads; and archiving a workspace, which removes its worktree. Worktrees go in
  `<home>/worktrees/<project hash>/<slug>`. Pull requests cannot be checked out yet.
- The title bar's counts ("56 ready to review", "1 working", and the others) open a list of those
  agents, sliding in from the right under the title bar, the latest change first. Each row shows
  the agent, its host, workspace and model, how long ago it changed, and what it is about: the
  question or permission it waits on, the error it failed with, or the first line of its last
  reply. A click on a row opens the agent as a notification's click does. The list itself only
  reads, so it marks nothing as reviewed. Click the count again, press Escape or click outside to
  close it; **Show on board** singles the agents out on the Lanes board, as a click on the count
  used to.
- Conversations show images a daemon keeps as files: the image an agent's tool returned, which
  Paseo saves and names in its reply, and the images another client attached to a prompt, from a
  daemon that keeps them. Paseo keeps only a prompt's text, so those cannot be shown from a Paseo
  host, in the Paseo apps either. Each image is read from its host when its message comes into
  view, kept in memory, and shown as a placeholder while it loads or if the host cannot send it.
  A click on a prompt's image, including one sent from Crusteo, opens it full size.
- `burrow` keeps the images attached to a prompt, in its state folder, and serves them back, so
  Crusteo shows them whichever client sent them. Paseo's apps still show only the sender's.
- Conversations, on the desktop and in `reef`, show who sent a message when one agent
  messages another (Paseo 0.12): "From planner" and the message's first line, on the one-line row
  that was "Agent message"; a notice about another agent reads as a status line, such as "worker
  finished" and the first line of its reply. A message to another agent reads "To worker" and the
  prompt's first line. Clicking or tapping the agent's name opens it. Paseo's own tools are labelled
  as Paseo labels them ("Check agent", "Create terminal"), and prompts that still carry Paseo's
  agent-message tags, as replayed histories do, show the same way.
- Crusteo and `reef` show Paseo 0.12's background workspaces and their agents, which a 0.12
  daemon otherwise leaves out, tagged "background". Grouped by label, they have their own
  Background lane in Lanes, and Background group in Reef's list, board and map, after
  Unlabelled and only there, not also under their labels. The label filter has Background (and,
  in Lanes, Unlabelled) after the labels. "Show background" (on by default) hides them in every
  view, Background lane and choice included: in Crusteo it is in the sidebar's display menu, at
  the foot of the Lanes label filter, and in Settings; in Reef it is a Reef-wide setting, and
  each phone can choose otherwise in Filters.
- `burrow` has background workspaces as Paseo 0.12 does: `workspace.create` and `agent.create`
  can make one, it is saved with the workspace, and it shows only to clients that ask for it.
- `reef` can create, delete and relabel agents from the phone. The + in the top bar opens a
  new-agent form: pick a host, one of its ready providers, a model, mode and thinking level, one
  of its workspaces or any directory, labels, and the first message; the page remembers your last
  choices on each host and opens the new agent's conversation. A conversation shows the agent's
  labels and can add or remove them (they are its workspace's labels, as in Crusteo), and can
  delete the agent for good as well as archive it. Archive and delete now ask in the page's own
  confirmation sheet instead of the browser's dialog.
- `burrow`, an early version of Crusteo's own daemon. It runs next to Paseo's daemon, on its own
  port (6797) with its own state folder, and Crusteo, `reef` and the Paseo apps can connect
  to it. It runs Claude Code agents with your own `claude` install: start agents, send and steer
  messages, stop a turn, answer permission prompts and questions, and archive agents.
  Conversations survive a restart of the daemon without clients having to reload them.
- `burrow` also runs Codex agents with your own `codex` install, when it is on PATH: start them
  on any model Codex lists, approve or deny commands and file edits, answer its questions, steer
  or stop a turn, change mode, model and reasoning effort, and pick a conversation up again after
  the daemon restarts. `--codex-bin` names another binary and `--no-codex` turns it off.
- `burrow` also runs Antigravity agents with your own `agy` install, shown as `antigravity`
  with the models `agy models` lists, as Paseo 0.12 shows them. Agents start, answer, use tools,
  stop mid-turn, switch models and carry on after a restart. Antigravity cannot ask for
  permission when another app drives it, so every tool runs without asking, and each session
  says so. `--agy-bin` picks the binary and `--no-agy` turns it off.
- `burrow` also runs Cursor agents with your own `cursor-agent` install, over the Agent Client
  Protocol the way Paseo does: Cursor's models and modes, tool calls and plans, permission
  prompts, stopping a turn, and picking up the same Cursor session after a restart. `--cursor-bin`
  names another binary and `--no-cursor` turns it off. Other ACP agents can follow with little
  more than their command.
- `burrow` deletes agents and keeps workspace labels the way Paseo does, so deleting and
  relabelling agents from `reef`, and Crusteo's coloured label chips and label picker, work
  on Burrow hosts. Labels keep their colours, survive a restart, and can be renamed,
  recoloured and deleted from the Paseo apps.
- `burrow import-paseo` moves a host over from Paseo: it copies the Claude agents in `~/.paseo`
  into Burrow once, with their titles, labels and label colours, projects, workspaces and
  conversations, and their next message picks up the same Claude session. `--dry-run` shows what it would do, a second run
  adds nothing, and Paseo's own files are only read. Stop Burrow before running it.
- `burrow` also runs pi agents, with your own `pi` install and the models it is configured with:
  start agents, send and steer messages, change the model and thinking level, stop a turn, answer
  your pi extensions' questions, and pick the conversation back up after a restart. `--pi-bin`
  picks the binary and `--no-pi` turns pi off.
- Fleet and Board scroll and size their columns the way Lanes does: a column width pill with a
  slider and Fit columns, Cmd/Ctrl+wheel to resize, a plain wheel over the headers or Shift+wheel
  to scroll across, a middle-button pan or autoscroll, edge fades with a scrollbar on hover, and
  fades at the top and bottom of columns with more to scroll to. Each layout keeps its own width.
- Conversations fade at the top and bottom where there is more to scroll to, in every layout, and
  show an arrow back to the latest message while scrolled up from it.
- Your own messages can be selected and copied like the agent's replies, and have a copy button
  after the time they were sent. Copy buttons brighten under the pointer.
- `reef`, for running the fleet from a phone: an always-on process that keeps every host
  connected and serves a small mobile page with what needs you, the agent list, and any
  conversation. From the phone you can allow or deny permissions, answer questions, send messages
  (queued until a busy agent's turn ends, or steered in now), stop a turn and archive an agent, and
  get a notification when an agent's turn finishes, switchable per agent. The agent list groups by
  host, label, state or workspace, sorts with the most recently active first, and shows each
  agent's latest reply; on a wide screen the page shows the list and the conversation side by side,
  or a board of columns. Agents are grouped by label unless you choose otherwise, and labels show
  as chips in their colours, which also mark the groups, columns and map lanes. A Map tab shows
  every agent as a tile on a map shaped to your screen: pinch or tap into a lane to see its cards,
  and into a card to talk to that agent. Reply previews are plain text from the first line with
  words. The phone talks only to Reef, so it never holds the whole fleet. Phones sign in with a
  device token, or with none on a Reef started with `--open`, for networks where reaching it is lock
  enough. See `docs/reef/design.md`; `reef --demo` shows it with a made-up fleet.
- Reef: send images from the phone (the + in the composer, or paste), see images in a
  conversation's history (each fetched once, then kept by the browser), and add or remove hosts
  from Settings without a restart. Tables, lists, headings, italics and links in replies render. A
  big swipe right goes back a level. A lane's cards show agents waiting on you, then working ones,
  then the rest, newest first.
- Reef: account usage on the phone. The top bar shows the tightest account's pace dial, as
  crusteo's title bar does, and a tap opens every account with its plan, how much of each limit is
  used and when it resets, and a hint to use one before it resets. Reef asks the daemons for
  their usage reports itself, and `--usage <url>` adds a usage feed; phones never reach the feed.
  crusteo and Reef now read and merge usage with the same code, so they show the same
  accounts the same way.
- Reef: swiping back follows your finger: the conversation, card, lane or picture slides away to
  show what is under it, and goes if you let go past a third of the screen or flick, or springs
  back if not. The map stays on the lane you were in when the screen turns, and an open card hides
  the tabs.
- Releases ship `reef` and `burrow` beside the desktop app, each in an archive of its own
  for every platform: `reef-<version>-<target>` and `burrow-<version>-<target>`, static
  (musl) for Linux x86_64 and arm64, universal for macOS, and for Windows. Each archive has its
  install guide and example service files: a systemd unit for Reef with `hosts.json` and
  `reef-settings.json` examples, systemd user units for Burrow (through the login shell, or with
  the environment written out), and launchd agents for macOS. `SHA256SUMS.txt` covers them all.
- Install guides, `docs/reef/install.md` and `docs/burrow/install.md`: download, run as a service,
  upgrade and roll back; for Burrow also running next to Paseo, and replacing Paseo on a host
  with its server id and `burrow import-paseo`, and going back.
- Burrow runs on macOS: it has replaced Paseo on an Apple Silicon Mac through the launchd agent.
  The install guide now covers quitting Paseo's desktop app (which restarts its daemon) and its
  Login Item, the launchd steps for taking over 6767, and going back.
- `crusteo`, `reef` and `burrow` all have the release version, and print it with the
  commit they were built from in `--version` and in their first line of output. Burrow tells
  clients it is `<version>-burrow`.

### Changed

- Lanes: an open card goes to the top of its lane, outside its workspace's box, with its workspace
  and host in its bar. The lane's other cards line up under it, one line each and without
  workspace headers: those needing you first (a permission, a question, an error), then running
  ones, then the rest, newest first. Each row has its workspace in smaller text after its name;
  hover it for the host, model and folder too. The list shows
  a few rows and scrolls, with fades and a thin scrollbar; drag the open card's bottom edge to give
  it more room, double-click to put it back. Cards of the open card's workspace are outlined.
- Lanes and pop-out windows: hover an open card's workspace and host for the folder its agent
  works in and its branch, and click to copy the folder. A one-line row's hover shows the folder too.
- Lanes that hold more than they show have a thin scrollbar, always there while they do.
- A Lanes card's message box no longer keeps the transcript's prompt-index gutter on its left.
- Every saved host has an `id` in `hosts.json`, and what Crusteo remembers about a host (tabs, pins,
  card order, filters, how its last workspace was made) follows that id rather than its name. A host
  saved before takes its name as its id the first time, so nothing saved is lost; a host added
  later gets a generated one, so a new host with an old one's name starts fresh.
- New names: the daemon carapace is now **Burrow** (binary `burrow`, crates `burrow-*`), the hub
  crusteo-hub is now **Reef** (binary `reef`, crate `reef`), and the phone page it serves is
  **Skiff**; release archives, service files and install guides follow. What they left behind moves
  on first start: Burrow renames `~/.carapace` to `~/.burrow` (rewriting the paths in its records
  and reconnecting its worktrees), Reef renames its `hub` data folder to `reef-data` (not `reef`,
  the name of the binary beside it) and its `hub-*.json` files to `reef-*.json`, and Skiff moves a
  phone's saved token and choices, so hosts keep their identity and phones their tokens. For one release `CARAPACE_*` variables still work when the
  `BURROW_*` ones are not set, and `CRUSTEO_HUB_PAGE` when `REEF_PAGE` is not, each with a
  deprecation warning. The Paseo protocol and Skiff's protocol are unchanged. See "Upgrading from
  carapace" and "Upgrading from crusteo-hub" in the install guides.

### Fixed

- Reef reads a host's tools and models again as soon as the host says they changed (a CLI
  upgraded under its Burrow), so Skiff's new-agent form no longer shows them up to ten minutes
  old.
- Right-clicking a link in an agent's reply opens a menu to open it or copy its address.
- An agent a Paseo daemon had dropped could stay on the desktop (and in Reef) for good, and
  archiving or deleting it failed. The daemon numbers its changes for every client at once and
  doesn't push the ones another client's fetch finds, so following the numbers on pushes skipped
  them. Reconnecting now catches up from the last fetch, and such an agent goes then.
- A link to another agent in a conversation (who sent a message, or the agent a tool call acts
  on) could open, or take its title from, an agent with the same id on a different host, such as
  agents imported from Paseo into Burrow. It now looks only on the conversation's own host.
- A blank label, or the same label twice ("UX" and "ux"), from a daemon no longer shows as its own
  group; a blank one fell into "No label" in Reef.
- Reef: a hosts file with a host name that is empty, has a `/`, is over 64 characters or is used
  twice now stops Reef at start, naming the entry, instead of mixing up those hosts' agents.
- Reef: a turn stopped while its conversation was open did not count as ended until the agent
  list caught up, so messages queued behind it waited longer.
- Reef: a phone waking up could hold two connections to Reef and show each notification twice
  or more. Reconnecting no longer drops the open conversation or your place in it, and the
  composer's placeholder is no longer clipped.
- Reef: messages queued for a busy agent could stay stuck: if its turn ended while a message was
  still on its way, or a queued message was refused, the rest never went. They go now, a refused
  one stays at the front marked so you can retry or drop it, and a new message no longer jumps
  ahead of ones already waiting.
- Reef: images in a conversation did not load for a device token with a `+`, `/` or `=` in it.
- Reef: a web page elsewhere could reach a Reef through a DNS name it controlled. Reef now answers
  only to IP addresses, `localhost` and names given with `--host-name`; if you reach it by a DNS
  name (for example behind `tailscale serve`), pass that name.
- Replies from an agent that resumes on its own, as an orchestrator does, went without a time
  footer until the next message from you, which could be hours of replies later. Every turn now
  ends in its own footer; a turn of a single message shows when it was, without a duration.
- In a short conversation, such as an open Lanes card dragged short, the prompt index's ticks ran
  up over the card's title and down behind the message box. They stay inside the conversation
  now, and scroll when there are more than fit.
- Text selected itself: when a drag's mouse release went missing, the selection kept following the
  pointer with no button held, across every card it passed. A drag now ends once the button is up.
- A selection could run on across turns, conversations and cards. It now stays within the turn
  it began in.
- Usage gauges, and Reef's usage panel, no longer vanish when an account's usage fails to
  refresh. As in Paseo 0.12 they keep the last numbers that came through, marked with a red dot
  (an error) or a grey one (the account is unavailable), and say why and when they were last
  updated. Daemons before 0.12 and usage feeds get the same, from what crusteo read last. Gauges
  also keep their places when a daemon lists its accounts in a different order, and two hosts'
  different Cursor, Copilot or Grok logins no longer merge into one gauge.

## [0.1.0-alpha.6] - 2026-10-15

### Fixed

- One usage source falling behind, such as a host gone offline or a hub that stopped answering,
  dimmed every usage gauge and hid their "use" hints. Each gauge now dims only when its own numbers
  are over ten minutes old, an account being as fresh as the freshest source reporting it.

## [0.1.0-alpha.5] - 2026-10-14

### Added

- Lanes: a card opened from a notification blinks a bright outline for a few seconds, so the eye
  finds it. Settings → Notifications → Flash the card sets how long: off, 2, 4 or 8 seconds.
- Settings → Notifications: how long an agent's notification stays up, 0 to 15 seconds or until
  closed (hovering still pauses it); how several sit together, as a compact stack, a list that
  never runs past the window, or only the newest; and how many to keep at once. "Dismiss all
  notifications" is in the title bar's menu and the command center.

### Fixed

- In the message box, Home and End went to the ends of the whole paragraph rather than the line it
  wraps onto, and Up and Down did nothing on the first or last line. Home and End now go to the
  wrapped line's ends (the paragraph's on a second press), and Up and Down go to the start or end of
  the text from the first or last line. A patched copy of `gpui-base` (`vendor/gpui-base`).

## [0.1.0-alpha.4] - 2026-10-14

### Added

- Lanes: a workspace's right-click menu, and an agent card's, start with the workspace's folder on
  its host, dimmed, with a home folder as `~` and the full path on hover; "unknown path" when the
  host doesn't say.

### Fixed

- A question an agent asks, such as Claude Code's AskUserQuestion, showed as a permission with Deny
  and Accept, and Accept sent no answers. It is a form now, as in Paseo: each question's options,
  single or multiple choice, a box for another answer where one is allowed, and Submit. Cards and
  the Needs-you strip say the agent has a question, to be answered in its conversation.

## [0.1.0-alpha.3] - 2026-10-13

### Added

- Right-clicking selected text in a conversation offers Copy, as shown, and Copy as Markdown, the
  source the agent wrote, with its bold, code, links and lists.
- A window border, off by default: Settings → Window sets a solid line around the window's edge,
  1 to 8 px wide, in any color, to tell crusteo apart from the windows beside it.

### Changed

- The title bar's "?" is now a menu: Settings, Keyboard shortcuts, Customize toolbars and About.
- Less space between the app icon and the title bar's first item on Windows and Linux; the icon
  drags the window as the empty bar does.
- Terminals show a block cursor that blinks slowly while the terminal has focus, whatever shape the
  program asks for, and stays lit while you type or output arrives.

### Fixed

- Terminals drew no cell backgrounds: programs' background colors, the selection highlight and the
  cursor were all missing.
- A lane with a terminal open kept the ordinary lane width and could not be resized; it is as wide
  as a lane with an open card, and its edge drags.

## [0.1.0-alpha.2] - 2026-10-13

Windows fixes, checked against Paseo 0.10.1 through 0.11.2.

### Added

- About on Windows and Linux: the help panel (F1) shows the version and has an About button, and
  the command center (Ctrl/Cmd+K) offers "About Crusteo" on every platform.
- Lanes: an open card's or terminal's bottom edge can be dragged to make it shorter, leaving more of
  the lane to the cards below it. Dragged back to the bottom, or double-clicked, it fills the lane
  again.
- Lanes: fades at the top and bottom of a lane with more cards to scroll to, and stronger fades at
  the board's sides, with a shadow so they show against dark cards.

### Fixed

- About closed as soon as it opened on Windows.
- `hosts.json`, `integrations.json` and `ui.json` saved with a UTF-8 byte-order mark, as PowerShell
  and older Notepad save them, were ignored and the defaults used instead.
- Terminals restored from a newer Paseo daemon shifted text after wide characters, such as CJK, one
  column right.
- The help panel's buttons fell below the fold when extensions added shortcuts.
- A trackpad swipe over the Lanes header row moved the board by the swipe's drift up or down rather
  than its sideways motion. Trackpads now scroll the board sideways only; a mouse wheel there still
  turns into sideways scrolling.
- Usage gauges fed by the daemons showed no pace for Claude, whose reset times carry an offset
  (`+00:00`) rather than `Z`, and so merged different Claude accounts into one gauge.
- A Codex gauge from a Paseo 0.10 daemon, which calls the weekly window "session", showed no pace;
  it now takes the window's length from a newer daemon reporting the same account.
- Two accounts of one provider whose labels start alike, such as `sam.lee@gmail.com` and
  `sam@northwindtraders.com`, are told apart on their gauges ("gmail", "northwindt").

## [0.1.0-alpha.1] - 2026-10-11

First alpha, for a few early testers. Early software: expect rough edges.

### Added

- Native Rust/GPUI desktop client for Paseo daemons (protocol 1; tested against Paseo 0.10.1
  through 0.11.2), for Linux,
  macOS and Windows.
- Concurrent connections to any number of daemons, with handshake, heartbeat, reconnect with
  backoff, directory-sync cursors and resume after reconnect. Optional per-host password.
- Paseo layout: sidebar merged across hosts (projects, workspaces, pinning, status grouping,
  filters), workspace header, client-local agent tabs, and New workspace, History, Hosts and
  Settings screens.
- Live conversations: streamed assistant text, tool-call rows with Paseo's names, summaries, icons
  and expandable details, TodoWrite task rows, plan cards, and sequence-checked catch-up after gaps.
- Permission prompts answered inline and from Fleet and Lanes cards.
- Composer with send, steer (Enter), queue (Ctrl/Cmd+Enter) and interrupt (Escape); mode, model
  and thinking pickers; slash-command completion.
- Clipboard images in the composer (up to eight images, 20 MB total), converted to PNG, in new
  agents, sends, steers and queued messages; failed sends can be restored with their images.
- Prompt scroll index along the conversation edge with hover previews and jump-to-prompt, loading
  older history on demand.
- Built-in terminals backed by the daemon's terminal sessions.
- Lanes layout: workspace cards in lanes by label (labels, label combinations, or both), project,
  host or workspace; in-place conversations, relabeling, colored lanes and recency-tinted headers.
  Lanes can be dragged by a grip, collapsed into tabs, narrowed and widened, and filtered by host,
  tool, state and label. Workspaces can be pinned and their cards reordered. New agents start from a
  lane's header, in a chosen or new workspace. Hovering a lane's name shows its labels in full and
  which hosts define them.
- Find on the Lanes board (Ctrl/Cmd+F) across card titles, labels, hosts, workspaces and loaded
  conversations, including collapsed lanes.
- Subagent tracks in conversations, with archiving of finished subagents.
- Fleet layout: one column per host, agents ordered by urgency, per-host state counts.
- Board layout: workspaces in columns by state (Needs input, Failed, Ready to review, Working,
  Done).
- Workspace archiving with a confirmation that lists affected agents and warns about worktrees
  with uncommitted changes or unpushed commits.
- Command palette (Ctrl/Cmd+K) across all hosts, and keyboard shortcuts for navigation, tabs,
  layouts, zoom and the composer. Customizable toolbars and a help panel (F1).
- App icon, shown in the title bar, the macOS Dock and the Windows taskbar.
- macOS menu bar, with About showing the version, the Paseo protocol and each host's daemon version.
- Usage gauges in the title bar from the daemons' own provider usage, one per account.
- Extensions: Lua toolbar items, and Rust extensions run with `crusteo::run_with`, which can add
  toolbar items, commands, a panel, Lanes find results, workspace actions, Needs-you items and
  usage gauge sources. Settings come from `integrations.json` or the environment.
- `CRUSTEO_STRESS` synthetic fleet for performance work, and `CRUSTEO_PROFILE` sampling profiler
  on Windows.
- Patched GPUI (`vendor/gpui-pre`) that skips redraws on window moves and lets cached views be
  reused after they move.

[Unreleased]: https://github.com/chicagobuss/crusteo/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/chicagobuss/crusteo/compare/v0.2.2...v0.3.0
[0.2.2]: https://github.com/chicagobuss/crusteo/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/chicagobuss/crusteo/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/chicagobuss/crusteo/releases/tag/v0.2.0
[0.1.0-beta.6]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.6
[0.1.0-beta.5]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.5
[0.1.0-beta.4]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.4
[0.1.0-beta.3]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.3
[0.1.0-beta.2]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.2
[0.1.0-beta.1]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-beta.1
[0.1.0-alpha.6]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.6
[0.1.0-alpha.5]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.5
[0.1.0-alpha.4]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.4
[0.1.0-alpha.3]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.3
[0.1.0-alpha.2]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.2
[0.1.0-alpha.1]: https://github.com/chicagobuss/crusteo/releases/tag/v0.1.0-alpha.1
