//! Демо-режим (`rustgram.exe --demo`): интерфейс с примерами данных,
//! без подключения к Telegram. Использует отдельную базу `data/demo.db`.

use crate::store::{ChatKind, ChatRow, MediaKind, MsgRow, Store, now_ts};

pub const SAVED: i64 = 777;
pub const ALICE: i64 = 1001;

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
