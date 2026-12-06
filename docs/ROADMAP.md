# Rustgram Roadmap

The guiding principle: **maximum lightness and speed.** Every feature is measured against fixed
performance budgets, and every new dependency is chosen for size and speed first.

Effort: **S** — under an hour, **M** — a few hours, **L** — a day or more.
🦀 — pure Rust, ⚙️ — C/C++ or a Windows system component (only where no equal Rust option exists).

## Key decisions

1. **Speed foundation first (Stage 0).** Live media will multiply the load. The message feed, the image
   cache and file downloads need to scale before animations land, otherwise every feature gets built twice.
2. **Measure from day one.** Benchmarks and profiling come first, not last: without numbers there is no way
   to find a bottleneck or notice a regression.
3. **Video is split by codec.** Media Foundation handles MP4 (H.264/HEVC: GIFs, videos, round video messages)
   with hardware decoding and zero added binary size. Video stickers (WebM VP9 with transparency) are decoded
   in pure Rust by `vp9dec`: the Windows VP9 decoder is a Microsoft Store extension that may be missing and
   does not decode the alpha channel. `vp9dec` replaced the planned libvpx (C): of five pure-Rust VP9
   decoders tested on a 512×512 sticker with alpha, all were bit-exact with libvpx and `vp9dec` was the
   fastest (~1.1 ms per frame, color and alpha) and the cheapest in CPU cycles. **GIFs are decoded once, not on every loop:** even with hardware decoding the
   Media Foundation pipeline costs ~1–2 ms of CPU per frame, so a looping GIF goes through the same frame
   cache as stickers (NV12, LZ4), and replaying it costs ~0.13 ms per frame.
4. **Voice messages in pure Rust.** symphonia does not decode Opus natively (only through a libopus adapter),
   so we use `ogg` + `opus1` (bit-exact with libopus, ~1000× real time). Audio is decoded at the clip's own
   bandwidth (16 or 24 kHz) and Windows resamples it to the device, which makes pitch-preserving 1.5×/2×
   playback (`wsola`) 4–7× cheaper than at 48 kHz.
5. **Animations through a frame cache.** A sticker is rendered once at display size; frames are
   LZ4-compressed on disk and replaying them is just decompression — the same approach Telegram Desktop uses.
6. **Formatting via Slint `StyledText`** — one element per paragraph instead of one element per word.

---

## Current bottlenecks

| Issue | Where | Impact |
|---|---|---|
| Any change rebuilds the whole feed (`set_vec`), re-running grapheme segmentation and emoji detection for every message | `ui.rs` → `rebuild_messages`, `build_item` | Opening a chat and loading history scale linearly with feed length; noticeable UI stalls at 10,000 messages |
| Text with emoji is laid out in a `FlexboxLayout` with one element per word | `ui.rs` → `emoji_piece`, `chat.slint` → `SegView` | Since Stage 2 only *lines that contain emoji images* are split into words; every other paragraph is a single `StyledText` |
| Images and avatars accumulate in a `HashMap` and are never evicted | `ui.rs` → `images`, `avatars` | RAM and VRAM grow with every opened chat |
| Every image download starts with an extra `get_messages_by_id` call | `tg.rs` → `get_media`, `load_image` | One extra server round trip per photo, plus FLOOD_WAIT risk |
| Photos load in order ("latest 80"), not by visibility | `ui.rs` → `request_images` | Fast scrolling downloads what is already off-screen |
| Nothing is shown until a photo is downloaded | — | Feels slow, although preview data is already inside the message |
| Local search is `instr(ulower(text))` — a full scan calling a Rust function per row | `store.rs` → `search` | Seconds on a million messages |
| One SQLite connection behind a `Mutex`, and the UI thread reads from it too (replies in `build_item`) | `store.rs` → `db()` | While the worker writes a large batch (history sync), the UI waits |
| Emoji are stored as thousands of tiny PNG files | `emoji.rs` | NTFS and Windows Defender are slowest exactly on small files |

What already works well and stays: grammers instead of TDLib, Slint with ahead-of-time compiled UI,
SQLite in WAL mode, mimalloc, fat LTO, local-first chat opening, batched event delivery.

---

## Stage 0 — speed foundation

