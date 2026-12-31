<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 11. Web client

- Status: accepted
- Date: 2026-10-31

## Context

Milestone 7 adds a client for people, beside the API, DLNA, Stremio, and
MCP. It must run in browsers first, and later inside Tauri on desktop and
Android, from the same bundle.

Go TorrPlay's client is a Next.js and React application: one page of torrent
cards, with dialogs for adding, editing, statistics, settings, and playback.
It reflects a torrent client with a player attached. The Rust API models
something else: a library of titles with kinds, categories, and genres;
profiles with their own progress and up next; temporary torrents that play
without joining the library; and previews that show a torrent before it is
added. The client should follow that model rather than reproduce the Go
client's screens.

The Go client's player internals have no React in them and solve hard,
already tested problems: decoding audio codecs browsers lack through
Mediabunny, and reading Matroska subtitles through bounded ranges and the
seek index. The plan keeps them.

## Decision

### Stack

- Svelte 5 with runes, built by Vite into a single-page application in
  TypeScript, under `client/`, with pnpm.
- Shared Svelte components for dialogs, menus, selects, sliders, tabs, and
  toasts. Confirmations use the HTML `<dialog>` element, which makes the
  background inert while open and restores focus on close.
- Tailwind CSS 4 for styling, through design tokens for color, spacing, and
  type, with a dark and a light theme. Each device follows the system or keeps
  its own choice from the menu; a small script runs before the first paint, so
  the page never flashes the other theme.
- Video.js 10's framework-free web components (`@videojs/html`) for the
  player, wrapping a native `<video>` element, and Mediabunny with its AC-3
  and DTS decoders for the audio path. Vidstack, which the Go client uses,
  was the first choice; it is deprecated, with security fixes only until
  January 2028, and Video.js 10 is its successor from the same teams.
- SolidJS was the alternative: closer to React's JSX, with a thinner set of
  accessible components.

### Serving

- `torrplay` embeds the production bundle with `rust-embed` behind a cargo
  feature on by default, and serves it at `/`, outside `/api/v1`, with every
  path that names no file and no other route answered by `index.html`.
- Each file is served with its content type, a strong ETag from the SHA-256
  that `rust-embed` records, and conditional and `HEAD` requests as the
  conventions require; files Vite names by content hash are cacheable for a
  year, and `index.html` is revalidated.
- Debug builds read `client/dist` from disk, so a client rebuild shows on
  reload without rebuilding the server. Without the feature the server
  builds without Node.
- The desktop application runs the server in its own process and opens a window
  on the server's loopback address, on its usual port, so the window is the same
  origin as a browser's: the same bundle, requests, and media URLs, with no
  cross-origin rules to add. The port stays the same between runs because a page's
  stored sign-in and language belong to its origin. Around that page, the window
  does what a browser would: a download goes to the downloads directory, and any
  address but its own goes to the system, except schemes the client never uses,
  which it refuses. It listens as `torrplay` does, on every interface, so DLNA and
  other devices keep working; a password is what protects it on a shared network.
  A dropped torrent file, or a torrent file or magnet URI on its command line or from
  the system, goes to the page by a script the application runs in it: the page reads
  no paths and has no native calls to make, which an origin served over loopback
  should not have.

### API access

- TypeScript types are generated from `api/openapi.yaml` with
  `openapi-typescript`, checked for determinism in CI like the Rust types,
  and requests go through `openapi-fetch`. Members stay `snake_case`.
- One request layer turns Problem Details into typed errors, sends
  `If-Match` with the ETag it last read, reports `412` as a change made
  elsewhere and reloads, follows `next` links for pages, and revalidates
  with `If-None-Match`.
- Live state comes from polling with conditional requests, so unchanged
  data costs a `304`: the visible listing and up next every few seconds,
  a torrent's statistics only while its details are open, and nothing
  while the page is hidden. A server-sent events resource can be added to
  the contract later if polling proves too heavy.
- Sign-in creates an access token of the `api` scope from the password and
  keeps it in local storage, in the desktop application too. Media
  URLs carry playback tokens, since a media element cannot send headers.
  Without a password, there is no sign-in.

