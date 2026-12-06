<div align="center">

# Rustgram

**A lightning-fast Telegram desktop client for Windows, written in Rust.**

Ghost mode · Saved deleted messages · Full edit history · Native GPU UI · No Electron, no TDLib, no WebView

![Rustgram](docs/screenshot.png)

</div>

---

## Why Rustgram

Official desktop clients are either heavy (Electron/WebView) or tied to a huge C++ codebase.
Rustgram is a single small native executable that starts instantly, stays light on memory,
and adds the privacy features power users actually want.

> The user interface is in **Russian**. Translations may come later.

## Features

- 👻 **Ghost mode** — never sends *read receipts*, *online* status or *typing…*.
  Every part can be toggled separately, plus an optional *"mark as read when I reply"*.
- 🗑 **Deleted messages are kept** — they stay in the chat with a red *"deleted at …"* mark,
  and a global log collects deletions from every chat. Deletions that happened while the
  client was closed are detected too.
- ✏️ **Full edit history** — every previous version of every edited message, one click away.
- 📜 **Whole chat history offline** — older messages load as you scroll, and one button downloads
  an entire conversation into the local database for instant offline search.
- ✅ **Read everything** — all chats, groups, channels, mentions and reactions with a single click
  (toolbar or tray menu).
- ❤️ **Reactions** — under every message with counts; set or remove yours with a click or from the quick
  panel that appears on hover (paid reactions are never sent by accident).
- ✍️ **Formatting like in Telegram** — bold, italic, underline, strikethrough, code and code blocks, quotes,
  spoilers, clickable links, mentions, hashtags and bot commands.
- 😀 **Telegram-style emoji**, stickers and saved GIFs in a side panel; **animated (TGS) and video (WebM)
  stickers play right in the chat** (rendered once, replayed from a compressed frame cache).
- 🎬 **GIFs play in the chat** (decoded once by the Windows video engine, replayed from a frame cache);
  videos show a preview with the duration.
- 🎤 **Voice messages play in the chat** — waveform, seeking, and 1.5× / 2× speed that keeps the
  voice natural (no chipmunk effect). In ghost mode the sender doesn't see that you listened.
- 📹 **Round video messages play in the chat** with sound: a progress ring, the same 1.5× / 2× speed,
  and the next voice or round message plays automatically. The picture follows the audio clock,
  so pause and speed-up can never drift out of sync.
- 🖼 **Albums** look the way Telegram draws them — the same mosaic layout algorithm, one row in the feed,
  and every photo is decoded only at the size of its cell.
- 🔍 **Media viewer** — page through every photo and video of a chat with ←/→; the full-size photo is decoded
  at the size of your window and its neighbours in advance, so paging is instant; wheel zoom with
  full resolution on demand, drag to pan. **Videos play right in the viewer with sound** — seeking,
  1.5× / 2× speed, download progress; long videos are streamed, not loaded into memory.
- 👤 Contact profile panel, Telegram folders and archive,
  server-side and local search (including deleted messages), reply / edit / delete / forward / copy,
  file and photo sending, downloads, Windows notifications, tray icon, drafts,
  online and typing indicators.

## Built for speed