Measured with `rustgram.exe --bench` on the big demo database (2,000 chats, a 100,000-message chat,
2,000 messages loaded into the feed). Times are for the UI thread.

| Metric | Before | Now |
|---|---|---|
| Local search | 250–340 ms | **4–11 ms** |
| Load 100 older messages | 1–21 ms, growing with the feed | **~1.2 ms, constant** |
| Reopen a chat with 2,000 loaded messages | 22 ms | **~1 ms** |
| Server refresh of an open chat | full rebuild | **0.03 ms** (changed rows only) |
| Window on screen | ~350 ms | **~190 ms**; the Telegram connection starts at ~5 ms, in parallel |
| Photo decode + resize (800×600) | ~17 ms | **~8 ms** (resize 11.7 → 2.2 ms) |
| Avatars in memory (2,000 chats) | all decoded at startup (~200 MB) | **only visible ones** (9 rows = 0.9 MB) |
| 1,000 small cached images read | 40 ms (files) | **10 ms** (SQLite) |
| Memory (RSS) | 142 MB | **50 MB** |

| Item | How | Status |
|---|---|---|
| **Benchmarks** | Own zero-cost `perf` module (`--perf`, `--bench`): spans, startup marks, frame times, CPU and RSS. `--demo --big` builds the big database once. Tracy can be added later behind a feature if needed | ✅ |
| **Performance budgets** | Chat list visible < 300 ms after launch, chat opens < 50 ms, any UI-thread step < 8 ms (120 Hz), ≤ 150 MB RAM with a 10,000-message chat open | ✅ tracked |
| **Incremental feed** | Custom `slint::Model` (`FeedModel`): older pages are inserted at the top with one `row_added` notification; a server refresh patches only the rows that changed | ✅ |
| **Software renderer by default** | Slint's software renderer looks identical, starts ~150 ms faster and saves ~70 MB of RAM (no OpenGL driver). *Settings → Hardware acceleration* switches to OpenGL (FemtoVG) for very large screens | ✅ |
| **Separate read-only SQLite connection** | WAL lets reads run in parallel with writes, so the UI never waits for a history sync | ✅ |
| **Full-text search** | FTS5 (`unicode61`), contentless: the text isn't duplicated. Row keys are ordered by message date, so "newest first" is an index walk that stops after N hits | ✅ |
| **Instant photo previews** | Stripped thumbnails (100–300 bytes inside the message) are stored with the message and shown blurred immediately, before any download | ✅ |
| **Downloads without the extra request** | The file location (DC + `InputFileLocation`) is stored with the message; photos download straight from the right DC. On an expired file reference the message is refetched once | ✅ |
| **Visibility-driven loading** | `ListView` only creates rows that are on screen, so a row asks for its image when it appears. The worker queue is LIFO and drops requests from chats that were closed | ✅ |
| **Texture cache with a budget** | 160 MB LRU; other chats are evicted first | ✅ |
| **Parallel chunked downloads** | grammers 0.12 already downloads files over 10 MB with 4 parallel workers. Left: progress, queue and cancel (Stage 6) | ✅ built in |
| **Windowed feed** | Not needed at current numbers (48 MB with 2,000 loaded messages). Revisit if memory grows | ⏸ |
| **Small files into a database** | Emoji and avatars live as BLOBs in `cache.db` (4× faster reads than separate files, no per-file antivirus scans); old file caches migrate on first access. Photos and stickers stay files — the viewer and "open" need real paths | ✅ |
| **Lazy avatars** | A chat row asks for its avatar when it appears on screen; two background threads read and decode from `cache.db` (LIFO), and only misses go to the network — straight to the avatar's DC. 32 MB LRU | ✅ |
| **Faster image resizing** | `fast_image_resize` (SIMD): JPEGs are resized as RGB before the RGBA conversion — 5× faster than `image::thumbnail` | ✅ |
| **Startup** | The remaining ~165 ms is Slint's backend init (winit + system font discovery via fontique) — outside our code. The Telegram worker now starts before it, so connecting overlaps with UI init | ✅ |
| **Stripped avatar thumbnails** | Avatars also carry stripped thumbnails; showing them would give blurred avatars even before the first download. Small win after the first run, since avatars are cached | ⏳ optional |
| **Build flags** | `panic = "abort"` was dropped: a panic in one background task would then kill the whole client. A separate `x86-64-v3` build stays optional | — |