### Structure

- Containers hold state in rune stores and talk to the API; layouts are
  pure components that take props and raise events, so they are tested
  without networking.
- The containers reach the API through one interface with two
  implementations: the HTTP client, and an in-memory demo backend with
  fixtures, simulated downloads, and audio-track samples. `/demo` runs the
  real containers and layouts over the demo backend. Paths carry its prefix, and
  it reads nothing from the API. It keeps its own profile choice and no session,
  so it leaves the device's alone, and what is changed in it lasts until the page
  reloads. It opens as its first person, without asking, on Home with a short
  introduction a visitor can dismiss and bring back from the menu.
- Search narrows the pages the client holds at once with a TypeScript port of
  the server's non-fuzzy matcher, checked against the same language-neutral
  fixtures as the Rust matcher, and asks the server for all matches, typos
  included. Finding nothing in those pages leaves them in place until the server
  answers. Responses to earlier queries are ignored.

## User experience

### Principles

- **Watching first.** The first screen answers what to watch; download
  mechanics are a level below, for those who want them.
- **Everything has a URL.** Titles, the player, settings, and search
  results are pages, so links, reloads, the back button, and a remote's
  back key work. Dialogs are for confirmations and short forms only.
- **One profile at a time.** Progress and up next belong to a profile, so
  the client always acts as one. Each device remembers the last one chosen,
  asks only on its first start when there are several person profiles, and
  switches from the header.
- **Phone, desktop, and television.** Layouts work from 360 pixels wide to
  a television, every action works from the keyboard with visible focus,
  and arrow keys move to the nearest item in that direction, as a remote does,
  on every page. See "Moving around and leaving".
- **Honest state.** While the engine starts, restores, or stops, a banner
  says so and actions that need it wait, disabled, rather than failing one by
  one. Readiness does not tell starting from stopping, so the banner names both.
  It also says when the application cannot be reached, and stays out of the
  player, whose own errors report a stream that fails.

### Pages

| Path                            | Page     | What it shows                                                                                                                                                                                                                                                                                                     |
| ------------------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/`                             | Home     | Up next for the profile, temporary torrents when present, recently added titles, and a way to add                                                                                                                                                                                                                                                  |
| `/library`                      | Library  | Saved torrents, with search, kind, category, and genre filters in the URL                                                                                                                                                                                                                |
| `/temporary-torrents`           | Temporary torrents | The full list of temporary torrents, reached from Home |
| `/titles/{torrent_id}`          | Title    | Poster, title, year, description, and genres; for a series, its episodes by season with each one's progress, from the episodes the contract reports on files; otherwise its video files. A **Download** section holds the storage mode and statistics; **Edit** changes the library members and poster |
| `/watch/{torrent_id}/{file_id}` | Player   | The player, full window; resume, audio and subtitle tracks, and previous and next episodes                                                                                                                                                                                                                        |
| `/add`                          | Add      | A magnet URI or torrent file; a torrent file is previewed first. **Play** creates a temporary torrent; **Add to library** a persisted one                                                                                                                                                                         |
| `/settings/…`                   | Settings | Playback and cache, network and DLNA, Stremio, profiles, security (password and access tokens), and backup                                                                                                                                                                                                        |
| `/settings/system`              | System   | Version and run, the engine's and cache's statistics, log records with filters, and the log level                                                                                                                                                                                                                 |
| `/sign-in`                      | Sign-in  | The password, only while one is set                                                                                                                                                                                                                                                                               |
| `/demo/…`                       | Demo     | The same pages over the demo backend                                                                                                                                                                                                                                                                              |

### Look

The look grows from the logo: a grid of tiles, where blue pieces are
downloaded and pink ones are arriving. A large banner on the home page leads
with what to watch.

| Token           | Dark      | Light     | Use                                          |
| --------------- | --------- | --------- | -------------------------------------------- |
| `surface`       | `#0F172A` | `#F8FAFC` | The page                                     |
| `tile`          | `#1E293B` | `#EEF2F7` | Rows, panels, fields, and segmented controls |
| `raised`        | `#334155` | `#FFFFFF` | Secondary buttons and the selected segment   |
| `empty`         | `#334155` | `#CBD5E1` | The empty part of a bar or of tiles          |
| `text`          | `#F1F5F9` | `#0F172A` | Text                                         |
| `text-muted`    | `#94A3B8` | `#475569` | Secondary text                               |
| `accent`        | `#38BDF8` | `#0284C7` | Primary buttons, watched, and downloaded     |
| `accent-text`   | `#7DD3FC` | `#0369A1` | Links and "ready" as text                    |
| `on-accent`     | `#082F49` | `#FFFFFF` | Text on `accent`                             |
| `arriving`      | `#F472B6` | `#DB2777` | Data arriving                                |
| `arriving-text` | `#F9A8D4` | `#BE185D` | Arriving as text, and destructive actions    |
| `focus`         | `#FBBF24` | `#B45309` | The focus ring                               |

