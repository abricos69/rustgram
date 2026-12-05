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
   with hardware decoding and zero added binary size. Video stickers (WebM VP9 with transparency) go through
   libvpx: the Windows VP9 decoder is a Microsoft Store extension that may be missing and does not appear
   to decode the alpha channel.
4. **Voice messages in pure Rust.** symphonia does not decode Opus natively (only through a libopus adapter),
   so we use `ogg` + `opus-decoder`. Pitch-preserving 1.5×/2× playback uses `wsola`.
5. **Animations through a frame cache.** A sticker is rendered once at display size; frames are
   LZ4-compressed on disk and replaying them is just decompression — the same approach Telegram Desktop uses.
6. **Formatting via Slint `StyledText`** — one element per paragraph instead of one element per word.

---

## Current bottlenecks

| Issue | Where | Impact |
|---|---|---|
| Any change rebuilds the whole feed (`set_vec`), re-running grapheme segmentation and emoji detection for every message | `ui.rs` → `rebuild_messages`, `build_item` | Opening a chat and loading history scale linearly with feed length; noticeable UI stalls at 10,000 messages |
| Text with emoji is laid out in a `FlexboxLayout` with one element per word | `ui.rs` → `rich_lines`, `chat.slint` → `SegView` | Hundreds of elements per long message: slow layout, imprecise wrapping |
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

| Item | How | Effort |
|---|---|---|
| **Benchmarks and profiling** | `tracing` + `tracing-tracy` 🦀 behind a `profile` feature (absent from regular builds). A `--demo --big` database with 2,000 chats and 100,000 messages. Metrics: time to first frame, chat open, scroll frame time, RAM | S |
| **Performance budgets** | Chat list visible < 300 ms after launch, chat opens from the database < 50 ms, frame < 8 ms (120 Hz), ≤ 150 MB RAM with a 10,000-message chat open. Every later feature is checked against these numbers | — |
| **Windowed feed** | The model holds ~300 messages around the viewport and slides while scrolling. A custom `slint::Model` with precise `row_added`/`row_removed` notifications instead of `set_vec`. A new message is a `push`, an edit is a single `set_row_data` | M |
| **Message preparation off the UI thread** | Graphemes, emoji, entities, reply previews and line widths are computed by the worker when a message is stored; the UI receives a ready structure. The UI thread never touches SQLite | M |
| **Separate read-only SQLite connection** | WAL allows reads in parallel with writes, so reads never wait for a history sync | S |
| **Instant photo previews** | Every photo already carries a stripped thumbnail (`PhotoStrippedSize`, type `i`, 100–300 bytes of header-less JPEG). Rebuild the JPEG header from Telegram's template, decode in microseconds and show a blurred preview immediately, with no network — just like the official apps. Same for avatars (`stripped_thumb`). Stored in the database with the message | S |
| **Downloads without the extra request** | Store the file location (id, access_hash, file_reference, dc_id, sizes) when a message arrives and download directly via `upload.getFile`. On `FILE_REFERENCE_EXPIRED`, refetch the message. Saves one round trip per photo | M |
| **Visibility-driven loading** | Priorities: visible → ±1 screen → the rest. Anything that scrolled away before its download started is cancelled | S |
| **Texture cache with a budget** | Byte-sized LRU (`quick_cache` 🦀), around 200 MB RGBA. Off-screen images are evicted; showing them again re-decodes from disk in milliseconds | S |
| **Parallel chunked downloads** | 512 KB – 1 MB parts, 4–8 requests in flight, separate connections to the file's DC; uploads likewise via `saveBigFilePart`. Large files download several times faster. First check what grammers 0.12 already does, add the rest on top of `upload.getFile` | M |
| **Small files into a database** | Emoji, avatars and sticker thumbnails (up to ~100 KB) live as BLOBs in a separate `cache.db` instead of thousands of files: SQLite reads small blobs faster than the file system, and Defender doesn't scan them. Large files (photos, videos, documents) stay on disk | M |
| **Full-text search** | FTS5 with the `trigram` tokenizer (case-insensitive substring search) over `messages.text`, kept in sync by triggers. Milliseconds instead of a full scan | S |
| **Faster image decoding** | Resize with `fast_image_resize` 🦀 (SIMD) instead of `thumbnail`, straight to display size and premultiplied RGBA. Decoders are already pure Rust: zune-jpeg and image-webp inside `image` | S |
| **Renderer chosen by numbers** | Compare FemtoVG/OpenGL (current), FemtoVG/WGPU (D3D12) and Skia using the benchmarks above. Skia has the best text and color emoji fonts but adds weight, and building it with the GNU toolchain is uncertain. Keep the software renderer as a fallback for machines without a GPU | S |
| **Build flags** | `panic = "abort"`. An optional second build with `-C target-cpu=x86-64-v3` (AVX2) speeds up SIMD decoders but won't run on CPUs older than ~2013 | S |

## Stage 1 — live media