## Stage 1 — live media

Measured with `rustgram.exe --bench` (software renderer). CPU time is counted in CPU cycles
(`QueryProcessCycleTime`): the usual 15.6 ms process timer misses short wake-ups such as the audio thread,
so it under-reported light loads.

| Metric | Value |
|---|---|
| Render all frames of a sticker (once, in the background) | **3–13 ms** |
| Serve one frame to the UI (LZ4 decompression) | **~0.09 ms** |
| CPU while 4 stickers play at 30 fps | **+6–7% of one core** over idle, the same for TGS and video stickers (was about twice that before the pre-rendered background) |
| Memory for stickers | **+3 MB** |
| Decode a voice message (Opus) | **~1000× real time** — 11 s of audio in 11 ms (`opus-decoder` needed 1.9 s) |
| CPU while a voice message plays at 1× | **≈ idle** (0.9% of one core in total; the WASAPI stream itself costs ~0.13%) |
| CPU at 1.5× / 2× (WSOLA) | **+1.6% of one core** at 24 kHz (~5.7% if it ran at 48 kHz) |
| First play | **~21 ms** to open the audio device, on the audio thread — the UI never waits |
| Memory while playing / binary size | **+3 MB** / **+0.5 MB** (`opus1` ~420 KB, `cpal` ~100 KB, `wsola` ~9 KB) |
| Decode a GIF once (3 s, 75 frames, 320×240) | **~35 ms** (the first one in a session ~100 ms while Media Foundation starts) |
| Serve one GIF frame to the UI (LZ4 + NV12 → RGB) | **~0.13 ms** (NV12 → RGB itself 0.02 ms with `yuvutils-rs`, 0.4 ms with a plain loop) |
| CPU while 2 GIFs play at 25 fps | **+3.6% of one core** over idle — mostly drawing; decoding on every loop would cost 1–2 ms per frame |
| Memory for GIFs / binary size | **~5 MB** per 3-second 320×240 GIF in the frame cache, plus ~14 MB once Media Foundation is loaded / **+80 KB** |
| Render a video sticker once (WebM VP9 + alpha, 512×512, 60 frames → 180 px) | **120–180 ms** in the background, one sticker at a time; ~0.6 MB of frames. The animation cache is shared by all chats, so going back to a chat does not render its stickers again |
| Binary size for video stickers | **+0.56 MB** (`vp9dec`) instead of libvpx and its configure/nasm build |
| Start a round video (decode all of its audio, open the video) | **40–50 ms** on the round thread; its first frame as the preview **~17–20 ms** |
| CPU while a round video plays at 1× | **7–8% of one core** in total: the H.264 decoder ~3%, the round thread (composing frames) ~2%, the UI thread ~2.5–3% (one 240 px blit 30 times a second, was 5.5% with Slint clipping and drawing the ring), audio ~0.5% |
| Media viewer: paging | **6 of 6** steps showed the sharp photo at once (neighbours pre-decoded); a step costs **0.1–0.3 ms**; decoding a photo at window size **4–6.5 ms** in the background; the viewer holds **~4.4 MB** (current photo and neighbours); binary **+0.13 MB** |
| Media viewer: video with sound (640×360, 30 fps) | Starts in **6–36 ms** once the file is local. While playing, CPU was the same as a round video and ~1.6× two GIFs; UI thread **~4.5%** of one core, the player thread **~2.4%**. Measured while a game kept the machine at ~85% load: that run also put GIFs at 7.6% vs 4.5% on an idle machine, so on an idle machine expect **~8%** of one core in total. Hiding the interface under the viewer more than halved UI time per frame. Audio queue **~0.4 MB**; binary **+0.23 MB** |
| Albums (demo: 18 messages, 4 albums) | **6 feed rows**; the chat opens in **0.4 ms**; 11 visible photos decoded at cell size take **1.1 MB** (~12 MB at the usual 640 px); binary **+0.16 MB** |
| Memory while a round video plays / binary size | **+19 MB** while playing (decoders; most of it is freed when it stops) / **+0.24 MB** — a second `fast_image_resize` call with another pixel format cost +1.7 MB of code, so frames are scaled by our own 40-line bilinear filter |