- **Dark everywhere video is.** Heroes and the player keep the dark theme's
  accent and focus tokens in both themes, since a picture sits behind them.
  A title without a poster gets one of eight color pairs, the
  same one everywhere, chosen from its name.
- **Type.** Onest, which has Cyrillic, for text; JetBrains Mono for numbers,
  rates, and short states. Both ship in the bundle, so the client needs no
  other origin. Sizes are 52 pixels for a hero's title, 28 on a phone; 18 for
  a section; 15 for body text; 13 for secondary text; 12 for mono.
  Poster metadata and badge labels use 12-pixel Onest. Metadata drops to
  11 pixels on narrow cards.
- **Shape.** Corners of 24 pixels for heroes, 20 for panels, 16 for rows, 14
  for large buttons, 12 for controls, and 10 inside a segmented control.
  Color distinguishes surfaces. Poster labels also use a thin border and
  shadow to stand out over artwork.
- **Targets.** Controls are at least 44 pixels high, 48 for a hero's primary
  action. Within a poster link, mouse targets for badges are at least 24
  pixels wide and tall. On touch-capable devices, badge targets are 48
  pixels square where space permits. The status target
  narrows to fit beside the media type, down to 24 pixels wide. Focus is a
  3-pixel ring with a 2-pixel offset, for keyboards and remotes.
- **Two kinds of progress.** A bar is what the profile watched. Tiles are what
  the torrent downloaded, in the logo's colors. A page shows them only where
  it has the data, so the listing's posters have no tiles until the contract
  reports each torrent's download.
- **Navigation.** From 768 pixels wide, the header holds the logo, a segmented
  Home and Library, Add, search, and the menu; search is a box from 1024 pixels,
  in the same place on both pages, where on Library it searches as you type. Below
  that it is a button to the Library, which has its box in the page. Narrower, a
  bar at the bottom holds
  Home and Library. The menu, under the profile's initial, switches profile
  and language and signs out. The title page replaces the header with a back
  link and the menu over its hero.
- **Heroes.** A hero shows its poster whole at the right, with its colors blurred
  behind the content, because a poster usually has words on it, which a crop
  would set behind the hero's own title. A phone has no room beside the content,
  so it shows the colors alone. The preload screen is the exception, since it has
  the window to itself: at every size, its poster is at the right from a 4:3
  window up and above the content otherwise. In all of them, a poster that fails
  to load gives way to the title's color, as if it had none.
- **Home.** The first up next entry is a banner that resumes it; the others
  are rows under it, and recently added titles are posters. Home and Library
  use the window's whole width: their grids add columns as it grows. So do the
  title and add pages, whose long rows take a second column once it has room.
- **Title.** The hero offers the episode to resume, or the one after the last
  viewed. Seasons are tabs that open on that episode's season, and its row is
  outlined. The rest of the mockup's actions arrive with their pages: the
  global rate in the header; Edit and the Download panel on the title.
