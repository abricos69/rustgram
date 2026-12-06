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

/// Кружок для демо: MP4 H.264 384×384 + AAC, звук — демо-голосовое, а полоса
/// на картинке пульсирует с его громкостью (видно, совпадают ли звук и видео). 11 с, 100 КБ.
const DEMO_ROUND: &[u8] = include_bytes!("../assets/demo-round.mp4");

/// Видеостикер для демо: WebM VP9 с прозрачностью, 512×512, 2 с, 40 КБ.
const DEMO_WEBM: &[u8] = include_bytes!("../assets/demo-sticker.webm");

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
        if store.get_message(VIDEOS, 2).is_none() {
            store.upsert_chats(&[seed_videos(store)]);
        }
        if store.get_message(ROUNDS, 2).is_none() {
            store.upsert_chats(&[seed_rounds(store)]);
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
        m.media_w = 320;
        m.media_h = 240;
        m.media_size = DEMO_GIF.len() as i64;
        let clip = crate::config::media_dir().join(format!("{VIDEOS}_{id}.mp4"));
        if !clip.exists() {
            let _ = std::fs::write(&clip, DEMO_GIF);
        }
        if kind == MediaKind::Video {
            m.media_desc = "Видео 0:03".into();
            m.media_path = clip.to_string_lossy().into_owned();
            let poster = crate::tg::media_cache_path(VIDEOS, id, kind);
            if !poster.exists() {
                // Media Foundation — в отдельном потоке: у потока интерфейса свой режим COM.
                let jpeg = std::thread::spawn(move || {
                    let rgb = crate::video::poster(&clip, 320, 240)?;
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