| Item | How | Status |
|---|---|---|
| **Shared animation engine** | One app-wide 30 fps ticker (`App.anim-tick`) that runs only while the open chat has animations and the window is visible. Each visible row derives its frame from the tick, so all stickers change frames in a single redraw, and rows off screen cost nothing. **Frame cache**: a sticker is rendered once at display size in the background; frames are stored LZ4-compressed (3–20% of raw) in a 64 MB per-chat budget; playback is decompression only | ✅ |
| **Pre-rendered window background** | Profiling the animation showed the real cost: two 1000×1000 radial gradients recomputed per pixel under every dirty region. The background (color, dot pattern, glows) is now rendered once per window size on a background thread (~9 ms) and blitted. Also speeds up scrolling and hover redraws | ✅ |
| Animated stickers (TGS) | gzip via `flate2` + `zlib-rs` 🦀; rendering with **ThorVG 1.1** ⚙️ (`thorvg-sys`, Lottie loader only, compiled from vendored sources with `cc` — no cmake). Chosen over rlottie: newer, faster, full Lottie spec. Stickers load by visibility and play at 30 fps | ✅ |
| Animated emoji | Same pipeline as stickers | ⏳ |
| Loop setting | Like Telegram's "Loop animated stickers": play once and stop to save CPU | ⏳ optional |
| **Video stickers (WebM VP9 with alpha)** | Our own minimal WebM/EBML reader (`matroska-demuxer` does not expose `BlockAdditional`, where the alpha stream lives) → two **`vp9dec`** 🦀 decoders, color and alpha → YUV + alpha → premultiplied RGBA with `yuvutils-rs` → `fast_image_resize` to display size → the same LZ4 frame cache and 30 fps ticker as TGS. Rendered once per sticker; an undecodable sticker shows its emoji. Video emoji arrive with custom emoji (Stage 2) on the same path | ✅ |
| **GIFs (MP4 H.264/HEVC)** | **Media Foundation** ⚙️ through the `windows` crate (already in the tree via `cpal`): no DLLs, no FFmpeg. The Windows video processor scales straight to display size and outputs NV12; sources above 720p decode on the GPU (D3D11/DXVA — 8× less CPU than software at 720p), smaller ones in software (faster wall time). Each GIF is decoded **once** into the shared frame cache (NV12 + LZ4, 1.5 bytes per pixel, 32 MB cap per clip — longer clips drop frames), then plays through the 30 fps animation ticker like a sticker; NV12 → RGB with `yuvutils-rs` 🦀 (AVX2). Loads and plays by visibility; "Play GIFs automatically" can be turned off. Windows N editions lack the codec — suggest the Media Feature Pack there | ✅ |
| Videos in the feed | A preview from the message itself (stripped thumbnail, then the ~320 px JPEG thumbnail through the image loader — the video file is not downloaded) with ▶ and the duration. A click downloads the file and opens it in the system player until in-app playback with sound arrives with the media viewer | ✅ |
| **Voice messages** | `ogg` 🦀 → **`opus1`** 🦀 → `wsola` 🦀 (pitch-preserving 1.5×/2×) → `cpal` 🦀 (WASAPI). The file (tens of KB) is split into Opus packets in memory and decoded inside the audio callback 20 ms at a time — decoded audio is never stored, seeking jumps to a packet. Each clip decodes at its own bandwidth (16/24 kHz, from the packets' TOC byte) and Windows resamples it (`AUTOCONVERTPCM`, default-quality SRC), so no `rubato`. The waveform comes from `DocumentAttributeAudio.waveform` (5-bit samples) without downloading the file; the file downloads on the first click from the stored location. The audio device is open only while playing (+5 s after a pause). The next voice message plays automatically; "listened" is sent only outside ghost mode. `opus-decoder` was rejected: it computes the CELT FFT as an O(N²) DFT and runs 185× slower | ✅ |
| **Round video messages** | The MP4 (1–3 MB) downloads with the "load photos automatically" setting; its first frame is the preview. A click plays it in place. **Audio**: Media Foundation decodes the whole AAC track at once, straight to 24 kHz mono (the Source Reader's built-in Windows resampler), and hands it to the voice-message player — output, pause and pitch-preserving 1.5×/2× come for free. **Video**: decoded frame by frame (no frame cache — rounds last up to a minute), NV12 straight from the H.264 decoder (no Windows video processor: in real time it cost ~0.4 ms of CPU per frame and +13 MB), and each frame is shown when the **audio clock** reaches it (the playback position minus the output latency reported by WASAPI). Pause, seeking and speed-up therefore apply to the picture automatically and cannot drift. The round thread composes the whole frame: its own bilinear downscale, the circle with an anti-aliased edge and the progress ring — Slint just blits it 1:1 (a rounded clip plus a vector arc cost ~1 ms of UI-thread time per frame in the software renderer). The next voice or round message plays automatically. Rejected: GPU decoding (half the CPU, but +50 MB of RAM for D3D11), `MF_LOW_LATENCY` (saves ~9 MB, but returns B-frame streams in decode order) | ✅ |
| **Albums** | Photos and videos in a row with the same `grouped_id` become **one feed row**: the first message is the row, the rest are cells of its mosaic; the caption comes from whichever message has one, time and read marks from the last. The layout is a port of Telegram's algorithm (`album.rs`, as in Telegram Desktop's `grouped_layout.cpp` and the mobile apps): fixed schemes for 2–4 items by their proportions, and for 5+ (or very wide shots) a search over 2–4 rows for the height closest to 4/3 of the width — albums look exactly as in the official apps. Each cell asks for its picture when it appears on screen and the picture is **decoded at the cell's size** (about a tenth of the memory of the usual 640 px previews); a picture that arrives updates only its cell, not the row. Stripped thumbnails show while photos load. A new member of an album extends its row; an album cut by a history page boundary is merged on prepend. Delete and forward act on the whole album, edit and edit history on the message with the caption | ✅ |
| **Media viewer: photos** | Pages through all photos and videos of the chat (←/→, side arrows, "3 of 12", caption). The full-size photo (the largest size, not the ~800 px one shown in the feed) downloads from a location saved when the message is parsed — no extra request. Each photo is decoded **at the size it is shown** (window size, never above the original); neighbouring ±1 photos are pre-decoded, so paging is instant; only the current photo and its neighbours stay in memory. Wheel zooms around the cursor (up to 8×), drag pans, double click toggles 2.5×; the full resolution is decoded only when the zoom needs it. While the sharp photo decodes, the feed picture is shown stretched | ✅ |
| **Media viewer: video with sound** | ▶ in the viewer downloads the video once into the media cache — 512 KB parts, 4 in parallel like grammers' own downloader, but **with progress** ("3.2 of 18 MB"). Playback shares the round-video player (`player.rs`): frames are decoded one by one (no frame cache — videos are long), scaled to the window by the Windows video processor (on the GPU above 720p), and shown when the **audio clock** reaches them, so pause, seeking (click on the bar) and 1.5×/2× stay in sync. The audio is **streamed**: the player thread decodes it two seconds ahead into a small queue the audio callback reads from (`audio::Live`, ~0.4 MB), instead of decoding an hour of audio into memory; a seek is a request the player thread carries out. A video without sound runs on a silent clock. While the viewer is open, the window background and the interface under it are not drawn: otherwise every video frame or zoom step repainted the feed under the translucent overlay | ✅ |
| Voice recording (optional) | `cpal` capture + Opus encoding. There is no pure-Rust encoder on par with libopus, so this needs libopus ⚙️ | ⏳ M |

## Stage 2 — messages like in Telegram

| Item | How | Effort |
|---|---|---|
| **Formatting** | Entities are stored in the database as is — grammers' own TL serialization, no new dependencies (`entities` column, migration v5). For display the text is split into **blocks** — plain text, quotes (accent bar and tint), code blocks (monospace, language label) — and inline styles become markdown that Slint 1.19 parses into `StyledText`: bold, italic, underline, strikethrough, inline code (monospace on a capsule), links. One element per paragraph instead of one per word; only lines with emoji images stay split into words, each styled word being its own `StyledText`. Telegram entities may overlap freely while markdown must nest, so the text is cut into runs with one set of styles each, every run opening and closing its own; all ASCII punctuation is escaped and the delimiters are padded with zero-width spaces, so CommonMark's flanking rules can never leave literal asterisks. UTF-16 entity offsets are converted to bytes. **Links**: URLs, text links, e-mail and phone open outside; `#hashtags` open the in-chat search; `/commands` go into the input field; `@mentions` resolve to a chat (`contacts.resolveUsername`) and open it if it is in your list. **Spoilers** are covered with noise (▒) until the message is clicked. Premium custom emoji still show their fallback emoji (separate item below). Measured: **~20 µs** per formatted message (median, worst 0.35 ms), a chat of 7 formatted messages builds in **0.5–1.1 ms**; binary **+0.6 MB** — Slint's own markdown parser and `StyledText` renderer, which LTO had dropped while unused | ✅ |
| **Reactions** | Stored as is — TL `MessageReactions` without the "who reacted" list (`reactions` column, migration v6) — and kept current from `updateMessageReactions`; short ("min") updates keep our own mark. Under the message: chips with the Telegram emoji image and a count ("1,2K"), ours highlighted; inside the bubble for text, below it for photos, albums, stickers and round videos. A click sets or removes your reaction **at once** locally, and the server's answer then corrects the counts (grammers' `send_reactions` drops that answer, so the request is our own). Hovering a message shows a reaction button that opens a quick panel; the list comes from `messages.getAvailableReactions`, cached in the database by `hash`, with Telegram's usual set until it arrives. Slint's context menu cannot host a custom strip, hence the hover button. Paid (⭐) reactions are never sent by a click — they cost money. Still to do: reaction animations through the Stage 1 engine, custom-emoji reactions as images. Opening a chat and loading history did not slow down (median 0.55 ms and 1.4 ms per 100 messages); binary **+0.23 MB** | ✅ |
| Pinned message | Bar under the header with #1/#3 switching, pin/unpin | S |
| Channels | View counters, author signatures, comments, a mute/unmute button instead of the input field | M |
| Multi-select | Forward or delete in bulk | M |
| "Read at 16:35" in the menu | `messages.getOutboxReadDate` | S |
| Link previews | Telegram delivers the preview inside the message (`messageMediaWebPage`); the client never fetches websites itself | S |
| Premium custom emoji | Batched `messages.getCustomEmojiDocuments` (up to 200 ids per call), then the shared frame cache | M |

