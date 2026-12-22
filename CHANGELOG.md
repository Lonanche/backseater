# Changelog

Each `## vX.Y.Z` section becomes the GitHub release notes for that version
(extracted by `.github/workflows/ci.yml` when it auto-publishes a release).

## v1.0.0

**TL;DR:** Backseater's first 1.0 beta! Bigger, cleaner chat GIFs, better YouTube memberships & readable Super Chats, smarter Twitch gift-sub grouping, Ad Break filters, OBS overlay line spacing, emotes inside replies, live title/category update notices, plus a massive 3-phase speed, stability, and architecture overhaul.

### Added / Improved

- **Larger GIFs on their own line:** GIFs in chat now appear on their own line underneath the chatter's name at a larger, easier-to-see size (`120px`) instead of being squeezed inline with text.
- **Ad Break event filter:** Twitch ad breaks now have their own **Ad Break** event category, so you can show/hide them and toggle their alert sound independently in your event settings.
- **OBS overlay line spacing:** Added a message-spacing control in **Overlay settings** so you can dial in how much breathing room sits between lines on your OBS browser source.
- **Emotes in reply previews:** Replies on Kick (and third-party emotes in Twitch replies) now render actual emote images in the reply banner instead of raw `[emote:...]` text.
- **Live stream title & category notices:** When a Twitch or Kick stream changes its title or category while live, a platform-badged notice pops into chat and refreshes the live stream info automatically (with improved YouTube live watch links too).
- **Clearer YouTube memberships:** YouTube member milestones now clearly say how long someone has been a member (or that they just joined), show the membership tier in parentheses, and display their attached comment underneath.
- **Cleaner single-sub gifts in Events:** When a Twitch gift batch is just 1 sub, the Events panel now displays it as a normal gift naming the recipient instead of a 1-sub bundle.

### Fixed

- **Twitch gift-bomb collapsing:** Mass gift subs now collapse cleanly into a single grouped event in chat and OBS overlays even when Twitch delivers individual recipient lines before the summary arrives.
- **Readable YouTube Super Chats & message text:** Fixed text contrast bugs that could make YouTube Super Chat cards and message bodies hard to read.
- **Rock-solid connections & reconnects:** Fixed dozens of edge cases across Twitch, Kick, YouTube, 7TV, and StreamElements — including stopping repeated 403 retries on mod-only Twitch EventSub topics, non-blocking EventSub session handoffs, preserving badges on reconnect, resolving 3rd-party emotes on pinned/suspicious Twitch messages and YouTube events, fixing YouTube mod-status checks and spurious context resets, protecting Kick realtime control signals under load, and keeping donation feeds attached to OBS overlays across reconnects.
- **Safer login, settings & Windows file saving:** Hardened OAuth login (dual-stack IPv4/IPv6 loopback listener, stricter state validation, non-blocking token refresh), added Windows file-lock retries on atomic saves, prevented flush deadlocks, serialized keyring writes, resynced lagged OBS overlay clients, fixed a startup blocklist race, and ensured alert sounds/toasts resume if an update restart fails.
- **Smarter chat command parsing:** Fixed whitespace and multi-word argument edge cases in `/commands`.

### Performance & Polish

- **Smoother busy chats & lower CPU/GPU usage:** Off-screen animated emotes stop waking the renderer, tooltips are built only when you actually hover, and text selection, date dividers, pinned banners, and expanded gift lists skip redundant per-frame work.
- **Faster image & emote caching:** Image decoding and disk caching now run in parallel, memory trims dynamically, disk caches prune incrementally in 32 MiB steps, and emote/mention/link matching and autocomplete run with near-zero extra allocations.
- **Snappier panels, Whispers & OBS overlays:** Virtualized the Whispers feed, extracted cached Events and Mentions panel views so they don't rebuild on every unrelated message, made divider dragging lighter, cached OS fonts and LAN IP detection, pre-serialized overlay history outside locks, and added O(1) duplicate checks.
- **Lighter platform connectors:** Switched Kick realtime decoding to zero-DOM typed parsing, cached YouTube channel IDs and native emoji maps, added bounded parallel Twitch Helix lookups, and jittered reconnect backoffs so reconnects stay gentle.

### Under the Hood

- **Modular codebase architecture:** Broke apart oversized files (`main.rs`, `controller.rs`, `channel_store.rs`, `ChatView`) into focused submodules (`app/*`, `controller/*`, `channel_store/*`, `chatview/{events_panel,mentions_panel}.rs`), making the codebase much easier to navigate and maintain.
- **Unified rendering & shared UI helpers:** Consolidated row/token rendering onto a single `RowDelegate` (removing 10 duplicate dispatch enums), unified popup positioning/dismissal, centralized palette colors and theme swatches, and extracted shared poll/prediction/donation UI components.
- **Leaner dependencies & safer concurrency:** Removed unused legacy YouTube gRPC code and dead dependencies (`prost`, `http-body-util`, etc.), shared core/Twitch/WebSocket keepalive utilities, fixed `RuntimeSnapshot` drift, and replaced bare mutex `.unwrap()` calls with poison recovery.

