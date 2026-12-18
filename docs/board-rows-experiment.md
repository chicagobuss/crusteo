# Board rows by lane

An experimental branch, `board-rows`: the Board can split horizontally into one row per lane, using
the grouping Lanes is set to. The status columns stay, and each row has its own cell under each
status. It is a rough cut for trying the idea, not a finished feature.

## What the branch does

- A **Rows** button sits beside the Board's t1 picker (toolbar item "Board: lane rows"). It is off by
  default, and with it off the Board is what it was.
- With it on, the Board shows the six status headers once at the top, then one row per lane. A row
  has a header (colour dot, lane title, card count) and six cells, one per status.
- Rows come from `fleet::lanes::BoardRows::build(fleet, grouping, state)`, a pure function over the
  fleet. It reuses `LaneView::build` for the lanes, their order and their workspaces, and
  `SidebarView::build` for the cards.
- Rows follow Lanes' grouping (`nav.lane_grouping`) and Lanes' saved lane order (`nav.lane_order`).
  Changing the grouping in Lanes changes the Board's rows.
- The t1 filter still applies. It hides cards, and a row left with none is hidden. Empty rows are
  never shown.
- Inside a row a card drops its lane line and `+N`, since the row names the lane.
- The toggle is `nav.board_rows`, saved in `ui.json` as `board_rows`.
- The rows scroll vertically under fixed status headers; the whole sheet scrolls sideways with the
  usual wheel-over-headers, Shift+wheel and middle-button scrolling. A pick in the docked History
  scrolls to the first row holding its card.

## How to try it

1. Build: `cargo build`, plus `cargo build -p reef` for the demo server.
2. Serve a made-up fleet: `reef --demo --port 6799`. It contacts no daemon (see
   `docs/reef/install.md`).
3. Make an empty data dir holding `reef.json` with `{"url":"http://127.0.0.1:6799"}`.
4. Start the desktop with `CRUSTEO_DATA_DIR` set to that dir, open the Board, and press **Rows**.
5. Switch Lanes' grouping (Label, Project, Host, Workspace) and come back to the Board.

The demo files each workspace's agents in one lane, except the search workspace, whose agents sit in
a t2 lane and the t3 lane under it. That one shows a card in two rows. To see more splits, move an
agent to another lane in Lanes.

## Design notes

### Where rows come from

Rows come from Lanes' grouping: label (one lane per tier path, under t1 bands), project, host or
workspace, plus Unplaced and Background under label. They do not come from the t1 filter. The filter
only hides cards; it never makes or merges rows.

### Option 1, chosen: a card in each lane row

A workspace has a card in every lane row its agents are in. In each row, the card's status comes
only from that lane's agents in that workspace.

- The bucket is the most urgent of those agents' buckets (`Agent::bucket`, combined with
  `sidebar::most_urgent`, which `SidebarProject::aggregate` now uses too). That is the same rule
  the daemon uses for a workspace's status.
- A workspace that is in one lane only keeps the status the sidebar gives it, so with every
  workspace in one lane the rows agree with the plain Board. Only split workspaces get a per-lane
  status.
- Everything else on the card (title, project, host, diff stats) is the workspace's. None of it is
  per agent, so there was nothing to narrow.

Why: it matches Lanes, which boxes a split workspace in each of its lanes, and a waiting agent in a
secondary lane shows in that lane's row under its own status.

Cost: a workspace can appear several times, and a column's count no longer equals a workspace count.
The header counts are card counts.

### Option 2, not built: each workspace once

Each workspace once, in its main lane's row (the lane `CardIndex` already names). Simpler, and the
counts stay honest. But an agent needing you in another lane hides inside a card filed elsewhere,
which is the problem the lane line and `+N` were added for (GitHub issue #2).

### Workspace grouping

Under Workspace grouping each row holds one workspace, so every row is a single card. That falls out
of the build and was left alone. It would work better with cards becoming agents there, so a
workspace's row spreads its agents across the status columns.

### Cost of building

`BoardRows::build` runs every frame the Board renders. It builds the lanes and the sidebar view from
the whole fleet each time, on top of the `CardIndex` the Board already builds per frame. That is fine
for the demo and probably for a normal fleet, but a large one will feel it. Lanes caches its own
build (`LaneModel`, patched from directory changes); the Board could share that cache or keep its own
keyed on the store's change cursor.

## Open items

- t1 band headers grouping the lane rows, collapsible.
- Per-row collapse that keeps a count per status.
- Sticky row labels. The status headers stay put already, but the row titles scroll sideways with the
  cells.
- Capping Done per row; a busy lane's Done cell grows without limit.
- Whether the Board should share the grouping setting with Lanes or have its own.
- Whether Lanes' own host, tool and label filters should apply to the Board.
- Dragging a card between rows to re-tier its agents. Risky, as one card can stand for several
  agents, so later.
- Caching the build.
- Where pinned workspaces go. Today they sort in with the rest of their cell; the plain Board puts
  them last in their column.
- What happens to the lane line on cards when rows are off. It stays as it was.

## Skipped, rough or surprising

- Visual polish: no sticky row titles, no fades on the vertical scroll, cells have a fixed minimum
  height, and the row header is plain text.
- The t1 filter matches a card by all of its workspace's t1s, not just the row's lane. Filtering to
  `work` still shows a split workspace's card in its `home` row. Matching by the row's agents would
  be more precise.
- Collapsed lanes in Lanes are not collapsed on the Board; the Board passes no collapsed set.
- A lane whose title the store's name filter hides is dropped as a row, cards and all.
- Agents with no workspace (Lanes' "No project" or "No workspace" lanes) have no card, so those rows
  never show.
- Surprise: under label grouping Lanes sorts the lane of an agent with only a t2 (`– › search`)
  ahead of the t1 lanes, so the Board does too.
- Surprise: the daemon's workspace status and a fresh aggregate of its agents can disagree for a
  moment (the sidebar already patches the "done but still running" case). Keeping the sidebar's
  status for unsplit workspaces avoids showing two answers for the same card.
- Seen on screen against `reef --demo`: rows, headers and per-row cards render as described. The
  fixed minimum height is the most visible roughness: a row with one card still takes about two
  cards' height in every cell, so few rows fit on screen. Cells could size to their tallest cell
  instead.
