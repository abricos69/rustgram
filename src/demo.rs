//! Демо-режим (`rustgram.exe --demo`): интерфейс с примерами данных,
//! без подключения к Telegram. Использует отдельную базу `data/demo.db`.

use crate::store::{ChatKind, ChatRow, MediaKind, MsgRow, Store, now_ts};

pub const SAVED: i64 = 777;
pub const ALICE: i64 = 1001;
/// Чат с анимированными стикерами.
pub const STICKERS: i64 = 1006;
/// Чат с голосовыми.
pub const VOICES: i64 = 1007;

/// Чат с GIF и видео.
pub const VIDEOS: i64 = 1008;
/// Чат с кружками.
pub const ROUNDS: i64 = 1009;
/// Чат с альбомами.
pub const ALBUMS: i64 = 1010;
/// Чат с форматированием текста.
pub const FORMAT: i64 = 1011;

/// Кружок для демо: MP4 H.264 384×384 + AAC, звук — демо-голосовое, а полоса
/// на картинке пульсирует с его громкостью (видно, совпадают ли звук и видео). 11 с, 100 КБ.
const DEMO_ROUND: &[u8] = include_bytes!("../assets/demo-round.mp4");

/// Видеостикер для демо: WebM VP9 с прозрачностью, 512×512, 2 с, 40 КБ.
const DEMO_WEBM: &[u8] = include_bytes!("../assets/demo-sticker.webm");

/// Видео для демо: MP4 H.264 640×360 + AAC (звук — демо-голосовое, полоса
/// пульсирует с его громкостью), 11 с, 125 КБ.
const DEMO_VIDEO: &[u8] = include_bytes!("../assets/demo-video.mp4");

/// Записать файл демо, если его нет или он от прежней версии (другой размер).
fn put(path: &std::path::Path, bytes: &[u8]) -> bool {
    let same = std::fs::metadata(path).is_ok_and(|m| m.len() == bytes.len() as u64);
    !same && std::fs::write(path, bytes).is_ok()
}