- **Player.** The video fills the window. The top, center, and bottom controls
  fade together while playback runs. The top bar shows Back and the title.
  The center row puts 10-second seeks on either side of Play/Pause and episode
  buttons at the ends for numbered episodes. The episode buttons switch within
  the built-in player. The row scales with the window's width and height.
  In short windows it uses the space between the top and bottom bars to
  keep the controls clear of one another. When all three rows cannot fit,
  the controls scroll.
  Elapsed time and duration sit at the ends of a dedicated seek row. Volume,
  Audio, Subtitles, and fullscreen sit below it. Audio and Subtitles use icons
  on a narrow window. While the video buffers, a highlight
  crosses the seek bar, or the video's bottom edge while the bars are hidden,
  so it never covers the picture or the buttons.
  These are the client's own composition of Video.js's parts rather than its
  skin, inside its fullscreen element, because the audio menu lists the tracks
  the client decodes itself. Picture-in-picture and playback speed have no
  buttons. At the end of an episode, the next one plays after 10 seconds unless
  the viewer stays, and the countdown holds while the page is hidden.

The Home removal and episode buttons share a tooltip component. Buttons keep
their accessible names. Keyboard or remote focus and mouse hover can show
two hints at once. Moving onto a hint keeps it visible, even across the gap.
In the player, hovering over an episode button or its hint keeps the bars
open. A tap activates the button. A long press shows the hint without
activating the button. After release, hovering over another button replaces
the touch hint. Hiding the player controls also dismisses it. The player
reserves space for both episode hints independently of input mode so a
change of focus during a press cannot move the target before release.

Log targets wrap at every screen size without adding tab stops. The piece
map keeps its native canvas hint because the text follows the individual
piece under the pointer.

The mockups are at
<https://claude.ai/artifact/QbM6NmQ5j8Tm3KGpDqU2xa>; `client/src/app.css` holds
the tokens.

### Flows