## v0.9.9

**TL;DR:** Built-in OBS chat overlays — any tab can now host its own local browser-source overlay with independent platform/bot filters, auto-fade, and live appearance controls.

### New

- **Per-tab OBS chat overlays:** Right-click any tab and open **Overlay settings** to host a local browser-source overlay (`127.0.0.1:38280`) while Backseater is running, with a one-click **Copy OBS URL** button and browser preview.
- **Dual-PC LAN support:** Turn on **Allow LAN access** in **Settings → Overlay Server** to connect OBS from a second PC on your local network, with configurable port.
- **Independent overlay filters:** Choose which platforms (Twitch, Kick, YouTube, TikTok) appear on the overlay, hide bots (bot badges + customizable bot username list), hide `!commands`, and optionally hide events — without affecting your in-app chat filters.
- **Live styling & message lifetime:** Set a max message cap, auto-fade delay, newest-messages-on-top order, OS font picker, font size, emote scale, text/background colors & opacity, badges/platform icons, text outline, and custom CSS — all updating live in OBS with instant delete/ban/timeout sync.

## v0.9.6

**TL;DR:** Simplified tab settings by removing duplicate chat filter controls so all chat filters live in one place.

### Improvements

- **Single place for chat filters:** Removed the duplicate Chat filter / Chat 2 filter sections and the redundant Events only toggle from tab settings — use the chat filters dropdown menu on each chat pane instead.

## v0.9.5

**TL;DR:** Split a chat into two panes with their own filters, see Streamlabs and StreamElements donations right in chat, and enjoy a big round of under-the-hood stability and speed fixes.

### New

- **Split chat with filters:** Split any chat into two side-by-side panes, and give each one its own filter: show only mods, VIPs, subs, or mentions, or hide emote-only messages, bots, and events.
- **Donation alerts in chat:** Connect Streamlabs and/or StreamElements to a channel tab and its donations show up live in that chat.

### Improvements

- **Smoother, more reliable app:** Reworked a lot of the app's internals so chat reconnects faster, the UI stays responsive in busy chats, and settings and logins save more reliably.
- **Clearer YouTube login:** The YouTube login screen now explains that you only need to log in to chat or moderate, not to read chat.

### Fixes

- **Hype Train card goes away when it's over:** The Hype Train card above chat now disappears when the train ends or runs out.
- **Event polish:** Better alignment and styling for donation and event messages, and added filter options for Unlock and Modiversary events.

## v0.9.0

**TL;DR:** Big Twitch upgrade — two-way Whispers, live Polls/Predictions/Hype Trains/Shared Chat cards, broadcaster Stream Tools, custom alert sounds, Windows desktop notifications, and Kick mod commands that work even on quiet users.

### New

- **Twitch Whispers:** Send and receive Twitch DMs in a dedicated Whispers tab (or with `/w`) after opting in on Twitch login. Kept in memory for the current session only.
- **Live Twitch activity cards:** Compact cards above chat show active Shared Chat sessions, Hype Trains, Polls, Predictions, Goals, and Charity drives with live countdowns.
- **Broadcaster Stream Tools & commands:** Streamers can open Stream Tools to run Polls, Predictions, and approve/refund Channel Points redemptions, or use `/title`, `/game`, `/marker`, `/commercial`, and `/clip` right from chat.
- **Twitch chat extras:** Support for gigantified emotes, animated message effects, `/color` autocomplete, and `/block` & `/unblock` synced with your Twitch block list.
- **Custom alert sounds & desktop popups:** Pick your own `.wav`/`.mp3`/`.ogg` sounds with separate volume sliders, and get Windows toast notifications when Backseater is in the background (paused in Streamer Mode).

### Improvements

- **Kick moderation works on anyone:** `/ban`, `/timeout`, and `/unban` on Kick now automatically look up a chatter's account ID even if they haven't typed in chat yet.

### Fixes

- **Twitch & UI polish:** Fixed shared-chat notice parsing and multi-tab EventSub limits, `/me` spacing, live block-list filtering across chat/search/mentions, and refreshed the new panels to match the rest of the app.

## v0.8.5

**TL;DR:** Live 7TV emote updates right in chat, multi-month Twitch sub notices,
faster rendering and lower memory/network usage, plus a big batch of reliability,
window, and security fixes.

### New

- **Live 7TV emote updates:** When a channel adds, removes, renames, or switches
  its 7TV emotes mid-stream, chat, the emote picker, and `:` autocomplete update
  on the spot without rejoining. You'll also get a quick `[7TV]` notice in chat
  (which you can turn off in Settings → Appearance → Chat).
- **Multi-month Twitch sub notices:** Twitch sub and resub notices now show when
  someone subscribes for multiple months in advance.

### Improvements

- **Smoother & faster chat:** Upgraded the UI engine and sped up chat rendering,
  animated emotes, and image caching so scrolling and busy chats feel smoother
  and use less memory.