/// Первый кадр видео — JPEG-превью (Media Foundation — в отдельном потоке:
/// у потока интерфейса свой режим COM).
fn put_poster(clip: std::path::PathBuf, poster: &std::path::Path, w: u32, h: u32) {
    let jpeg = std::thread::spawn(move || {
        let rgb = crate::video::poster(&clip, w, h)?;
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode(rgb.as_bytes(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
            .ok()?;
        Some(out)
    })
    .join();
    if let Ok(Some(jpeg)) = jpeg {
        let _ = std::fs::write(poster, jpeg);
    }
}

/// GIF для демо: MP4 H.264 без звука, как у Telegram (3 с, 320×240, 40 КБ).
const DEMO_GIF: &[u8] = include_bytes!("../assets/demo-gif.mp4");

/// Голосовое для демо: настоящий OGG Opus (синтезированная речь, 11 с, 25 КБ).
const DEMO_VOICE: &[u8] = include_bytes!("../assets/demo-voice.ogg");

fn chat(id: i64, name: &str, kind: ChatKind, text: &str, ago: i64, unread: i32) -> ChatRow {
    ChatRow {
        id,
        name: name.into(),
        kind,
        is_contact: true,
        unread,
        pinned: -1,
        last_text: text.into(),
        last_date: now_ts() - ago,
        top_id: 100,
        read_outbox: 100,
        can_write: kind != ChatKind::Channel,
        ..Default::default()
    }
}

fn msg(chat_id: i64, id: i32, out: bool, sender: &str, ago: i64, text: &str) -> MsgRow {
    MsgRow {
        chat_id,
        id,
        sender_id: if out { SAVED } else { chat_id },
        sender_name: sender.into(),
        out,
        date: now_ts() - ago,
        text: text.into(),
        ..Default::default()
    }
}

/// Заполняет базу примерами и возвращает список чатов.
pub fn seed(store: &Store) -> Vec<ChatRow> {
    store.clear_account_data();
    let mut chats = vec![
        chat(ALICE, "Алиса Смирнова", ChatKind::User, "Это сообщение уже удалено 😉", 120, 2),
        chat(SAVED, "Избранное", ChatKind::Saved, "Ссылки на потом", 3_600, 0),
        chat(-2002, "Команда проекта", ChatKind::Group, "Игорь: релиз в пятницу", 900, 14),
        chat(-1_000_000_003_003, "Rust News", ChatKind::Channel, "Rust 1.100 вышел", 7_200, 120),
        chat(1004, "Борис", ChatKind::User, "Вы: Ок, до завтра", 86_400 + 400, 0),
        chat(1005, "@weather_bot", ChatKind::Bot, "☀️ +3°, ясно", 2 * 86_400, 0),
    ];
    let mut a1 = chat(-1_000_000_009_009, "Київ ІНФО", ChatKind::Channel, "Новини дня", 5_000, 7);
    a1.folder_id = 1;
    a1.muted = true;
    let mut a2 = chat(-1_000_000_009_010, "CS2NEWS", ChatKind::Channel, "Обновление 1.40", 9_000, 0);
    a2.folder_id = 1;
    chats.push(a1);
    chats.push(a2);
    chats.push(seed_stickers(store));
    chats.push(seed_voices(store));
    chats.push(seed_videos(store));
    chats.push(seed_rounds(store));
    chats.push(seed_albums(store));
    chats.push(seed_format(store));
    chats[1].pinned = 0;
    chats[3].muted = true;
    chats[4].last_out = true;
    chats[4].top_id = 50;
    chats[4].read_outbox = 50;
    chats[2].mentions = 1;
    store.upsert_chats(&chats);

    let day = 86_400;
    let mut m = vec![
        msg(ALICE, 90, false, "Алиса Смирнова", day + 3_000, "Привет! Как продвигается клиент?"),
        msg(ALICE, 91, true, "Вы", day + 2_900, "Почти готов: Rust + Slint, всё летает 🚀"),
        msg(ALICE, 92, false, "Алиса Смирнова", 3_600, "А удалённые сообщения правда сохраняются?"),
        msg(ALICE, 93, true, "Вы", 3_500, "Да, и все версии правок тоже. Попробуй удалить что-нибудь."),
        msg(ALICE, 94, false, "Алиса Смирнова", 600, "Это сообщение уже удалено 😉"),
        msg(ALICE, 95, false, "Алиса Смирнова", 500, "Встречаемся в 18:00"),
        msg(ALICE, 96, true, "Вы", 400, "Договорились!"),
        msg(ALICE, 97, false, "Алиса Смирнова", 300, ""),
        msg(ALICE, 98, false, "Алиса Смирнова", 200, "Пересылаю план"),
        msg(ALICE, 99, false, "Алиса Смирнова", 120, "Посмотри, когда будет время"),
    ];
    // Длинная история для проверки подгрузки при прокрутке вверх.
    for i in 1..90 {
        m.push(msg(
            ALICE,
            i,
            i % 3 == 0,
            if i % 3 == 0 { "Вы" } else { "Алиса Смирнова" },
            3 * day + (90 - i as i64) * 900,
            &format!("Старое сообщение №{i}"),
        ));
    }
    m.push(msg(ALICE, 101, false, "Алиса Смирнова", 80, "😂👍🔥"));
    m.push(msg(ALICE, 102, true, "Вы", 70, "Эмодзи теперь как в Telegram 😎🚀 и даже в длинных сообщениях ❤️ работают отлично 🎉"));
    // Пропущенный звонок — отдельным «пузырём».
    let mut call = msg(ALICE, 100, false, "Алиса Смирнова", 95, "");
    call.media_kind = MediaKind::Call;
    call.media_desc = "Пропущенный звонок".into();
    call.media_h = 1;
    m.push(call);
    m[4].deleted_at = now_ts() - 60;
    m[7].media_kind = MediaKind::Document;
    m[7].media_desc = "План_релиза.pdf".into();
    m[7].media_size = 2_457_600;
    m[8].fwd_from = "Игорь Петров".into();
    m[9].reply_to = 93;
    store.upsert_messages(&m, true);

    // Правки: сообщение 95 меняли дважды — обе прежние версии сохраняются.
    let mut v2 = m[5].clone();
    v2.text = "Встречаемся в 18:00 у входа".into();
    v2.edit_date = now_ts() - 450;
    store.upsert_messages(std::slice::from_ref(&v2), true);
    let mut v3 = m[5].clone();
    v3.text = "Встречаемся в 18:30 у входа".into();
    v3.edit_date = now_ts() - 420;
    store.upsert_messages(std::slice::from_ref(&v3), true);

    chats
}

/// Большой чат для замеров (`--demo --big`).
pub const BIG: i64 = 1_000_777;

/// Заполняет `demo-big.db`: 2 000 чатов и чат на 100 000 сообщений.
/// База заполняется один раз, повторные запуски только читают её.
pub fn seed_big(store: &Store) -> Vec<ChatRow> {
    if store.get_message(BIG, 1).is_some() {
        // Базы из прошлых версий: дописываем чаты, которых в них ещё не было.
        if store.get_message(VOICES, 2).is_none() {
            store.upsert_chats(&[seed_voices(store)]);
        }
        // Чаты из прошлых версий демо (видео без звука) — заново.
        if store.get_message(VIDEOS, 4).is_none_or(|m| m.media_w != 640) {
            store.upsert_chats(&[seed_videos(store)]);
        }
        if store.get_message(ROUNDS, 2).is_none() {
            store.upsert_chats(&[seed_rounds(store)]);
        }
        if store.get_message(ALBUMS, 10).is_none_or(|m| m.media_w != 640) {
            store.upsert_chats(&[seed_albums(store)]);
        }
        if store.get_message(FORMAT, 2).is_none_or(|m| m.reactions.is_empty()) {
            store.upsert_chats(&[seed_format(store)]);
        }
        if store.get_message(STICKERS, 10).is_none() {
            store.upsert_chats(&[seed_stickers(store)]);
        }
        let chats = store.load_chats();
        seed_avatars(&chats);
        return chats;
    }
    let t = std::time::Instant::now();
    let kinds = [ChatKind::User, ChatKind::Group, ChatKind::Channel, ChatKind::User, ChatKind::Bot];
    let mut chats = vec![chat(BIG, "Большой чат (100 000)", ChatKind::Group, "Последнее сообщение", 10, 3)];
    for i in 0..2_000i64 {
        let kind = kinds[(i % 5) as usize];
        let id = match kind {
            ChatKind::Channel => CHANNEL_BASE - i,
            ChatKind::Group => -(10_000 + i),
            _ => 2_000_000 + i,
        };
        let mut c = chat(id, &format!("Чат №{i}"), kind, &format!("Сообщение {i} 🙂"), 60 * i, (i % 7) as i32);
        c.photo_id = 5_000 + i;
        chats.push(c);
    }
    chats.push(seed_stickers(store));
    chats.push(seed_voices(store));
    chats.push(seed_videos(store));
    chats.push(seed_rounds(store));
    chats.push(seed_albums(store));
    chats.push(seed_format(store));
    store.upsert_chats(&chats);
    seed_avatars(&chats);

    let words = [
        "привет", "как", "дела", "сегодня", "релиз", "Rust", "быстро", "сообщение", "проверка", "завтра",
        "встреча", "код", "Telegram", "клиент", "работает", "отлично", "посмотри", "ссылка", "файл", "ок",
    ];
    let emoji = ["😀", "🚀", "🔥", "👍", "❤️", "🎉"];
    let total = 100_000i32;
    let mut batch = Vec::with_capacity(5_000);
    for id in 1..=total {
        // Детерминированный «случайный» текст разной длины.
        let mut x = (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = || {
            x ^= x >> 29;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x
        };
        let len = 1 + (next() % 30) as usize;
        let mut text = String::new();
        for w in 0..len {
            if w > 0 {
                text.push(if next() % 17 == 0 { '\n' } else { ' ' });
            }
            text.push_str(words[(next() % words.len() as u64) as usize]);
        }
        if next() % 8 == 0 {
            text.push(' ');
            text.push_str(emoji[(next() % emoji.len() as u64) as usize]);
        }
        let out = next() % 3 == 0;
        let sender = 3_000_000 + (next() % 12) as i64;
        let mut m = msg(BIG, id, out, if out { "Вы" } else { "Участник" }, ((total - id) as i64) * 40, &text);
        m.sender_id = if out { SAVED } else { sender };
        if !out {
            m.sender_name = format!("Участник {}", sender - 3_000_000);
        }
        if id > 10 && next() % 20 == 0 {
            m.reply_to = id - 1 - (next() % 10) as i32;
        }
        batch.push(m);
        if batch.len() == 5_000 {
            store.upsert_messages(&batch, false);
            batch.clear();
        }
    }
    store.upsert_messages(&batch, false);
    log::info!(target: "rustgram::perf", "seed_big: {} ms", t.elapsed().as_millis());
    chats
}

const CHANNEL_BASE: i64 = -1_000_000_100_000;

/// Чат с анимированными стикерами: сообщения в базе, TGS — в кэше медиа
/// (в демо нет сети, поэтому файлы кладутся заранее).
fn seed_stickers(store: &Store) -> ChatRow {
    let emoji = ["🎉", "🚀", "😎", "🔥", "👍", "❤️", "🥳", "✨"];
    let mut msgs = vec![msg(STICKERS, 1, false, "Стикеры", 900, "Анимированные (TGS) и видеостикеры (WebM) играют прямо в ленте 👇")];
    for (i, e) in emoji.iter().enumerate() {
        let id = 2 + i as i32;
        let mut m = msg(STICKERS, id, i % 2 == 1, if i % 2 == 1 { "Вы" } else { "Стикеры" }, 800 - i as i64 * 20, "");
        m.media_kind = MediaKind::AnimatedSticker;
        m.media_desc = (*e).into();
        m.media_w = 512;
        m.media_h = 512;
        let path = crate::tg::media_cache_path(STICKERS, id, MediaKind::AnimatedSticker);
        if !path.exists() {
            let _ = std::fs::write(path, crate::anim::gzip(crate::anim::demo_lottie(i as u32).as_bytes()));
        }
        msgs.push(m);
    }
    // Видеостикеры (WebM): кадры декодирует vp9dec, прозрачность — второй поток VP9.
    for (n, e) in ["🔵", "🟠"].iter().enumerate() {
        let id = 10 + n as i32;
        let out = n == 1;
        let mut m = msg(STICKERS, id, out, if out { "Вы" } else { "Стикеры" }, 600 - n as i64 * 20, "");
        m.media_kind = MediaKind::VideoSticker;
        m.media_desc = (*e).into();
        m.media_w = 512;
        m.media_h = 512;
        let path = crate::tg::media_cache_path(STICKERS, id, MediaKind::VideoSticker);
        if !path.exists() {
            let _ = std::fs::write(path, DEMO_WEBM);
        }
        msgs.push(m);
    }
    store.upsert_messages(&msgs, false);
    chat(STICKERS, "Стикеры", ChatKind::User, "✨ Стикер", 640, 0)
}

/// Чат с голосовыми: файл кладётся в кэш медиа, волна считается по звуку
/// один раз и хранится в кэше (у настоящих сообщений её присылает Telegram).
fn seed_voices(store: &Store) -> ChatRow {
    use crate::audio::{Clip, waveform_from_pcm};
    let clip = Clip::parse(DEMO_VOICE);
    // Как у Telegram: длительность в целых секундах с округлением.
    let secs = clip.as_ref().map(|c| (c.duration_ms() + 500) / 1000).unwrap_or(0);
    let wave = crate::cache::get("demo:voice-wave").unwrap_or_else(|| {
        let w = clip.as_ref().map(|c| waveform_from_pcm(&c.decode_all())).unwrap_or_default();
        crate::cache::put("demo:voice-wave", &w);
        w
    });
    let mut msgs = vec![msg(
        VOICES,
        1,
        false,
        "Голосовые",
        1_000,
        "Голосовые играют прямо в ленте: Opus на чистом Rust, скорость 1.5x и 2x без «мультяшного» голоса 👇",
    )];
    for (id, out) in [(2, false), (3, true), (4, false)] {
        let mut m = msg(VOICES, id, out, if out { "Вы" } else { "Голосовые" }, 900 - id as i64 * 30, "");
        m.media_kind = MediaKind::Voice;
        m.media_desc = format!("Голосовое {}:{:02}", secs / 60, secs % 60);
        m.media_w = secs as i32;
        m.media_size = DEMO_VOICE.len() as i64;
        m.thumb = wave.clone();
        let path = crate::tg::media_cache_path(VOICES, id, MediaKind::Voice);
        if !path.exists() {
            let _ = std::fs::write(path, DEMO_VOICE);
        }
        msgs.push(m);
    }
    store.upsert_messages(&msgs, false);
    chat(VOICES, "Голосовые", ChatKind::User, "🎤 Голосовое сообщение", 500, 0)
}

/// Чат с GIF и видео. GIF лежит в кэше медиа (MP4), у видео в кэше — превью
/// (первый кадр, его делает сам декодер), а файл для внешнего плеера — рядом.
fn seed_videos(store: &Store) -> ChatRow {
    let mut msgs = vec![msg(VIDEOS, 1, false, "GIF и видео", 1_000, "GIF играют прямо в ленте, видео — превью с длительностью 👇")];
    for (id, out, kind, text) in [
        (2, false, MediaKind::Gif, ""),
        (3, true, MediaKind::Gif, "GIF с подписью: кадры декодируются один раз и берутся из кэша"),
        (4, false, MediaKind::Video, ""),
    ] {
        let mut m = msg(VIDEOS, id, out, if out { "Вы" } else { "GIF и видео" }, 900 - id as i64 * 30, text);
        m.media_kind = kind;
        let video = kind == MediaKind::Video;
        let bytes = if video { DEMO_VIDEO } else { DEMO_GIF };
        (m.media_w, m.media_h) = if video { (640, 360) } else { (320, 240) };
        m.media_size = bytes.len() as i64;
        let clip = crate::config::media_dir().join(format!("{VIDEOS}_{id}.mp4"));
        let fresh = put(&clip, bytes);
        if video {
            m.media_desc = "Видео 0:11".into();
            m.media_path = clip.to_string_lossy().into_owned();
            let poster = crate::tg::media_cache_path(VIDEOS, id, kind);
            if fresh || !poster.exists() {
                put_poster(clip, &poster, 640, 360);
            }
        }
        msgs.push(m);
    }
    store.upsert_messages(&msgs, false);
    chat(VIDEOS, "GIF и видео", ChatKind::User, "🎬 Видео", 450, 0)
}

fn seed_rounds(store: &Store) -> ChatRow {
    let intro = "Кружки играют прямо в ленте — со звуком, по нажатию 👇";
    let mut msgs = vec![msg(ROUNDS, 1, false, "Кружки", 1_000, intro)];
    for (id, out) in [(2, false), (3, true)] {
        let mut m = msg(ROUNDS, id, out, if out { "Вы" } else { "Кружки" }, 900 - id as i64 * 30, "");
        m.media_kind = MediaKind::Round;
        m.media_desc = "Видеосообщение 0:11".into();
        if id == 2 {
            m.reactions = crate::reactions::from_list(&[("👏", 2, false)]);
        }
        m.media_w = 11;
        m.media_size = DEMO_ROUND.len() as i64;
        let path = crate::tg::media_cache_path(ROUNDS, id, MediaKind::Round);
        if !path.exists() {
            let _ = std::fs::write(&path, DEMO_ROUND);
        }
        msgs.push(m);
    }
    store.upsert_messages(&msgs, false);
    chat(ROUNDS, "Кружки", ChatKind::User, "📹 Видеосообщение", 400, 0)
}

/// Альбомы из 2, 3, 4 (с видео) и 7 снимков разных пропорций — как раскладывает Telegram.
fn seed_albums(store: &Store) -> ChatRow {
    const LAND: (u32, u32) = (960, 640);
    const PORT: (u32, u32) = (640, 960);
    const SQ: (u32, u32) = (800, 800);
    const PANO: (u32, u32) = (1200, 500);
    // (id, исходящее, альбом, размер, видео, подпись)
    let items: &[(i32, bool, i64, (u32, u32), bool, &str)] = &[
        (2, false, 9001, LAND, false, ""),
        (3, false, 9001, LAND, false, ""),
        (4, true, 9002, PORT, false, "Вид из окна 🏔"),
        (5, true, 9002, LAND, false, ""),
        (6, true, 9002, LAND, false, ""),
        (7, false, 9003, LAND, false, ""),
        (8, false, 9003, SQ, false, ""),
        (9, false, 9003, PORT, false, ""),
        (10, false, 9003, (640, 360), true, ""),
        (11, false, 9004, PANO, false, "Семь снимков: раскладка — как в Telegram"),
        (12, false, 9004, PORT, false, ""),
        (13, false, 9004, SQ, false, ""),
        (14, false, 9004, LAND, false, ""),
        (15, false, 9004, PORT, false, ""),
        (16, false, 9004, LAND, false, ""),
        (17, false, 9004, SQ, false, ""),
    ];
    let mut msgs = vec![msg(ALBUMS, 1, false, "Альбомы", 1_000, "Несколько фото и видео одним сообщением 👇")];
    for &(id, out, group, (w, h), video, text) in items {
        let mut m = msg(ALBUMS, id, out, if out { "Вы" } else { "Альбомы" }, 900 - id as i64 * 20, text);
        m.grouped_id = group;
        // Реакции под альбомом без подписи — вне «пузыря».
        if id == 2 {
            m.reactions = crate::reactions::from_list(&[("🔥", 4, false), ("🥰", 2, true)]);
        }
        m.media_w = w as i32;
        m.media_h = h as i32;
        m.media_kind = if video { MediaKind::Video } else { MediaKind::Photo };
        m.media_desc = if video { "Видео 0:11".into() } else { "Фото".into() };
        let path = crate::tg::media_cache_path(ALBUMS, id, m.media_kind);
        if video {
            // Видео альбома — демо-видео, превью — его первый кадр.
            let clip = crate::config::media_dir().join(format!("{ALBUMS}_{id}.mp4"));
            if put(&clip, DEMO_VIDEO) || !path.exists() {
                put_poster(clip.clone(), &path, w, h);
            }
            m.media_path = clip.to_string_lossy().into_owned();
        } else if !path.exists() {
            let _ = std::fs::write(&path, demo_photo(id as u32, w, h));
        }
        m.media_size = std::fs::metadata(&path).map(|f| f.len() as i64).unwrap_or(0);
        msgs.push(m);
    }
    msgs.push(msg(ALBUMS, 18, true, "Вы", 500, "Красиво! Каждый снимок открывается по клику"));
    store.upsert_messages(&msgs, false);
    chat(ALBUMS, "Альбомы", ChatKind::User, "Вы: Красиво! Каждый снимок открывается по клику", 380, 0)
}

/// Форматирование: стили, ссылки, спойлер, цитата, код, эмодзи со стилями.
fn seed_format(store: &Store) -> ChatRow {
    use grammers_client::tl::enums::MessageEntity as E;
    use grammers_client::tl::types as t;
    // Смещения сущностей — в UTF-16, как у Telegram: по первому вхождению `part`.
    let at = |text: &str, part: &str| -> (i32, i32) {
        let b = text.find(part).unwrap_or(0);
        (text[..b].encode_utf16().count() as i32, part.encode_utf16().count() as i32)
    };
    type Make = fn(i32, i32) -> E;
    let bold: Make = |offset, length| E::Bold(t::MessageEntityBold { offset, length });
    let italic: Make = |offset, length| E::Italic(t::MessageEntityItalic { offset, length });
    let under: Make = |offset, length| E::Underline(t::MessageEntityUnderline { offset, length });
    let strike: Make = |offset, length| E::Strike(t::MessageEntityStrike { offset, length });
    let code: Make = |offset, length| E::Code(t::MessageEntityCode { offset, length });
    let spoiler: Make = |offset, length| E::Spoiler(t::MessageEntitySpoiler { offset, length });
    let url: Make = |offset, length| E::Url(t::MessageEntityUrl { offset, length });
    let mention: Make = |offset, length| E::Mention(t::MessageEntityMention { offset, length });
    let hashtag: Make = |offset, length| E::Hashtag(t::MessageEntityHashtag { offset, length });
    let command: Make = |offset, length| E::BotCommand(t::MessageEntityBotCommand { offset, length });
    let email: Make = |offset, length| E::Email(t::MessageEntityEmail { offset, length });
    let quote: Make = |offset, length| E::Blockquote(t::MessageEntityBlockquote { collapsed: false, offset, length });
    let mk = |text: &str, parts: &[(&str, Make)]| -> Vec<E> {
        parts.iter().map(|(part, f)| { let (o, l) = at(text, part); f(o, l) }).collect()
    };

    let t1 = "Жирный, курсив, подчёркнутый, зачёркнутый и код — всё в одной строке.";
    let t2 = "Ссылки: https://telegram.org, текстовая ссылка, @durov, #rust, /start и mail@example.com";
    let t3 = "Спойлер: концовка фильма — сюрприз! Щёлкните по сообщению, чтобы открыть.";
    let t4 = "Правило проекта:\nСкорость — это фича. Каждое изменение — с замером.\nТак и живём.";
    let t5 = "Код:\nfn main() {\n    println!(\"Привет, Rustgram!\");\n}";
    let t6 = "🔥 Горячая новость: эмодзи и стили вместе 🚀";
    let t7 = "Пересечение: жирный курсив целиком";
    let mut e2 = mk(t2, &[("https://telegram.org", url), ("@durov", mention), ("#rust", hashtag), ("/start", command), ("mail@example.com", email)]);
    let (o, l) = at(t2, "текстовая ссылка");
    e2.push(E::TextUrl(t::MessageEntityTextUrl { offset: o, length: l, url: "https://github.com/abricos69/rustgram".into() }));
    let (o, _) = at(t5, "fn main()");
    let len = t5.encode_utf16().count() as i32 - o;
    let e5 = vec![E::Pre(t::MessageEntityPre { offset: o, length: len, language: "rust".into() })];
    let items: Vec<(i32, bool, &str, Vec<E>)> = vec![
        (2, false, t1, mk(t1, &[("Жирный", bold), ("курсив", italic), ("подчёркнутый", under), ("зачёркнутый", strike), ("код", code)])),
        (3, false, t2, e2),
        (4, true, t3, mk(t3, &[("концовка фильма — сюрприз", spoiler)])),
        (5, false, t4, mk(t4, &[("Скорость — это фича. Каждое изменение — с замером.", quote), ("Скорость", bold)])),
        (6, true, t5, e5),
        (7, false, t6, mk(t6, &[("Горячая новость", bold), ("стили", italic)])),
        (8, true, t7, mk(t7, &[("жирный курсив", bold), ("курсив целиком", italic)])),
    ];
    let mut msgs = Vec::new();
    for (id, out, text, ents) in items {
        let mut m = msg(FORMAT, id, out, if out { "Вы" } else { "Форматирование" }, 900 - id as i64 * 20, text);
        m.entities = crate::format::pack(&ents);
        // Реакции: в «пузыре» под текстом; своя — подсвечена.
        m.reactions = match id {
            2 => crate::reactions::from_list(&[("👍", 5, false), ("🔥", 2, true), ("🎉", 1, false)]),
            3 => crate::reactions::from_list(&[("❤", 1_234, false)]),
            7 => crate::reactions::from_list(&[("😁", 3, false), ("🤯", 1, false)]),
            _ => Vec::new(),
        };
        msgs.push(m);
    }
    store.upsert_messages(&msgs, false);
    chat(FORMAT, "Форматирование", ChatKind::User, "Вы: Пересечение: жирный курсив целиком", 300, 0)
}

/// Демо-«фотография»: небо, солнце, два хребта гор и вода, цвета — от `seed`. JPEG.
fn demo_photo(seed: u32, w: u32, h: u32) -> Vec<u8> {
    let palettes = [
        ([38, 52, 110], [250, 160, 120], [60, 40, 90], [30, 24, 60]),
        ([40, 110, 190], [190, 225, 250], [60, 110, 90], [30, 70, 60]),
        ([20, 24, 60], [120, 70, 160], [50, 40, 100], [20, 18, 50]),
        ([90, 150, 210], [250, 210, 150], [140, 90, 80], [80, 50, 60]),
        ([25, 70, 110], [120, 200, 210], [40, 90, 110], [20, 50, 70]),
    ];
    let (top, horizon, far, near) = palettes[seed as usize % palettes.len()];
    let mix = |a: [u8; 3], b: [u8; 3], t: f32| -> [u8; 3] {
        std::array::from_fn(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t.clamp(0.0, 1.0)) as u8)
    };
    let (fw, fh) = (w as f32, h as f32);
    let phase = seed as f32 * 1.7;
    let (sun_x, sun_y, sun_r) = (fw * (0.25 + 0.5 * ((seed * 37 % 100) as f32 / 100.0)), fh * 0.42, fw.min(fh) * 0.08);
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        let (fx, fy) = (x as f32, y as f32);
        let ridge = |amp: f32, base: f32, freq: f32, p: f32| {
            fh * base - fh * amp * (0.6 * (fx / fw * freq + p).sin() + 0.4 * (fx / fw * freq * 2.3 + p * 1.9).sin()).abs()
        };
        let water = fh * 0.82;
        let px = if fy > water {
            mix(near, horizon, 0.25 + 0.15 * ((fy - water) * 0.35).sin())
        } else if fy > ridge(0.18, 0.80, 7.0, phase + 2.0) {
            near
        } else if fy > ridge(0.25, 0.66, 4.0, phase) {
            mix(far, horizon, (fy - fh * 0.4) / fh)
        } else if (fx - sun_x).powi(2) + (fy - sun_y).powi(2) < sun_r * sun_r {
            [255, 236, 200]
        } else {
            mix(top, horizon, fy / (fh * 0.66))
        };
        image::Rgb(px)
    });
    let mut jpeg = Vec::new();
    let _ = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82).encode_image(&img);
    jpeg
}

/// Аватарки для демо-чатов в кэше (`demo-big-cache.db`): JPEG 160×160, как у Telegram.
fn seed_avatars(chats: &[ChatRow]) {
    for c in chats.iter().filter(|c| c.photo_id != 0) {
        let key = crate::cache::avatar_key(c.id, c.photo_id);
        if crate::cache::get(&key).is_some() {
            continue;
        }
        let s = c.photo_id as u32;
        let (r, g, b) = ((s * 67 % 180 + 40) as u8, (s * 29 % 180 + 40) as u8, (s * 13 % 180 + 40) as u8);
        let img = image::RgbImage::from_fn(160, 160, |x, y| {
            image::Rgb([r.wrapping_add((x / 3) as u8), g.wrapping_add((y / 3) as u8), b])
        });
        let mut jpeg = Vec::new();
        if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&img).is_ok() {
            crate::cache::put(&key, &jpeg);
        }
    }
}