- **Adding.** A magnet URI or torrent file can be pasted or dropped on any
  page. From 768 pixels wide, the empty add page is one drop target; narrower,
  it offers a field for the magnet URI and a button for the file. A valid
  magnet URI is taken as soon as it is pasted. Once read, the page looks like
  a title page: a hero with the actions, and the torrent's files as rows. A
  magnet URI starts as a temporary torrent at once, since its files come only
  from peers, and its rows appear when they arrive; Play meanwhile waits for them
  and opens the first video, and Add to library keeps that torrent. When the
  user leaves Add, server retention cleans up unused temporary torrents.
  Another client may have saved the same torrent in the meantime. If the
  preview finds the torrent in the library, the hero opens its title.
  For duplicate torrent file uploads, the demo reuses the existing torrent
  when you choose Play or Add to library. Add to library chooses the
  storage mode, and keeps a torrent that is already there as a temporary one;
  Play uses a temporary torrent that can resume during grace, as
  [Retention](../lifecycle.md#retention) describes. The player's top bar
  offers to add it to the library,
  also when the video ends. That keeps it in memory without disturbing playback;
  the title page's Download section then moves it to disk.
- **Playing temporary torrents.** Direct watch links, history, and reloads
  wait for Play or Resume, including while the engine is still running.
  Opening the player chooser leaves playback idle. The built-in player's
  episode buttons and countdown can start another episode directly.
  The standalone demo follows the same rules and exposes the server's grace
  duration in Settings.
- **Finding temporary torrents.** Home shows up to three temporary torrents
  between **Up next** and **Recently added**. The row appears when there are
  temporary torrents. **See all** opens **Temporary torrents** when more
  exist. Both views refresh as torrents expire or are kept. Open a torrent
  to use **Add to library** in its **Download** panel. If a client supplied
  a title and poster, the rows show them. Keeping the torrent preserves its
  ID, metadata, and poster and moves it into the Library. Browsing a temporary
  torrent list does not keep a torrent alive. The demo checks for expiry on
  access and counts idle time from creation, the most recent preload, or the
  end of playback.
  Re-adding an expired temporary torrent in the demo restores its playback
  progress until the temporary progress retention period passes. The demo
  matches magnets by decoded info hash and uploaded files by a fingerprint
  of the entire file.
- **Browsing the library.** The Library lists saved torrents. Search,
  kind, category, and genre filters apply to those torrents. The Library
  and **Recently added** on Home share the same poster grid. Each poster
  has a single-line title with an ellipsis on overflow. A hard-drive icon
  in the upper-right corner marks disk storage. An icon beside the year
  and media type shows the torrent's state. A crescent moon marks idle
  torrents.
- **Poster links.** One title link gives the keyboard and remote a single
  focus stop. Its accessible name includes the full title and the icon
  labels. Focus shows each label by its icon. The visible labels are part
  of the link. Each card handles clicks and taps on its own icons. A
  separate guard lasts across page changes so that releasing a press
  interrupted by a refresh or navigation cannot activate another target.
- **Pointer labels.** Hovering over an icon shows its label. The pointer
  can move onto the label. Clicking or tapping the icon pins the label,
  repeating the action closes it, and activating the other icon switches
  the pin. Moving focus away, pressing outside, scrolling the icon away,
  changing the poster's position in the list or changing the pinned
  status clears the pin. A layout change that leaves the icon in place
  keeps the pin. If keyboard focus moves on while a hovered icon is
  offscreen, its label can close.
- **Visibility.** The grid preserves focus by torrent ID across list
  updates. The focused link stays in view through resize, rotation and
  zoom even after its labels are dismissed, unless the viewer scrolled
  away. Labels normally sit below the disk icon and above the title.
  With cropped artwork they can move beside the icon or above or below
  the row of badges. If zoom leaves too little room for the full label,
  keeping the icon and neighboring badges tappable takes priority.
  A pointer interaction never needs to scroll the poster into view. The
  [interaction matrix](../acceptance.md#poster-interaction-matrix)
  describes the shared behavior.
- **Preloading.** Before a file plays, the built-in player creates a preload
  for where playback starts and shows its progress in tiles over the title's
  art, with **Play now** to go ahead without waiting. Playback starts when the
  preload is ready, and also when it expires, fails, or cannot be created,
  since a player can still read the file without it. Leaving first cancels the
  preload. The desktop app also prepares files for
  [external players](0017-player-choice.md#external-player-preload).
- **Playing.** The player resumes from the profile's progress, saves
  progress as it plays and when it closes, and at the end of an episode
  offers the next one. Codecs the browser lacks go through the Mediabunny
  path; subtitles come from the file's tracks.
- **Matroska where the browser cannot play it.** Safari, and so the macOS
  desktop application, cannot play Matroska, though it plays most codecs
  Matroska files hold. There the client reads the file with Mediabunny through
  bounded range requests and copies its packets, without decoding them, into
  fragmented MP4 that a media source plays, a minute ahead of playback at most.
  A seek past what is buffered starts the copy again from the key packet before
  it. The default audio track goes along when the media source plays its
  codec; otherwise the video plays alone and the audio is decoded as above. A
  file the remux cannot copy goes to the element as it is, which then reports
  its own error. Copying on the server instead would give it a demuxer and a
  muxer for each viewer, and the Go version opened an external player.
- **External players.** Under Tauri on Android, a file can open in another
  player. [ADR 20](0020-android-delivery.md#external-playback) defines
  the handoff without progress tracking.
- **Deleting.** Deleting a title confirms in a dialog that names what goes,
  including disk data when the torrent keeps it.
- **Download panel.** Beside a title's episodes, above them on a phone, a panel
  shows how much is downloaded, the speed, the peers, and the storage mode, and
  offers to pause or resume, keep the torrent on disk or in memory, and delete
  it. Going back to memory confirms first, since it deletes the files. Its tiles
  are the torrent's real pieces, spread over the tiles when there are more of
  them: arriving, downloaded, or only partly downloaded, with an outline where a
  reader is. The panel shows active and idle reader counts, including zero,
  and displays a dash before statistics arrive. Clicking the tiles shows every
  piece above the episodes on a canvas, since a torrent can have tens of
  thousands of pieces. While the map is open, statistics refresh every 2 seconds
  and any readers appear by file in a separate list below the map.
- **Settings.** A rail lists the sections, each a page of its own with a URL, and
  on a phone the rail is a list that opens them. Changes wait in a bar that saves
  or discards them together and sends only what changed, and they survive moving
  between sections. A value out of its bounds holds back saving, what the server
  refuses shows beside its setting, and a change made elsewhere comes in under
  what was typed. The client asks for confirmation before navigating away from
  the form with unsaved changes. DLNA says that it opens the library to the local
  network.
- **Profiles.** A section of the settings adds, renames, and deletes people, each
  with an avatar, which the menu and the chooser show in place of the initial.
  Avatars are read with the page's playback token, as posters are.
- **Security.** A section of the settings sets, changes, and removes the
  password, and creates and revokes access tokens. This device signs itself in
  with the new password when setting or changing it takes away its token, since
  it already knows it. The client stores the token ID and secret together
  so it can identify the device in the list and revoke its token. It discards
  incomplete credentials and requires a new sign-in when authentication
  is enabled.
- **Backup.** A section of the settings downloads and restores backups. A backup
  needs the access token, which a link cannot send, and a playback token cannot
  read one, so the download is held in the browser's memory before it is saved.
  Backups hold torrent files and images but no media, so this is small for most
  libraries, though it could exhaust memory on a phone or television near the
  16 GiB limit. A restore asks first, and the profiles are read again once the
  engine is back.
- **Editing.** Edit is a page of its own, because the library members and poster
  are too long a form for a dialog. It sends only what changed, with the ETag it
  read, so a change made elsewhere meanwhile is reported rather than overwritten.

### The build's line

Every page but the player and sign-in ends with one line naming the build: the
application and version, and the commit. It is the page's last line, at the window's
bottom when the page is shorter than the window, and not otherwise on screen. Below
768 pixels it does not show. The System page's Build section, on any window, adds
the commit's date and the platform, as a bug report needs them. A build with
uncommitted changes marks its commit `-dirty`.
It comes from `GET /api/v1/system`, which needs a credential while a password is
set, so sign-in has none, and a failed read leaves it out.

### Moving around and leaving

- Arrow keys move focus within an open dialog or menu while there is one.
  Up and Down go to the nearest item straight ahead, and otherwise to the
  nearest row. Within the page, Down prefers content straight ahead in
  the same column over the fixed phone navigation bar, even when the bar
  is closer. This keeps the first row of posters reachable from the
  Library filters and lets viewers follow a column of posters to its end.
  The page scrolls to keep a focused control above the bar when the
  control fits in the available height. For taller posters, the caption,
  status icon, and labels take priority over the artwork.
  Left and Right stay in the row. With nothing there, focus stays.
  Sideways movement never leads between the header and the page's content,
  so the header is reached with Up.
- A page marks what stands beside its content as a column: Settings' list of
  sections, a title's download panel, and the Edit page's poster. Up and down stay
  in a column while it has something that way, and left and right cross between
  columns, entering the list of sections on the current one. A narrow window that
  stacks a column with the content makes it simply more of the page.
- The first arrow or confirming key on a page starts at its main action: the
  hero's play link, the Library's first card, or else the first item in its
  content, among what is on screen. Where nothing lies that way, the
  browser can scroll the page. After pinch zoom, Left and Right at the
  ends of a poster row keep the viewport still when the focused poster
  is already in view across its full width.
- Up and down leave a text field, and left and right leave it from the ends of
  its text. A text area keeps up and down until the first or last line, a long
  line that wraps counting as one. A dropdown does not change as focus passes
  through it; the confirming key opens it. Tabs, the seek bar, and menus keep the
  arrows they use themselves. A key held down stops at a text field, so leaving one
  takes a fresh press.
- For someone moving around by keys, the back and forward buttons and a title's
  back arrow return focus to the last link followed in the page's content
  if the link is present when the page reloads. The Library reloads only
  its first page, so a poster reached through **Show more** can be absent
  on return. Coming back to a page by another link, or to the player,
  starts it afresh.
- In the player with the bars closed, left and right move 10 seconds, as they
  do on the seek bar, the confirming key plays or pauses, and up or down opens the bars on the play
  button. Volume has no arrow key, since a remote has its own: `m` mutes, and Tab
  reaches the slider, which the arrows pass over because it would keep left and
  right from the controls beyond it. With focus in the bars, arrows move among the
  controls, and the bars stay until 5 seconds without a key while playing. Escape
  or a remote's back key, including LG's and Samsung's key codes, goes back through
  the history, or to the title for a video opened directly, once menus and episode hints
  are closed and, for Escape, fullscreen has ended. On Home and in the Library,
  open menus and dialogs take precedence. Otherwise, Escape or a remote
  Back key delivered to the page dismisses all visible poster labels and
  tooltips together without moving focus. This includes hovering over Remove
  while a Recently added poster has focus. Browser history buttons and
  Android system Back keep their usual navigation behavior.
- The back and forward buttons restore the previous scroll position once
  the page is tall enough. When keyboard focus returns to a poster,
  keeping that poster visible takes precedence over the saved position.
  A link opens a new page at its top.
- A title's back arrow returns to the list it was reached from. That can be
  Home, Temporary torrents, or the Library with its filters. The title keeps
  that origin through Edit and reload. A title opened directly returns to Home.
- That arrow and the player's Back links go back through the history when the
  previous entry is where they lead, so a remote's back key does not then return to
  the page just left. Otherwise they open that page as a new entry.
- Settings and Edit use an in-app confirmation before unsaved changes are lost
  by following a client link, moving through client history, or opening Add
  with a torrent file or magnet URI. Closing or reloading the page proceeds
  without a prompt.
- Dropping a file or pasting one outside a text field opens Add unless its type
  names something else, as an image's does. Pasting a magnet URI outside a text
  field also opens Add. The Add page takes any file, and says when the server
  refuses it, since the server has the last word on what a torrent is.
- Signing in creates a token with no expiration. On sign-out the client
  attempts to revoke it and forgets it locally even if the server cannot
  confirm revocation. A delayed response from an earlier session cannot
  sign out a newer session.
- A subtitle file over 16 MiB is offered as not supported and never read: it is
  read whole, and a file that large is not subtitles.

### Carried over

These Go client modules move over with their tests, adapted to the new
contract: the Matroska audio path (`mkv-audio.ts`), the Matroska subtitle
extractor (`mkv-subtitles.ts`), and the video helpers. Progress is saved
through the API rather than local storage, so the playback position helper
stays behind. Since the client provides the `<video>` element Video.js
wraps, the adapter that reached Vidstack's media element becomes one small
module for the player's media element. Layouts, containers, flows, the API
layer, and the demo fixtures are new.

### Testing

- Vitest with `@testing-library/svelte` for layouts and stores, the shared
  search fixtures, and the carried-over modules' tests.
- CI installs with a frozen lockfile and runs type checking, linting, the
  tests, and the production build, whose bundle the Rust jobs embed; the
  development guide lists the commands.
- A browser smoke test runs Playwright in the installed Chrome against the real
  application and a local swarm: a magnet link plays real video from a peer and
  joins the library, a torrent file does too, the theme holds, and nothing
  breaks the content security policy.

## Consequences

- The repository gains a Node toolchain for the client, pinned like the
  Rust one, and CI a client job that the Rust jobs depend on.
- A release binary carries the client, so one download serves both.
- Pages instead of dialogs mean routing, deep links, and focus handling
  from the start, which the Go client did not need.
- Polling costs a request per resource every few seconds while a page is
  visible, mostly answered with `304`.

## Scope

- A title page shows one torrent. A series split across torrents, such as
  one season pack per torrent, shows as one card per torrent, and up next
  continues within each, as the server computes it. Grouping torrents of
  one series, with up next across them, is a later contract and server
  change.
- The contract reports each file's season and episode, from the server's
  episode patterns, so the client never parses file names and its episode
  order matches up next's.