- **Lighter multi-tab connections:** Open tabs now share connections behind the
  scenes (for Twitch, Kick, and 7TV), cutting down on duplicate network traffic
  and reconnects.
- **Stronger security & safer saving:** Tightened image/link loading checks,
  login/token requests, and how your settings and logins are saved so they stay
  safe and don't get overwritten or lost.

### Fixes

- **More reliable popout & settings windows:** Fixed duplicate windows opening
  on fast clicks, font-size changes staying in sync across popouts, `Escape`
  always closing child windows, theme edit/delete buttons not accidentally
  switching themes, and link preview popups not flashing after you move the
  mouse away.
- **Better Twitch, Kick, YouTube & TikTok stability:** Fixed reconnect loops,
  dropped messages, wrong Twitch subscriber badge labels, Kick emote/mode
  refreshes, YouTube VOD-replay mix-ups, and TikTok retry timing.
- **Better text & highlight matching:** Fixed edge cases with non-English /
  Unicode names and keywords.

## v0.8.0

**TL;DR:** Fixed missing Twitch badges, clip previews, viewer seeds, and offline
last-seen durations after Twitch broke anonymous GraphQL; switched YouTube chat
from filtered Top chat to unfiltered Live chat; and shipped a broad stability,
performance, reconnect, and security pass across Twitch, Kick, YouTube, and the
UI.

### Improvements

- **YouTube unfiltered Live chat:** YouTube chat now automatically switches from
  filtered "Top chat" to unfiltered "Live chat" on join, so fewer messages get
  silently hidden by YouTube.
- **Quieter Kick reconnects:** Routine Kick connection drops now reconnect
  quietly in the background without spamming reconnect notices in chat.
- **Faster, smoother rendering:** Improved render and emote/image caching,
  bounded memory usage on animated emotes and caches, and fixed chat bridge
  stalls during heavy bursts.

### Fixes

- **Twitch badges restored:** Switched Twitch global and channel badges off
  Twitch's broken anonymous GraphQL endpoint to IVR, restoring Mod, VIP,
  Subscriber (including channel tiers), Bits, and shared-chat badges.
- **Twitch clip previews, viewer counts, and offline tooltips restored:**
  Replaced the remaining broken anonymous Twitch GraphQL lookups with IVR and
  Helix — restoring Twitch clip hover/inline previews, initial live viewer-count
  seeds, and accurate offline "last seen X ago" durations when logged in.
- **Twitch multi-tab & real-time reliability:** Fixed EventSub sharing across
  multiple tabs and channels, Hermes viewer/pin reconnects, IRC reconnects, and
  Helix error handling.
- **YouTube scheduled streams & resilience:** Scheduled/upcoming YouTube links
  now stay waiting and connect automatically when the stream goes live, with
  better live-chat resolution and duplicate-message filtering.
- **UI, text selection & layout saving:** Fixed text-selection crashes and
  glitches, mention matching edge cases, and ensured tab/window layout changes
  are flushed immediately when closing the app.
- **Security & auth hardening:** Hardened local OAuth login callbacks and
  credential storage, prevented command/placeholder injection in custom mod
  templates, and tightened updater checks.

## v0.7.7

### Fixes

- Fixed quiet Kick chats repeatedly showing "Kick realtime went silent" and
  reconnecting when no messages arrived for a minute.

## v0.7.6

### Features

- Twitch shared chat: messages relayed from another channel in the session now
  show that channel's avatar before the line (hover it to see which channel),
  like on twitch.tv. Their badges are the chatter's badges in that channel, so
  subscriber badges show the right channel's images.
- YouTube login: log in with your Google account (Settings → Account) to send
  messages, delete messages, and time out, hide or unhide users in YouTube chats
  you own or moderate. Reading YouTube chat still needs no login.
- YouTube chat now strikes through deleted messages and the messages of users
  who were timed out or banned, and a message you delete is struck through right
  away.
- While logged in to YouTube, the moderation buttons always show in YouTube
  chats, because YouTube offers no way to check whether you moderate a chat. In
  a chat you don't moderate, using them shows YouTube's permission error.
- YouTube usercards: the moderation buttons now work, are labelled "Hide user"
  and "Unhide" (which is what YouTube's ban does), explain what each does, and
  no longer appear for the channel owner or moderators, who can't be banned.
- The title bar shows your logged-in YouTube account next to Twitch and Kick.
- Tab keyboard shortcuts: Ctrl+T opens a new tab, Ctrl+Tab and Ctrl+Shift+Tab
  cycle tabs, Ctrl+1–8 jump to a tab by position (Ctrl+9 to the last), and
  Ctrl+, opens settings.
- Right-click a chat message to copy the message, the username or your
  selection.
- The "jump to newest" pill shows how many new messages arrived while you were
  scrolled up.
- A new tab opens straight into choosing its channels.
- YouTube tabs without a name now show the channel handle, name or video id
  instead of the full link.

### Improvements

- Kick chat now connects over Kick's new realtime service (the one kick.com
  itself switched to), falling back to the old connection if needed.