| Item | How | Effort |
|---|---|---|
| **Shared animation engine** | One ticker for the whole app; only visible items animate; everything pauses when the window is minimized. Decoding runs on a pool of 2–4 background threads. **Frame cache**: a sticker is rendered once at display size, frames are compressed with `lz4_flex` 🦀 as deltas to the previous frame and written to disk; replaying is decompression only. Identical stickers in the feed share one frame stream. TGS, WebM, GIFs, reactions and custom emoji all run on this engine | M |
| Animated stickers (TGS) and animated emoji | gzip via `flate2` with the `zlib-rs` 🦀 backend. Rendering with **rlottie** ⚙️ — the engine Telegram Desktop uses, best TGS compatibility — built statically with MSYS2 gcc. No complete pure-Rust Lottie renderer exists yet: `velato` requires vello/wgpu, `rasterlottie` supports a subset. The engine sits behind a trait so it can be swapped later | L |
| Video stickers and video emoji (WebM VP9 with alpha) | `matroska-demuxer` 🦀 + **libvpx** ⚙️ (C, builds with gcc) decoding both the color stream and the alpha stream (BlockAdditional). Frames go into the same frame cache | M |
| GIFs and videos (MP4 H.264/HEVC) | **Media Foundation** ⚙️ through Microsoft's official `windows` crate: hardware decoding (DXVA), no DLLs, no binary growth. Decode straight to display size; NV12 → RGBA with `yuvutils-rs` 🦀 (SIMD). Muted autoplay in the feed. Windows N editions lack the codec — suggest the Media Feature Pack there | L |
| Voice messages | `ogg` 🦀 + `opus-decoder` 🦀 (passes the official Opus test vectors) → `rubato` 🦀 (resampling to the device rate) → `cpal` 🦀 (WASAPI). Pitch-preserving 1.5×/2× speed via `wsola` 🦀. The waveform comes from `DocumentAttributeAudio.waveform` (5-bit samples) without downloading the file | M |
| Round video messages | Same video engine; circular clipping in Slint; audio through the same `cpal` output | M |
| Albums | `grouped_id` is already stored. Mosaic layout following Telegram's algorithm; stripped thumbnails while photos load | M |
| Media viewer | Wheel zoom: above 1× the full-resolution image decodes in the background. Neighbouring ±1 items are pre-decoded, so paging is instant. Video through the same engine | M |
| Voice recording (optional) | `cpal` capture + Opus encoding. There is no pure-Rust encoder on par with libopus, so this needs libopus ⚙️ | M |

## Stage 2 — messages like in Telegram

| Item | How | Effort |
|---|---|---|
| Formatting | Entities stored in the database in binary form (grammers' own TL serialization, no new dependencies). Rendered with Slint `StyledText`: one element per paragraph instead of one per word; segments remain only for lines with emoji images. Verify link clicks and spoilers in Slint 1.19, falling back to a separate segment where needed | M |
| Reactions | Available reactions cached by `hash` (`messages.getAvailableReactions`); reaction animations via the Stage 1 engine; quick-reaction bar above the context menu | M |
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
| UI | Slint (renderer picked by Stage 0 benchmarks) | 🦀 |
| Database and search | SQLite (WAL, FTS5 trigram) via rusqlite | ⚙️ |
| Allocator | mimalloc | ⚙️ |
| JPEG / WebP / PNG | zune-jpeg, image-webp, png (via `image`) | 🦀 |
| Resizing | fast_image_resize | 🦀 |
| In-memory cache | quick_cache | 🦀 |
| Frame compression | lz4_flex | 🦀 |
| gzip (TGS, wallpapers) | flate2 + zlib-rs | 🦀 |
| Lottie (TGS) | rlottie | ⚙️ |
| VP9 + alpha (video stickers) | matroska-demuxer + libvpx | 🦀 + ⚙️ |
| H.264 / HEVC (GIFs, video, round messages) | Media Foundation (`windows` crate) + yuvutils-rs | ⚙️ system + 🦀 |
| Opus (voice) | ogg + opus-decoder | 🦀 |
| Audio | cpal + rubato + wsola | 🦀 |
| SVG (wallpapers) | resvg inside Slint | 🦀 |
| Edit diff | imara-diff | 🦀 |
| Profiling | tracing + tracy | 🦀 |

**Deliberately avoided:** FFmpeg (tens of megabytes of DLLs and slow builds), GStreamer, WebView.
Skia only if Stage 0 benchmarks show a gain worth the extra size and build complexity.

**Revisited every six months:** pure-Rust Lottie (`velato`, `rasterlottie`) and VP9 decoders — once a
complete replacement exists, rlottie and libvpx go away.

## Order of work

1. All of Stage 0: benchmarks → windowed feed → previews and downloads → caches and search.
2. Animation engine → TGS → voice → MP4 → WebM → albums → media viewer.
3. Stage 2: formatting first (spoilers, quotes and custom emoji depend on it), then reactions.
4. Stages 3–6 in any order.

## References

- [Slint: winit backend and renderers](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit/)
- [Slint: StyledText and `styled-text`](https://docs.slint.dev/latest/docs/slint/reference/property-types/strings/)
- [Symphonia 0.6 — Opus only via libopus](https://docs.rs/crate/symphonia/0.6.0/source/README.md)
- [opus-decoder — pure-Rust Opus](https://docs.rs/crate/opus-decoder/0.1.1/source/README.md)
- [wsola — pure-Rust time stretching](https://docs.rs/crate/wsola/0.1.0)
- [rasterlottie — Lottie subset](https://docs.rs/crate/rasterlottie/0.2.0/source/README.md), [velato — Lottie for vello](https://docs.rs/crate/velato/0.11.0)
- [vpx-rs — libvpx bindings](https://lib.rs/crates/vpx-rs)
- [Firefox: VP9 on Windows needs the Store extension](https://bugzilla.mozilla.org/show_bug.cgi?id=1757823), [Blender: native VP9 decoders drop alpha](https://developer.blender.org/T80769)
