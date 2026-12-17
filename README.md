# Backseater

A multi-platform live-chat desktop client in Rust + [GPUI](https://www.gpui.rs/)
(the UI framework behind the Zed editor) with
[gpui-component](https://github.com/longbridge/gpui-component).

One window, many tabs: each tab merges **Twitch**, **Kick**, **YouTube**, and
**TikTok LIVE** chat into a single feed, with third-party emotes, badges, moderation, and the
creature comforts of a mature chat client.

## Features

- **Tabs** — each tab is an independent channel set (Twitch and/or Kick and/or
  YouTube and/or TikTok), with its own merged feed and send target. Tabs persist and restore;
  a tab can be popped out into its own OS window (a live mirror sharing the same
  buffer and connection).
- **Twitch** — chat over IRC (one shared read + one shared write connection for
  the whole app), native emotes, animated subscriber GIFs, sub/VIP/mod badges,
  recent-message backlog on join, send + `/ban` `/timeout` `/unban` `/delete` via Helix, an EventSub
  moderator feed (rich mod notices + AutoMod allow/deny), pinned messages,
  viewer list (mod-only, per Twitch's API rules), and usercards with follow/sub
  age.
- **Kick** — chat over its realtime (Centrifugo) WebSocket, inline + subscriber badges, public
  events (subs, gifts, hosts, kicks, reward redemptions), history backlog,
  pinned messages, send + ban/timeout via the public API, usercards.
- **YouTube** — anonymous live-chat reading via InnerTube (no API key, no
  quota): messages, custom channel emojis, membership badges, Super Chats /
  memberships / gifts as event rows. Logging in with a Google account adds
  sending messages, deleting messages, and timing out or banning users through
  the official YouTube Data API.
- **TikTok LIVE** — anonymous read-only chat by username or LIVE URL, native
  emote messages and badges, gifts/subscriptions/follows in the event feed,
  viewer counts and live status, automatic reconnect and offline polling.
  Uses the unofficial PirateTok connector; no TikTok login or API key is needed.
- **Emotes** — 7TV, BTTV, and FFZ (global + per-channel), animated emotes play
  at their real cadence (including while the window is unfocused), an emote
  picker with search, tab-completion for emote and chatter names, and 7TV
  cosmetics (name paints + badges).
- **Chat niceties** — colored names with contrast correction, mentions + links,
  reply threads, first-message highlight, mentions panel (per-tab or all-tabs),
  ignore list, per-user highlights, event feed panel, clean ban/timeout/delete
  strikes.
- **OBS Chat Overlays** — each tab can host its own local browser-source overlay
  (`127.0.0.1:38280` or LAN for dual-PC setups) with independent filtering
  (hide bots, `!commands`, and optionally events), message cap + auto-fade, and
  live font/color/custom-CSS styling.
- **App** — dark/light/custom themes, any installed font, streamer mode
  (auto-detects OBS etc.), settings and usercards as real child OS windows, a
  disk-backed self-evicting image cache, a virtualized log that stays smooth in
  fast chats, and OAuth tokens stored in the OS keyring (Windows Credential
  Manager) rather than plaintext files.

## Credits

Backseater is heavily inspired by **[Chatterino2](https://github.com/Chatterino/chatterino2)**
and **[Mergerino](https://github.com/Fixlation/Mergerino)** (a Chatterino fork with
Kick/YouTube support). It is not a
port — no code is shared — but a lot of the functionality, protocol knowledge,
and design ideas come from studying them: the shared IRC connection model, the
channel/view split, third-party emote handling, image-cache eviction and sizing
strategy, the global animation tick, streamer mode, the recent-messages backlog,
and many smaller behaviors. Thanks to those projects and their contributors.

## Architecture

```
crates/
  core/      # platform-agnostic domain model (Message, MessageElement, ...)
  platform/  # the expandability seam: ChatSource trait + ChatEvent
  twitch/    # Twitch: shared IRC, Helix, EventSub, badges, history
  kick/      # Kick: realtime WebSocket (Centrifugo/Pusher), REST, badges, history
  youtube/   # YouTube: anonymous InnerTube live-chat reader + Data API send/moderation
  tiktok/    # TikTok: anonymous PirateTok WebSocket reader
  emotes/    # EmoteRegistry + EmoteProvider trait (7TV / BTTV / FFZ)
  preview/   # LinkPreviewProvider trait + cache (YouTube video, Twitch/Kick clip previews)
  auth/      # OAuth flows (Twitch, Kick, Google) + OS-keyring and JSON persistence
  app/       # GPUI binary: bridge, rendering, tabs, settings, windows
worker/      # Cloudflare Worker holding the Kick OAuth client secret
site/        # Home page + privacy policy served at backseater.trausi.dev
```

The design goal: **adding a platform = implement one trait + one message
builder, with zero UI changes.** Connectors emit platform-tagged `ChatEvent`s
over a channel; the UI renders `Message` tokens without knowing where they came
from. Networking runs on one tokio runtime, bridged to GPUI's own executor.

Processed sources are shared by platform and channel, including when tabs merge
different channel combinations. Each feed receives bounded replay and live
updates while keeping its own send target. Settings, usercards, viewer lists, and
search windows own their inputs and editing state. Viewer lists are virtualized;
mentions and search results update incrementally as chat arrives or expires.

The shared image cache grows on demand with a 256 MiB decoded-memory budget,
evicting the least recently used off-screen images first. Images still displayed
in any window stay pinned, so visible images can temporarily exceed that budget.
Compressed bytes remain disk-cached for reloads.

## Build & run

Windows is the primary target (GPUI's DirectX backend). Requires:

- Rust via rustup (MSVC toolchain) + Visual Studio Build Tools with the C++ workload
- **NASM** (`winget install NASM.NASM`) and **LLVM** (`winget install LLVM.LLVM`,
  with `LIBCLANG_PATH` set to its `bin` dir) — the Kick crate's `wreq` client
  builds BoringSSL from source

Use Visual Studio's Developer PowerShell for x64, with NASM on `PATH`.

```sh
cargo build --locked                 # whole workspace
cargo test --workspace --locked      # unit + headless GUI interaction tests
cargo run --locked -p backseater      # run the app
```

[`rust-toolchain.toml`](rust-toolchain.toml) pins Rust **1.99.0**, Clippy, and
rustfmt for both local development and CI. Rustup selects it automatically in
this checkout, without changing your global default. Remove any directory or
`RUSTUP_TOOLCHAIN` override when using the project toolchain. Run `rustup show`
to install missing components and confirm the selection.

We recommend running the same validation as CI from PowerShell before pushing,
so you can catch failures locally:

```powershell
./scripts/check.ps1                 # formatting, Clippy, then all tests
./scripts/check.ps1 -Check clippy    # one check: fmt, clippy, or test
./scripts/check.ps1 -Check release   # optional optimized app build
```

The script stops at the first failure and uses the checked-in lockfile for all
dependency resolution. Run `cargo fmt` from the repository root to fix workspace
formatting; the vendored connector is excluded. CI keeps Clippy and tests in
one Windows job and only compiles an optimized executable when a release is needed.

The workspace supports Rust **1.99** and newer. When upgrading the compiler,
update the toolchain pin and workspace `rust-version` together, then run the full
check script and the release build. `Cargo.lock` changes whenever dependencies
or the workspace version change, and belongs with that change.

Channels are set per tab (right-click a tab → Settings). Logging in to Twitch,
Kick or YouTube is done from Settings → Account. Logs are written to
`%LOCALAPPDATA%\backseater-cache\backseater.log` (overwritten each launch) and to the
terminal that started the app; set `BKS_DEBUG=1` for debug output.

Twitch and Kick login work in any build. YouTube login uses a Google OAuth
client that is compiled into release builds only, so a local build shows it as
"Not available in this build" unless you set `BKS_YOUTUBE_CLIENT_ID` and
`BKS_YOUTUBE_CLIENT_SECRET` (a Google Cloud "Desktop app" client with the
YouTube Data API v3 enabled) before starting the app.

Kick discovers its current Pusher app key and region on each connection, and
confirms the live subscription before loading history. To check that connection
without opening the GUI (no login or chat sending):

```sh
cargo run --locked -p bks-kick --example read_kick_chat -- goes 60
```

To add TikTok, enter `@username` or `https://www.tiktok.com/@username/live` in
the tab's TikTok field and save. Leave the other channel
fields blank for a TikTok-only tab, or fill them to merge chats. Offline channels
are checked every 30 seconds. TikTok sending, login, and moderation are not
supported; private or restricted streams may be unavailable anonymously.

TikTok uses a **locally patched copy** of [PirateTok/live-rs](https://github.com/PirateTok/live-rs), vendored under
its 0BSD license. We fixed Windows build-script path handling and adjusted connection,
error, history, and subscription event handling. The exact upstream revision and patches are documented in
[`vendor/piratetok-live-rs/UPSTREAM.md`](vendor/piratetok-live-rs/UPSTREAM.md).
It relies on TikTok's unofficial protocol, so service changes can interrupt it.
The same connector can be tested without opening the GUI:

```sh
cargo run --locked -p bks-tiktok --example read_chat -- username 60
```

## GUI tests

The chat view has automated interaction tests that run with `cargo test` and on
every pull request in the Windows CI job. To run only these tests:

```sh
cargo test --locked -p backseater gui_
```

The suite exercises the production `ChatView` through GPUI's simulated keyboard
and mouse input: sent-message history and draft restoration, Tab completion and
focus, autocomplete selection and dismissal, and emote-picker search/insertion.
It uses a fixed offline channel, a logged-out test session, and an in-memory image
cache. It does not load your saved settings/accounts or connect to chat services.
No desktop session or GPU is needed at test runtime (the normal build prerequisites
still apply).

These tests check interaction behavior and layout hit targets, not screenshot
appearance or native Windows window management. Test fixtures and helpers live in
`crates/app/src/chatview/gui_tests.rs`; picker controls expose debug selectors so
mouse tests use their rendered bounds instead of hard-coded screen coordinates.

## GPUI dependency pinning

GPUI is unpublished, so `crates/app/Cargo.toml` pins `gpui`/`gpui_platform`/
`reqwest_client` to the exact `zed-industries/zed` revision that the chosen
`gpui-component` revision is built against. Bump both together.

## License

[MIT](LICENSE)