## Stage 3 — navigation and search

| Item | How | Effort |
|---|---|---|
| Global search with tabs (Chats, Channels, Media, Links, Files, Music) | Local FTS5 and the server (`messages.searchGlobal`) run in parallel: local results appear instantly, server results stream in. A row of recent contacts | M |
| Media, files and links tabs in the profile | `messages.search` with filters (`inputMessagesFilterPhotoVideo` etc.); a grid of stripped thumbnails | M |
| Chat menu "⋮" | Notifications, auto-delete, clear history, block, delete | S |
| Hotkeys | Ctrl+K — search, Ctrl+↑/↓ — switch chats | S |

## Stage 4 — settings and personalization

| Item | How | Effort |
|---|---|---|
| Message font size (slider), 12/24-hour time | — | S |
| Light, dark and system theme; accent color | Colors live in a Slint global, switching is instant without a restart | M |
| Wallpapers | Telegram pattern wallpapers are gzip-compressed SVG: decompress and render with Slint's built-in SVG renderer (resvg 🦀). The pattern is rasterized once per window size, not every frame | M |
| Profile editing, privacy, active sessions, folder management | — | L |

## Stage 5 — power-user features

| Item | How | Effort |
|---|---|---|
| Ghost: don't mark stories as viewed | — | S |
| Ghost: "read on reaction" | — | S |
| "Deleted only" filter in a chat | A partial index `messages_deleted` already exists | S |
| Export the deletion log | JSON (`serde_json` is already a dependency) and HTML | S |
| Auto-save photos before deletion | Builds on Stage 0: the file location and stripped thumbnail are already stored, so even if the full photo wasn't downloaded in time, the blurred preview survives. Disk quota and per-chat selection | M |
| Edit history with highlighted changes | Word-level diff via `imara-diff` 🦀 | S |