- The settings window is easier to use: Enter submits fields, pages open at
  the top, deleting asks for confirmation, the Channels page uses cards, and the
  font size has a reset button.
- Buttons and controls use the purple accent, with tidier Panels, theme,
  usercard, Log out and mod-button settings.

### Fixes

- Large Kick gift bombs now show as one gift event with the full count, instead
  of several partial events.
- Kick subscriptions now show the subscriber's message when they attach one.
- Messages attached to Kick events (shared resubs, Kicks gifts) now show the
  chatter's badges and 7TV emotes like normal chat.

## v0.7.5

### Features

- Kick channels now show their active chat restrictions (slow mode,
  followers-only, emote-only, subscribers-only) as soon as you join, instead of
  only after a mode changes.
- Kick Kicks gifts that include a message now show that message under the gift
  event, with the sender's name color and emotes.
- Kick's newer badges, such as the per-channel Kicks gifter tiers, now appear
  before usernames.

### Fixes

- Kick resubscriptions now appear in the events panel. Kick sends most resubs
  as a shared "celebration" chat message, which was previously shown as a
  plain chat line; it now shows as a sub event with the chatter's message
  attached, in live chat and in the join history.
- Kick level badges now only show for chatters who have chosen to display them,
  matching kick.com.

## v0.7.3

### Features

- Localized Twitch display names now include the account login in parentheses
  in chat, attached event messages and reply threads.
- Twitch cheers now show animated cheermotes with colored Bits amounts and
  appear in the events panel. Channel-specific cheermotes load when logged in,
  and standard Cheer artwork is available for anonymous readers.

## v0.7.2

### Fixes

- Twitch watch streaks now display attached chat messages, including the viewer's
  name, badges, color and emotes, in live chat and history.
- Twitch moderator anniversaries now display the name of the moderator sharing
  them in chat and the events panel, and preserve attached messages.

## v0.7.1

### Fixes

- Fixed delayed or missing Kick chat caused by an outdated Pusher connection.
  Backseater now discovers Kick's current connection settings on every reconnect.
- Kick now confirms the live chat subscription before loading history, preventing
  failed connections from repeatedly showing old messages as new chat.
- Kick connection and subscription failures now report the server's error so
  connection problems are visible while Backseater retries.

## v0.7.0

### Features

- Added read-only TikTok LIVE chat. Enter a username or LIVE URL in tab settings
  to follow a channel without logging in. Use a dedicated TikTok tab or merge
  it with Twitch, Kick and YouTube; your channels are saved for the next launch.
- TikTok chat includes native emote messages and badges, with gifts,
  subscription updates and follows shown in the events feed.
- See TikTok live status, stream titles and viewer counts. Connections recover
  automatically, and offline channels are checked for new streams.

### Fixes

- Names in attached event-panel messages now line up with the notification
  above, with the extra left border and indentation removed.
- Quiet TikTok streams stay connected instead of reconnecting unnecessarily.
- Invalid TikTok channel URLs show a helpful error, and chatters with missing
  profile details still have a visible name.
- Read-only tabs now show a clear status instead of a message input, and
  unsupported reply buttons are hidden on read-only chat messages.
- Tabs that include the same channel now share its connection and chat processing,
  reducing duplicate work while keeping each tab's sending destination separate.
- Viewer lists render only visible rows, and mentions and search results update
  incrementally as chat arrives or expires, keeping busy channels more responsive.
- Deleted messages now update in open search results without waiting for new chat.
- Settings, usercards, viewer lists and search windows keep their own input and
  editing state, so working in one panel does not interfere with another.
- The image cache now evicts off-screen images as it reaches its 1 GiB memory
  budget, while keeping visible images loaded.

### Development

- Added regression coverage for shared channel sources, image-cache eviction,
  independent settings windows, viewer lists, mentions and search updates.

## v0.6.2

### Features

- Twitch subscriber badge tooltips now identify Tier 2 and Tier 3 subscriptions,
  including when the badge image falls back to a lower month milestone.
- Links in event descriptions and attached messages are now clickable, using
  the same confirmation dialog as chat links.
- Attached messages in the events panel now show a clickable, colored author
  name inside an inset block, making them easier to distinguish from event details.

### Fixes

- Chat metadata updates now remeasure only the affected rows, preserving the
  scroll position while viewer counts, moderation marks and cosmetics change.
- Local and app-wide mentions feeds now render only visible rows, preserve the
  reading position as older entries expire, and use the configured chat font size.
- Incoming chat no longer rebuilds an open emote picker. Animated emote previews
  share downloads with their full animations while loading a still frame first.
- 7TV cosmetics lookups now share requests across channels, limit concurrent
  work and cache growth, and run without blocking incoming chat. Per-channel
  moderation and cosmetics records are also pruned as messages leave the buffer.

### Development

- Added regression coverage for chat scroll preservation, mentions rendering,
  emote-picker stability, shared image downloads and bounded cosmetics caches.

## v0.6.1

### Features

- Animated Twitch subscriber GIFs now display in chat, including history,
  reconnect backfill, pinned messages and suspicious-user messages. GIF captions
  remain available for copying and searching. This adds receiving and display;
  sending GIFs is not yet supported.