| Layer | Technology |
|---|---|
| Protocol | [grammers](https://github.com/Lonami/grammers) — MTProto implemented in pure Rust, no TDLib |
| UI | [Slint](https://slint.dev) — ahead-of-time compiled UI, virtualized lists; a fast software renderer by default (~50 MB RAM), OpenGL optional |
| Storage | SQLite in WAL mode with a separate read connection and FTS5 full-text search |
| Concurrency | tokio — network and disk never block the UI; updates are coalesced into batches |
| Media | ThorVG for animated stickers; pure-Rust VP9 for video stickers; Media Foundation (built into Windows, GPU decoding) for GIFs and round videos; a pure-Rust audio stack for voice messages (Opus, time-stretch, WASAPI) |
| Allocator | mimalloc |
| Build | Rust 2024, fat LTO, single codegen unit |

Opening a chat is instant: the local copy is shown first, then quietly refreshed from the server —
only the rows that actually changed are redrawn. Photos show a blurred preview straight from the message
while the full image downloads directly from the right data center, and only for what is on screen.

Avatars and images are loaded only for what is visible, small files live in one SQLite cache instead of
thousands of files, and the connection to Telegram starts before the window is even created.

Measured on a 100,000-message chat and 2,000 chats: window on screen in **~190 ms**, local search in
**4–11 ms**, loading 100 older messages in **~1.2 ms**, **~50 MB** of RAM. Run the benchmark yourself:

```powershell
rustgram.exe --bench   # builds a big demo database once, writes results to data\rustgram.log
```

Voice messages decode at **~1000× real time** and are played straight from the Opus packets — the
decoded audio is never kept in memory, and the audio device is only open while something is playing.

Performance work is ongoing — see the [roadmap](docs/ROADMAP.md) for the speed budgets
and what comes next (pinned messages, channels, custom emoji).

## Getting started

### 1. Get your API keys

Every third-party Telegram client needs its own developer keys. It's free and takes a minute:

1. Sign in at <https://my.telegram.org> with your phone number (the code arrives in Telegram).
2. Open **API development tools**.
3. Fill in *App title* (e.g. `Rustgram`), *Short name* (`rustgram`), *Platform*: `Desktop`,
   then click **Create application**.
4. Paste **api_id** and **api_hash** into Rustgram on first launch.

The keys are stored only on your machine, in `data\settings.json`. Never share them.

### 2. Build and run

```powershell
cargo run --release
```

The binary is `target\release\rustgram.exe`. Rustgram is fully portable — everything lives
in a `data` folder next to the executable:

| Path | Contents |
|---|---|
| `rustgram.db` | session, chats, messages, deleted messages, edit history |
| `settings.json` | api_id / api_hash and preferences |
| `cache.db` | cached avatars and emoji |
| `media\` | cached photos, stickers, GIFs, video previews, voice and round video messages |
| `downloads\` | downloaded files |
| `rustgram.log` | log file |

Want to look around without signing in? Run `rustgram.exe --demo` — it uses a separate
`data\demo.db` with sample chats, animated stickers, GIFs, albums, voice and round video messages.

Closing the window minimizes Rustgram to the tray; quit from the tray menu.

## How ghost mode works

| Setting | What the client does |
|---|---|
| Don't send read receipts | Skips `messages.readHistory` when a chat is opened. A *"Read (N)"* button lets you mark it manually |
| Hide online status | Sends `account.updateStatus(offline)` right after every action and once a minute |
| Don't send typing | Never calls `messages.setTyping` |
| Read when I reply | Marks the chat as read when you send a message |

Note: anything you send is still visible to the other side, and Telegram may briefly show you
online before the client sends the offline status.

## Limitations

- A deleted message can only be shown if the client received it before deletion
  (it was running or had seen that chat earlier).
- Secret chats and calls are not supported (grammers doesn't implement them).
- Voice and round video messages stop when you switch to another chat (there is no mini player yet).
- New accounts can only be registered in the official app.

## Building from source

Requires stable Rust. On Windows either toolchain works:
`x86_64-pc-windows-gnu` with gcc from MSYS2, or `x86_64-pc-windows-msvc` with Visual Studio Build Tools.

Animated stickers are rendered by [ThorVG](https://www.thorvg.org), compiled from source during the build.
Its Rust bindings are generated with bindgen, which needs **libclang**. With MSYS2:

```bash
pacman -S mingw-w64-ucrt-x86_64-clang-libs
```

and point the build at it, e.g. in `.cargo/config.toml`:

```toml
[env]
LIBCLANG_PATH = "C:/msys64/ucrt64/bin"
BINDGEN_EXTRA_CLANG_ARGS = "-IC:/msys64/ucrt64/lib/gcc/x86_64-w64-mingw32/16.2.0/include -IC:/msys64/ucrt64/include"
```

```
src/
  main.rs     — entry point, logging
  tg.rs       — Telegram worker: login, updates, ghost mode, deletions/edits, media
  store.rs    — SQLite: chats, messages, deletions, edits
  session.rs  — grammers session stored in the same database
  ui.rs       — glue between the UI and the worker
  config.rs   — settings and paths
  emoji.rs    — Telegram-style emoji images
  anim.rs     — animated stickers: ThorVG rendering, LZ4 frame cache
  album.rs    — album mosaic layout (Telegram's algorithm)
  format.rs   — message formatting: Telegram entities → blocks of Slint StyledText
  reactions.rs — message reactions: storage, counts, setting your own
  audio.rs    — voice messages: Ogg Opus decoding, WSOLA time-stretch, WASAPI output
  video.rs    — GIFs: Media Foundation decoding to NV12 frames; frame-by-frame video streams
  player.rs   — video with sound (round messages, the media viewer): frames on the audio clock
  webm.rs     — video stickers: WebM reader, VP9 + alpha decoding (vp9dec)
  background.rs — window background pre-rendered per window size
  cache.rs    — SQLite cache for small files (emoji, avatars)
  loader.rs   — background avatar loading
  perf.rs     — benchmarks (--perf, --bench)
  thumb.rs    — instant blurred photo previews
  demo.rs     — sample data for --demo
ui/           — Slint UI (*.slint) and icons
```

## Emoji

Emoji in the panel and in messages are the same images Telegram uses: they are fetched on demand
from `web.telegram.org` (exactly like Telegram Web does) and cached locally.
Messages consisting of 1–3 emoji are shown large.

## License

[GPL-3.0](https://www.gnu.org/licenses/gpl-3.0.html). UI icons in `ui/icons/tg` come from
[Telegram Web K](https://github.com/morethanwords/tweb) (GPL-3.0). The UI is built with
[Slint](https://slint.dev), used under GPL-3.0. Rustgram is an unofficial client and is not
affiliated with Telegram.