## Stage 6 — reliability and scale

| Item | How | Effort |
|---|---|---|
| Multiple accounts | One database per account, a shared media `cache.db` (deduplicated by file id) | L |
| Downloads with progress, queue and cancel | UI on top of the Stage 0 parallel downloader | S |
| Emoji images in chat list previews | Single line, so segments are enough | S |
| Emoji images in the input field | Slint's `TextInput` can't embed images, so this needs a custom text editor. Keep the system emoji font for now | L |
| Installer | Portable zip + `cargo-packager` 🦀 (NSIS/MSI) | S |
| Code signing | Requires a paid certificate (e.g. Azure Trusted Signing); unsigned builds trigger SmartScreen warnings | S |
| Regression guard | Run the Stage 0 benchmark on the demo database before every release and compare with previous numbers | S |

---

## Target stack

| Area | Choice | |
|---|---|---|
| Protocol | grammers | 🦀 |
| UI | Slint, software renderer by default, OpenGL optional | 🦀 |
| Database and search | SQLite (WAL, FTS5 trigram) via rusqlite | ⚙️ |
| Allocator | mimalloc | ⚙️ |
| JPEG / WebP / PNG | zune-jpeg, image-webp, png (via `image`) | 🦀 |
| Resizing | fast_image_resize | 🦀 ✅ |
| In-memory cache | quick_cache | 🦀 |
| Frame compression | lz4_flex | 🦀 ✅ |
| gzip (TGS, wallpapers) | flate2 + zlib-rs | 🦀 |
| Lottie (TGS) | ThorVG (`thorvg-sys`) | ⚙️ ✅ |
| VP9 + alpha (video stickers) | own WebM reader + vp9dec | 🦀 ✅ |
| H.264 / HEVC (GIFs, video, round messages) | Media Foundation (`windows` crate) + yuvutils-rs | ⚙️ system + 🦀 ✅ |
| AAC (round messages) | Media Foundation, resampled to 24 kHz mono by Windows | ⚙️ system ✅ |
| Opus (voice) | ogg + opus1 | 🦀 ✅ |
| Audio | cpal + wsola (resampling by Windows) | 🦀 ✅ |
| SVG (wallpapers) | resvg inside Slint | 🦀 |
| Edit diff | imara-diff | 🦀 |
| Profiling | tracing + tracy | 🦀 |