### Fixes

- Reconnecting to Twitch now picks up a fresh login or changed permissions even
  when you sign back into the same account. Old connections are cancelled before
  replacements start, and closing the last view of a channel stops its background
  connection tasks.
- Concurrent Kick requests now share a single token refresh. Temporary refresh
  failures preserve the login instead of signing you out; expired or revoked
  refresh tokens still require logging in again.
- Chat queues and the amount of work processed per UI update are now bounded,
  preventing unbounded backlogs and long processing bursts in busy chats while
  preserving queued moderation events.
- Image downloads and animation decoding now have size and work limits, with
  still-image fallbacks for animations that exceed the decoding budget.
- Link previews now limit cached entries and simultaneous requests, time out
  stalled fetches, and share cached results for links to the same video or clip.
  Twitch, Kick and YouTube previews validate the actual host and URL structure
  instead of matching lookalike links.
- Twitch now shows the reason when a chat message is rejected or held for
  moderation, including slow mode, subscriber/follower restrictions, verification
  requirements, timeouts and rate limits. Press Up to recall the message for
  editing and retry; a newer draft is preserved.

### Development

- Windows CI now runs headless GUI interaction tests covering input history and
  draft restoration, keyboard completion and focus, autocomplete, and the emote
  picker. Regression coverage also checks rejected-message feedback and retry.
- Updated the `time` dependency to 0.3.47; building from source now requires
  Rust 1.88 or newer.
- Added a Twitch feature comparison and roadmap in `docs/TWITCH_FEATURE_REVIEW.md`.

## v0.6.0-beta.3

### Fixes

- Chat search (Ctrl+F) now matches only message text; a query no longer
  returns every message a user sent just because their name contains it.

## v0.6.0-beta.2

### Features

- Pick which channel events play a sound: every event kind in a tab's
  events-panel settings (Subscriptions, Gifts, Raids / Hosts, Bits / Kicks,
  Channel points, …) now has a bell toggle next to its checkbox, so a raid or
  a gift bomb can ping you the way a mention does. Sounds are off by default
  and per tab; a mass gift plays a single ping for the whole batch, never one
  per recipient, and an event pings once even when the same channel is open in
  several tabs or popped-out windows.
- The event-kind list (with its bells) is available even when the events panel
  itself is turned off — events still show in the chat log, and now they can
  ping without the panel.
- Streamer mode's sound muting now covers event pings too (the setting is
  labeled "Mute alert sounds while active").

### Fixes

- Changing a tab's events-panel filters now applies to that tab's popped-out
  windows too; popouts used to keep the filters they were opened with.

## v0.6.0-beta.1

### Features

- Choose what Backseater may do with your Twitch account when you log in.
  The Account settings now offer three permission tiers — **Chat only**
  (read and send messages), **Basic moderation** (ban/timeout, delete
  messages, pin messages, viewer list), and **Full moderator** (warnings,
  announcements, chat modes, the AutoMod queue, suspicious users, and the
  rich mod-action feed) — plus a separate **Broadcaster tools** add-on
  (/raid and granting mod/VIP, for your own channel). Twitch's consent
  screen lists only what you picked, so a chat-only login shows just a few
  harmless lines instead of the full moderator list.
- Anything your login tier doesn't cover is hidden in the app — mod buttons,
  the hover 📌, the viewer list, and slash-command suggestions all follow the
  permissions you actually granted instead of failing with an API error.
- The Twitch account row shows what your login can do ("basic moderation",
  "full moderator + broadcaster", …), and a new Permissions… button lets you
  re-login at a different tier any time.
- Existing logins are untouched: a token from before this version keeps
  everything visible and working exactly as before.

### Fixes

- Jumping to a chat message (from search or a mention) no longer lands it
  hidden underneath the floating pinned-message cards at the top of the log.

## v0.5.5

### Features

- Suspicious-user marks (Twitch "Low Trust", visible to moderators): messages
  from monitored or restricted chatters get a distinct row tint and a
  MONITORED / RESTRICTED tag, including Twitch's extra context like "likely
  ban evader · banned in 2 shared channels". Restricted users' messages —
  which Twitch withholds from normal chat — now appear in your feed as marked
  rows, and a mod changing someone's treatment posts a notice.
- New mod commands `/monitor`, `/restrict`, and `/unmonitor` (alias
  `/unrestrict`) set or remove a user's suspicious-user treatment; they also
  work as custom mod-button commands.
- These need new Twitch permissions, so log out and back in once to enable
  them; until then chat keeps working and the marks just stay off.

### Changes

- The chat-search shortcut moved from Ctrl+R to Ctrl+F, and now also works
  while the cursor is in the message box.

## v0.5.0

### Features

- Reply threads on Twitch and Kick. Click a reply's "↪ replying to" line to open
  a thread panel showing the whole conversation, and when you start a reply the
  bar above the message box shows the full thread you're joining. Usernames in
  both are clickable to open a usercard.