**Deliberately avoided:** FFmpeg (tens of megabytes of DLLs and slow builds), GStreamer, WebView.
Skia only if Stage 0 benchmarks show a gain worth the extra size and build complexity.

**Revisited every six months:** pure-Rust Lottie (`velato`, `rasterlottie`) — once a complete replacement
exists, ThorVG goes away.

## Order of work

1. Stage 0 is done; next is the animation engine.
2. ~~Animation engine → TGS → voice → GIF and video previews → WebM stickers → round videos → albums → media viewer~~ ✅ — Stage 1 is done (optional items left: animated emoji, the loop setting, voice recording).
3. Stage 2: formatting first (spoilers, quotes and custom emoji depend on it), then reactions.
4. Stages 3–6 in any order.

## References

- [Slint: winit backend and renderers](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit/)
- [Slint: StyledText and `styled-text`](https://docs.slint.dev/latest/docs/slint/reference/property-types/strings/)
- [Symphonia 0.6 — Opus only via libopus](https://docs.rs/crate/symphonia/0.6.0/source/README.md)
- [opus-decoder — pure-Rust Opus](https://docs.rs/crate/opus-decoder/0.1.1/source/README.md)
- [wsola — pure-Rust time stretching](https://docs.rs/crate/wsola/0.1.0)
- [rasterlottie — Lottie subset](https://docs.rs/crate/rasterlottie/0.2.0/source/README.md), [velato — Lottie for vello](https://docs.rs/crate/velato/0.11.0)
- [vp9dec — clean-room pure-Rust VP9 decoder](https://crates.io/crates/vp9dec)
- [Firefox: VP9 on Windows needs the Store extension](https://bugzilla.mozilla.org/show_bug.cgi?id=1757823), [Blender: native VP9 decoders drop alpha](https://developer.blender.org/T80769)