- Link previews. Twitch and Kick clips and YouTube videos posted in chat show a
  preview card — title, channel, and view count with a thumbnail — as a hover
  tooltip or an inline card under the message (Appearance → Link previews;
  Streamer Mode can hide the thumbnail while you're live).
- YouTube Super Chats, new memberships, and gifted memberships now render like
  Twitch resubs: the donor's comment appears as its own chat line under a compact
  "Name · sent $5.00" header instead of being flattened into the event text.
- A new title bar shows which accounts you're logged into on Twitch and Kick at a
  glance (dimmed when logged out), with the settings gear moved up next to them.
- An optional setting briefly flashes a tab in the platform's color when one of
  its channels goes live (Appearance).
- Compact chat mode packs message rows tighter to fit more lines on screen
  (Appearance, off by default).
- A mod-only "Mod card ↗" link in the Twitch usercard opens twitch.tv's moderator
  viewer card for that user, and "Open profile" is renamed "Channel".
- Joining a Twitch channel now backfills up to 800 recent lines (Chatterino's
  depth), including replayed subs, raids, and announcements as faded event rows,
  with day dividers marking where a new calendar day starts. Reconnects on both
  Twitch and Kick backfill the messages missed while disconnected.
- The chat-mode bar now shows Kick's chat restrictions too (emote-only,
  sub-only, slow, followers-only), updating live as moderators toggle them.
- Chat search: press Ctrl+R (or right-click a tab → Search) to search that
  tab's buffered chat history in its own window. Results look like real chat
  rows (badges, emotes, name colors) and narrow as you type; clicking one
  jumps the chat log to that message and flashes it.
- Pressing Escape closes the search, settings, and viewer-list windows.

### Fixes

- YouTube standard emoji now show as the emoji character instead of leaking the
  raw `:shortcut:` text.
- Two tabs sharing the same Twitch channel — or editing a tab's Kick/YouTube
  channel while keeping its Twitch one — no longer silently stop that channel's
  Twitch chat.
- Chatters who never picked a name color get their stable Twitch-assigned color
  instead of one shared default, badges no longer vanish for the whole session
  when a badge fetch hiccups, and 7TV name paints apply to the join backlog.
- The events panel no longer shows a stray sub badge next to a sub's attached
  message, and `/slow` explains Twitch's 3–120 second range instead of
  surfacing a raw API error.
- Smoother long sessions: the mentions and events panels no longer rescan the
  whole chat buffer every frame.
- Switching tabs (and opening the app or a popout window) now focuses the
  message box, so typing and shortcuts like Ctrl+R work immediately without
  clicking into the view first.

## v0.4.5

### Features

- Inactive tabs are marked unread (bold, un-dimmed name) when new live chat or
  events arrive, cleared when you select the tab; join-backlog history never
  triggers it.
- The AutoMod held-message chatter name and the pin banner's message author and
  pinning-moderator names are now clickable, opening that user's usercard.
- Messages sent by redeeming Twitch's built-in "Highlight My Message" channel-point
  reward now show as a highlighted row with a HIGHLIGHTED tag, in their own color
  you can set under Settings → Themes on a custom theme.
- Right-click a chatter's name in chat to reply to them: their `@name` is added
  to the message box (with sensible spacing) and the send target switches to
  their platform.
- Usernames in event rows are clickable — the actor, any @mentions, and the
  author and mentions of a sub/resub's attached message all open that user's
  usercard.
- The usercard header has an Open-profile link that opens the chatter's profile
  page on Twitch, Kick, or YouTube.
- The chat-mode bar's placement is now Off / Top / Bottom (defaults to Top)
  instead of a plain on/off toggle.

### Fixes

- Watch-streak rows now show the real streak length from Twitch's data instead of
  accidentally reading digits out of the chatter's username (a viewer like
  `user67` with an 80-stream streak showed 67).
- A failed Twitch unban of a user who wasn't banned now shows as a muted notice
  instead of a red error row.
- Tightened the gap between words in chat so spacing reads evenly across the log,
  mentions, AutoMod rows, event rows, and reply previews.
- Raised the username contrast floor so dim blue/red/purple names that sat just
  below readable on the darkened chat log are nudged legible while keeping their hue.
- Tabs wrap onto multiple rows instead of scrolling horizontally, so every tab
  stays visible at once (Chatterino-style); the scroll strip and arrows are gone.
- The account-wide Twitch emote set is fetched once for the whole app instead of
  once per tab, fixing a flood of rate-limit errors when many empty tabs were
  open. A rate-limit is now told apart from a missing-permission error in the log.
- Chat line height follows the font's real metrics instead of a fixed multiple,
  tightening line spacing with a little breathing room between messages.
- Accounts whose name starts with `@` (like some bots on Kick and YouTube) now
  match ignore / suppress / highlight / mention rules and Kick moderation lookups.
- The settings content area shows a persistent scrollbar when a category runs
  past the bottom of the window, so it's clear there's more below.
- Settings pickers were redesigned: Off/Top/Bottom, streamer mode, and mod-button
  mode are now dropdowns, and the mod-button platform scope and the Text/Regex/User
  add-mode selector are segmented pill controls.

## v0.4.0

### Features

- Per-message mod buttons: a customizable button strip on the left of chat rows
  in channels you moderate. The stock Delete / Ban / Timeout 10m buttons are
  seeded on first run; add your own in Settings → Mod Buttons with any slash
  command or plain chat text (bot commands work) — known commands target the
  row's author or message automatically, and `{user}` / `{msg-id}` placeholders
  are available for custom placement. Buttons can be reordered, edited, scoped
  to one platform, and shown Always, on hover, or not at all. Clicks act on the
  clicked row's platform regardless of the send-target toggle.
- A curated icon set for mod buttons — one lucide icon per mod action (ban,
  delete, warn, pin, monitor, restrict, and four timeout styles plus three warn
  styles for telling multiple buttons of the same kind apart) — or type any
  text/emoji as the button face.
- Custom mod buttons can also be added to the usercard's moderation panel
  (user-targeting commands only), scoped per platform.
- @mentions in chat are clickable: clicking `@name` in any message opens that
  user's usercard on the message's platform, whether or not they've chatted —
  someone we've seen gets a fully filled card right away, anyone else gets a
  card whose account stats load in (or report that no such user exists).
- Pause chat on hover (Settings → Appearance, off by default): the log holds
  still while your pointer is over it — a "Chat paused" pill shows — and jumps
  to the newest messages when you move away. A log you scrolled up yourself
  never pauses or jumps.
- A suppress tier next to ignore (Settings → Highlights): messages matching a
  suppress term stay in chat but render at a configurable low opacity, so
  they're easy to skip while still readable.
- Per-user ignore and suppress: a `user:[platform/]name` term filters a whole
  user (optionally on one platform), with a Text / Regex / User add-mode
  selector in the editor so you don't have to type the syntax.
- The mentions panel jumps to a clicked mention's message in the chat log and
  briefly flashes it; if it has aged out of the buffer, a transient note says so.
- Channel-point redemptions that include a message now show that message under
  the "X redeemed …" notification, with badges and emotes intact.
- Deleting single messages on Kick works again, now through Kick's new official
  API (`/delete` or a delete mod button). Log out and back in on Kick to grant
  the new permission it needs.
- `/timeout` accepts an optional reason after the duration, on both platforms.
- Command aliases (`/untimeout`, `/viewers`, `/user`, …) are listed as their
  own rows in the `/` autocomplete popup so they're discoverable.
- Message timestamps can be hidden independently for the chat log, events
  panel, and mentions panel (Settings → Appearance).
- The chat-mode bar can be moved to the top of the chat panel instead of above
  the message box (Settings → Appearance).
- Tabs redesigned as compact chips: the active tab gets an accent tint and
  underline, inactive ones a recessed fill, and closing a tab moved into its
  right-click menu so it can't be hit by accident.
- The main window's and usercard window's position and size are remembered and
  restored on the next open (when the same display is still connected).
- The pin banner, collapsed-pin chip, and hover pin button use a proper pin
  icon instead of the 📌 emoji.

### Fixes

- Kick mod actions (usercard ban/timeout panel, the mod-button strip, mod-only
  command autocomplete) now show only when you actually moderate the Kick
  channel, checked automatically at connect and login (the broadcaster always
  counts) and refreshed from your own messages' badges — previously any Kick
  login showed them everywhere. No mod on either platform = no button-strip
  space reserved at all.
- Kick pin/unpin is disabled with a clear notice instead of failing with an
  authentication error — Kick's API doesn't offer pinning to third-party apps
  yet (the delete fix above came from Kick adding exactly such an endpoint, so
  pinning will return if Kick does the same).
- Mod buttons whose command can't run on a row's platform (like a Twitch-only
  `/warn` on a Kick message) now gray out instead of failing when clicked.
- Text/emoji mod-button faces are no longer struck through on rows of banned
  users.
- Slash commands taking a user or channel accept a leading `@` (`/unban @name`,
  `/ban`, `/timeout`, `/warn`, `/shoutout`, `/raid`, …) instead of failing to
  find the account.
- A Kick-only tab defaults its send target to Kick, and the send-target toggle
  only appears when the tab has both a Twitch and a Kick channel.
- The live viewer count now appears as soon as a stream goes live, instead of
  sometimes staying blank until the first periodic update.
- Adding an ignore term now cleanly collapses the matching messages already on
  screen, instead of leaving blank gaps where they were.
- The selected theme in Settings → Themes is clearly distinguishable in dark
  mode (accent tint, left accent bar, and a more visible swatch ring).
- Hover effects and tooltips no longer stick around when the mouse leaves the
  window.
- The tab tooltip's uptime/last-seen rolls into days at 24h, so 46h reads
  "1d22h" instead.

## v0.3.0

### Features

- Slash commands: typing `/` opens an autocomplete popup with the commands available
  for the current send target — moderation (`/ban` `/timeout` `/unban` `/delete`
  `/warn` `/clear`), chat modes (`/slow` `/followers` `/subscribers` `/emoteonly`
  `/uniquechat` and their `off` variants), `/announce` (with color variants), `/mod`
  `/vip` `/shoutout` `/raid` `/me` `/usercard` `/chatters`, and a twitch.tv-style
  `/pin [duration] <message>` that sends the message and pins it. Mod-only commands
  are hidden unless you moderate the channel; broadcaster-only ones unless it's your
  channel. Log out and back in on Twitch to grant the new permissions the commands
  need.
- Chat-mode bar: active chat restrictions (followers-only, sub-only, emote-only,
  slow, unique) show as chips above the message box.
- Twitch `/announce` announcements now appear as highlighted announcement rows
  (megaphone header, the announcement's color as the row accent), with an
  Announcements toggle in the events-panel filter.
- Your Twitch sub emotes from other channels now work in autocomplete and are cached
  for an instant warm start (needs a fresh Twitch login).
- Redesigned usercard: fixed header and actions with a scrolling recent-messages
  section, platform icon, and a copyable user ID. Timeouts got preset chips (1s–2w,
  capped at 7d on Kick) plus a custom-duration box; `/timeout` accepts the same
  duration strings ("90s", "1h30m", "3d").
- Redesigned chat surface: deeper dark/light palettes, full-width accent-bar highlights
  for mentions / first messages / events / going-live, a "FIRST MESSAGE" pill,
  browser-style tab chips, and auto-hiding scrollbars.
- The message box moved inside the chat panel, with the send-target toggle and emote
  button built into it; the viewer-list button moved to the new status bar.
- New live status bar above chat: each live platform's icon, channel, and viewer count
  (animated rolling number, plus a Total when more than one platform is live). Toggle
  it in Appearance settings.
- Redesigned settings window: an icon category rail, grouped setting cards with
  switches, and platform-logo account rows. Tab settings got the same layout
  (Channels / Panels / Highlights pages).
- Logging in and out moved to Settings → Account; the /login, /logout, /kicklogin,
  and /kicklogout commands were removed.
- Redesigned events panel: compact rows (kind-colored dot, timestamp, platform logo,
  bold actor + condensed detail), Twitch mass-gift recipients collapsed under one
  expandable announcement, condensed watch-streak rows, gifters' lifetime gift totals
  on mass-gift rows, and per-tab "Hide sub messages" / "Collapse gift batches"
  switches. Kick gift bombs in chat name at most three recipients plus "and N others".
- Pinned messages: floating collapsible banner cards, and pinning/unpinning now
  confirms with a message preview (in popout windows too).
- The tab live tooltip is a compact stream card, so long category names no longer
  overflow it.
- The global Mentions tab can be renamed in Highlights settings.
- Twitch usercards have a Warn section: type a reason and the chatter must
  acknowledge the warning before they can chat again.

### Fixes

- A user who was banned and later unbanned before you joined no longer shows their
  new messages struck through — replayed bans from chat history now only strike
  messages from before the ban.
- Mentions inside a sub/resub's attached message now feed the Mentions tab and the
  alert sound, and mentions are no longer silently missed once the message buffer
  is full.
- `/pin` can pin a message that starts with a number without reading it as a
  duration (start it with `--`).
- Muted mention terms played the alert sound again after an app restart.
- In the autocomplete popup, Tab now inserts the highlighted candidate and Up/Down
  navigate the list; pressing Down with a typed draft (outside history browsing)
  clears it.
- `/followers` reads a bare number as minutes like twitch.tv (`/followers 10` =
  10 minutes, previously seconds) and accepts `0` for no minimum follow age.
- Every announcement color (`/announceblue` `/announcegreen` `/announceorange`
  `/announcepurple`) is listed in the autocomplete popup, and completing a color
  no longer inserts `/announceblue` in its place.

## v0.2.2

- New app logo (window, taskbar, installer, and shortcuts).
- Mention sound alerts (opt-in): enable "Play a sound on mention" in Highlights settings.
  Each term chip (including your account names) has a bell button to mute just that term,
  and streamer mode silences all pings by default (changeable in Streamer Mode settings).
- New About settings category: app version, the beta-updates opt-in, GitHub /
  release-notes links, and an "Open install folder" button.
- After an update applies, a one-time banner announces the new version with a
  "What's new" link; the update banner links to the release notes too.

## v0.2.1

- The app version is shown in the settings sidebar (pre-release builds are marked "beta").
- New option "Get beta updates": opt into pre-release builds; betas move to the
  next stable release automatically.
- The emote image cache moved out of the install directory, and uninstalling now removes it.

## v0.2.0

First installable release.

- Windows installer (`Backseater-win-Setup.exe`) and portable build, published on GitHub Releases.
- Automatic updates: the app checks for new releases in the background and shows a
  "restart to apply" banner.
- The app itself: tabbed multi-platform live chat for Twitch, Kick, and YouTube — merged
  per-tab feeds, 7TV/BTTV/FFZ emotes, badges, events, moderation tools, pinned messages,
  themes, highlights/ignores, streamer mode, and more.
