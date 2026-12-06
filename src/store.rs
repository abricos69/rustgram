//! Локальная база на SQLite (WAL): сессия Telegram, список чатов,
//! все увиденные сообщения, удалённые сообщения и история правок.

use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use grammers_session::types::{DcOption, PeerInfo, UpdatesState};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

/// Граница bot-API идентификаторов: всё, что меньше — каналы и супергруппы.
pub const CHANNEL_ID_BOUND: i64 = -1_000_000_000_000;

pub fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Тип чата.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum ChatKind {
    #[default]
    User = 0,
    Bot = 1,
    Group = 2,
    Channel = 3,
    Saved = 4,
}

impl ChatKind {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Bot,
            2 => Self::Group,
            3 => Self::Channel,
            4 => Self::Saved,
            _ => Self::User,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatRow {
    pub id: i64,
    pub name: String,
    pub kind: ChatKind,
    pub is_contact: bool,
    pub unread: i32,
    pub mentions: i32,
    pub reactions: i32,
    pub unread_mark: bool,
    pub muted: bool,
    /// Позиция среди закреплённых (0..), либо -1.
    pub pinned: i32,
    /// 0 — основной список, 1 — архив.
    pub folder_id: i32,
    pub last_text: String,
    pub last_date: i64,
    pub top_id: i32,
    pub read_outbox: i32,
    pub read_inbox: i32,
    pub photo_id: i64,
    /// DC, где лежит аватарка (0 — неизвестно): скачивание сразу оттуда.
    pub photo_dc: i32,
    /// Последнее сообщение отправлено мной.
    pub last_out: bool,
    /// Можно ли писать (в каналах — только админам).
    pub can_write: bool,
}

/// Вид вложения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum MediaKind {
    #[default]
    None = 0,
    Photo = 1,
    Video = 2,
    Document = 3,
    Sticker = 4,
    Voice = 5,
    Audio = 6,
    Gif = 7,
    Other = 8,
    /// Анимированный стикер (TGS = Lottie): проигрывается движком анимаций.
    AnimatedSticker = 9,
    /// Звонок: `media_desc` — заголовок, `media_w` — длительность (с), `media_h` = 1 — пропущен.
    Call = 10,
    /// Видеостикер (WebM VP9 с прозрачностью): играет, как анимированный.
    VideoSticker = 11,
    /// Видеосообщение-кружок (MP4 со звуком): `media_w` — длительность (с).
    Round = 12,
}

impl MediaKind {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Photo,
            2 => Self::Video,
            3 => Self::Document,
            4 => Self::Sticker,
            5 => Self::Voice,
            6 => Self::Audio,
            7 => Self::Gif,
            8 => Self::Other,
            9 => Self::AnimatedSticker,
            10 => Self::Call,
            11 => Self::VideoSticker,
            12 => Self::Round,
            _ => Self::None,
        }
    }
    /// Показывается картинкой прямо в ленте (у видео — превью, GIF играет).
    pub fn is_inline_image(self) -> bool {
        matches!(
            self,
            Self::Photo
                | Self::Sticker
                | Self::AnimatedSticker
                | Self::VideoSticker
                | Self::Gif
                | Self::Video
                | Self::Round
        )
    }
    /// Стикер (статичный или анимированный): без «пузыря», размер до 180 px.
    pub fn is_sticker(self) -> bool {
        matches!(self, Self::Sticker | Self::AnimatedSticker | Self::VideoSticker)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MsgRow {
    pub chat_id: i64,
    pub id: i32,
    pub sender_id: i64,
    pub sender_name: String,
    pub out: bool,
    pub date: i64,
    pub text: String,
    pub media_kind: MediaKind,
    /// Имя файла / эмодзи стикера / описание (опрос, гео и т.п.).
    pub media_desc: String,
    pub media_w: i32,
    pub media_h: i32,
    pub media_size: i64,
    /// Локальный путь к скачанному файлу (если есть).
    pub media_path: String,
    pub reply_to: i32,
    pub fwd_from: String,
    pub edit_date: i64,
    /// Когда сообщение удалили (0 — не удалено).
    pub deleted_at: i64,
    /// Сколько предыдущих версий сохранено.
    pub edits: i32,
    pub service: bool,
    pub grouped_id: i64,
    /// Stripped-превью фото (сырые байты из самого сообщения, 100–300 байт):
    /// показывается сразу, пока полное фото не скачано.
    pub thumb: Vec<u8>,
    /// Адрес файла для скачивания без лишнего запроса: DC (4 байта LE) + TL `InputFileLocation`.
    pub media_loc: Vec<u8>,
    /// Адрес фото в полном размере (просмотрщик); формат — как у `media_loc`.
    pub full_loc: Vec<u8>,
    /// Форматирование текста: сущности Telegram (см. `format.rs`), пусто — нет.
    pub entities: Vec<u8>,
    /// Реакции (см. `reactions.rs`), пусто — нет.
    pub reactions: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct EditRow {
    /// Когда эта версия была актуальной (дата отправки или прошлой правки).
    pub date: i64,
    pub text: String,
    pub media_desc: String,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 268435456;
PRAGMA cache_size = -32768;

CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tg_dc (id INTEGER PRIMARY KEY, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tg_peer (id INTEGER PRIMARY KEY, data TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS chats (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    kind INTEGER NOT NULL,
    is_contact INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    mentions INTEGER NOT NULL DEFAULT 0,
    reactions INTEGER NOT NULL DEFAULT 0,
    unread_mark INTEGER NOT NULL DEFAULT 0,
    muted INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT -1,
    folder_id INTEGER NOT NULL DEFAULT 0,
    last_text TEXT NOT NULL DEFAULT '',
    last_date INTEGER NOT NULL DEFAULT 0,
    top_id INTEGER NOT NULL DEFAULT 0,
    read_outbox INTEGER NOT NULL DEFAULT 0,
    read_inbox INTEGER NOT NULL DEFAULT 0,
    photo_id INTEGER NOT NULL DEFAULT 0,
    last_out INTEGER NOT NULL DEFAULT 0,
    can_write INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS messages (
    chat_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    sender_id INTEGER NOT NULL DEFAULT 0,
    sender_name TEXT NOT NULL DEFAULT '',
    out INTEGER NOT NULL DEFAULT 0,
    date INTEGER NOT NULL,
    text TEXT NOT NULL DEFAULT '',
    media_kind INTEGER NOT NULL DEFAULT 0,
    media_desc TEXT NOT NULL DEFAULT '',
    media_w INTEGER NOT NULL DEFAULT 0,
    media_h INTEGER NOT NULL DEFAULT 0,
    media_size INTEGER NOT NULL DEFAULT 0,
    media_path TEXT NOT NULL DEFAULT '',
    reply_to INTEGER NOT NULL DEFAULT 0,
    fwd_from TEXT NOT NULL DEFAULT '',
    edit_date INTEGER NOT NULL DEFAULT 0,
    deleted_at INTEGER NOT NULL DEFAULT 0,
    edits INTEGER NOT NULL DEFAULT 0,
    service INTEGER NOT NULL DEFAULT 0,
    grouped_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (chat_id, id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS messages_by_id ON messages(id);
CREATE INDEX IF NOT EXISTS messages_deleted ON messages(deleted_at) WHERE deleted_at != 0;

CREATE TABLE IF NOT EXISTS edits (
    chat_id INTEGER NOT NULL,
    msg_id INTEGER NOT NULL,
    date INTEGER NOT NULL,
    text TEXT NOT NULL,
    media_desc TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS edits_by_msg ON edits(chat_id, msg_id);
"#;

const MSG_COLS: &str = "chat_id, id, sender_id, sender_name, out, date, text, media_kind, media_desc, \
     media_w, media_h, media_size, media_path, reply_to, fwd_from, edit_date, deleted_at, edits, service, grouped_id, \
     thumb, media_loc, full_loc, entities, reactions";

/// Те же колонки с префиксом `m.` (для запросов с JOIN).
fn msg_cols_m() -> &'static str {
    static COLS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    COLS.get_or_init(|| {
        MSG_COLS
            .split(',')
            .map(|c| format!("m.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// Миграции схемы по `PRAGMA user_version`.
fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        // v1: превью и адрес файла в сообщении; полнотекстовый поиск FTS5.
        // Индекс contentless: сам текст не дублируется, хранятся только токены
        // и ссылка на сообщение (chat_id, msg_id).
        let _span = crate::perf::Span::new("db.migrate_v1", 0);
        let tx = conn.transaction()?;
        tx.execute_batch(
            "ALTER TABLE messages ADD COLUMN thumb BLOB;
             ALTER TABLE messages ADD COLUMN media_loc BLOB;
             ALTER TABLE messages ADD COLUMN fts INTEGER NOT NULL DEFAULT 0;
             CREATE VIRTUAL TABLE msg_fts USING fts5(
                 text, chat_id UNINDEXED, msg_id UNINDEXED,
                 content='', contentless_delete=1, contentless_unindexed=1,
                 tokenize='unicode61');
             CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages WHEN OLD.fts != 0 BEGIN
                 DELETE FROM msg_fts WHERE rowid = OLD.fts;
             END;",
        )?;
        {
            let rows: Vec<(i64, i32, i64, String)> = tx
                .prepare("SELECT chat_id, id, date, text FROM messages WHERE text != ''")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .flatten()
                .collect();
            let mut ins = tx.prepare(FTS_INSERT)?;
            let mut upd = tx.prepare("UPDATE messages SET fts = ?3 WHERE chat_id = ?1 AND id = ?2")?;
            for (chat, id, date, text) in rows {
                if let Some(key) = fts_insert(&mut ins, date, chat, id, &text) {
                    upd.execute(params![chat, id, key])?;
                }
            }
        }
        tx.execute_batch("PRAGMA user_version = 1;")?;
        tx.commit()?;
    }
    if version < 2 {
        // v2: DC аватарки чата — для ленивой загрузки без лишнего перенаправления.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE chats ADD COLUMN photo_dc INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    if version < 3 {
        // v3: кружки — отдельный вид. Раньше они хранились как видео с адресом
        // превью; адрес сбрасывается (файл кружка — сам MP4), длительность
        // берётся из подписи «Видеосообщение 0:12».
        conn.execute_batch(
            "BEGIN;
             UPDATE messages SET media_kind = 12, media_w = 0, media_h = 0, media_loc = NULL
                 WHERE media_kind = 2 AND media_desc LIKE 'Видеосообщение%';
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
    }
    if version < 4 {
        // v4: адрес фото в полном размере — для просмотрщика (в ленте — ~800 px).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN full_loc BLOB;
             PRAGMA user_version = 4;
             COMMIT;",
        )?;
    }
    if version < 5 {
        // v5: форматирование текста — сущности Telegram (TL-сериализация grammers).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN entities BLOB;
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
    }
    if version < 6 {
        // v6: реакции на сообщения (TL `MessageReactions` без списка «кто поставил»).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN reactions BLOB;
             PRAGMA user_version = 6;
             COMMIT;",
        )?;
    }
    Ok(())
}

const FTS_INSERT: &str = "INSERT INTO msg_fts(rowid, text, chat_id, msg_id) VALUES(?1, ?2, ?3, ?4)";

/// Ключ строки индекса упорядочен по дате сообщения: `date << 24 | хеш(чат, id)`.
/// Поэтому «свежие сверху» — это просто обход индекса с конца, и поиск
/// останавливается на первых N совпадениях, не сортируя десятки тысяч строк.
fn fts_key(date: i64, chat_id: i64, id: i32) -> i64 {
    let h = (chat_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (id as u32 as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    (date.max(0) << 24) | ((h >> 40) as i64 & 0xFF_FFFF)
}

/// Добавить текст в индекс; при редком совпадении ключей берётся соседний.
fn fts_insert(st: &mut rusqlite::Statement<'_>, date: i64, chat_id: i64, id: i32, text: &str) -> Option<i64> {
    let key = fts_key(date, chat_id, id);
    (0..16).map(|i| key + i).find(|k| st.execute(params![k, text, chat_id, id]).is_ok())
}

/// Запрос для FTS5: каждое слово — по префиксу, все слова обязательны.
/// Пусто, если в строке нет ни одного слова (например, только эмодзи).
fn fts_query(q: &str) -> String {
    q.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn ulower(conn: &Connection) -> rusqlite::Result<()> {
    // Регистронезависимый поиск по Юникоду (SQLite LIKE понимает только ASCII).
    conn.create_scalar_function(
        "ulower",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<String>(0)?.to_lowercase()),
    )
}

const CHAT_COLS: &str = "id, name, kind, is_contact, unread, mentions, reactions, unread_mark, muted, pinned, \
     folder_id, last_text, last_date, top_id, read_outbox, read_inbox, photo_id, last_out, can_write, photo_dc";

fn msg_from_row(r: &Row<'_>) -> rusqlite::Result<MsgRow> {
    Ok(MsgRow {
        chat_id: r.get(0)?,
        id: r.get(1)?,
        sender_id: r.get(2)?,
        sender_name: r.get(3)?,
        out: r.get(4)?,
        date: r.get(5)?,
        text: r.get(6)?,
        media_kind: MediaKind::from_i32(r.get(7)?),
        media_desc: r.get(8)?,
        media_w: r.get(9)?,
        media_h: r.get(10)?,
        media_size: r.get(11)?,
        media_path: r.get(12)?,
        reply_to: r.get(13)?,
        fwd_from: r.get(14)?,
        edit_date: r.get(15)?,
        deleted_at: r.get(16)?,
        edits: r.get(17)?,
        service: r.get(18)?,
        grouped_id: r.get(19)?,
        thumb: r.get::<_, Option<Vec<u8>>>(20)?.unwrap_or_default(),
        media_loc: r.get::<_, Option<Vec<u8>>>(21)?.unwrap_or_default(),
        full_loc: r.get::<_, Option<Vec<u8>>>(22)?.unwrap_or_default(),
        entities: r.get::<_, Option<Vec<u8>>>(23)?.unwrap_or_default(),
        reactions: r.get::<_, Option<Vec<u8>>>(24)?.unwrap_or_default(),
    })
}

fn chat_from_row(r: &Row<'_>) -> rusqlite::Result<ChatRow> {
    Ok(ChatRow {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: ChatKind::from_i32(r.get(2)?),
        is_contact: r.get(3)?,
        unread: r.get(4)?,
        mentions: r.get(5)?,
        reactions: r.get(6)?,
        unread_mark: r.get(7)?,
        muted: r.get(8)?,
        pinned: r.get(9)?,
        folder_id: r.get(10)?,
        last_text: r.get(11)?,
        last_date: r.get(12)?,
        top_id: r.get(13)?,
        read_outbox: r.get(14)?,
        read_inbox: r.get(15)?,
        photo_id: r.get(16)?,
        last_out: r.get(17)?,
        can_write: r.get(18)?,
        photo_dc: r.get(19)?,
    })
}

/// Результат сохранения входящего сообщения.
pub struct UpsertOutcome {
    /// Строка после сохранения (с актуальными `edits`, `deleted_at`, `media_path`).
    pub row: MsgRow,
    pub is_new: bool,
}

pub struct Store {
    /// Соединение для записи (и чтения внутри транзакций записи).
    conn: Mutex<Connection>,
    /// Отдельное соединение только для чтения: в режиме WAL чтение идёт параллельно
    /// с записью и не ждёт, пока воркер сохраняет большую пачку сообщений.
    rd: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        migrate(&mut conn)?;
        ulower(&conn)?;
        let rd = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        rd.execute_batch(
            "PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 268435456; PRAGMA cache_size = -32768;",
        )?;
        ulower(&rd)?;
        Ok(Self {
            conn: Mutex::new(conn),
            rd: Mutex::new(rd),
        })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn rd(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.rd.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ───────────────────────── key-value ─────────────────────────

    pub fn kv_get(&self, key: &str) -> Option<String> {
        self.db()
            .query_row("SELECT v FROM kv WHERE k = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn kv_set(&self, key: &str, value: &str) {
        let _ = self.db().execute(
            "INSERT INTO kv(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![key, value],
        );
    }

    pub fn kv_del(&self, key: &str) {
        let _ = self.db().execute("DELETE FROM kv WHERE k = ?1", [key]);
    }

    // ───────────────────────── сессия Telegram ─────────────────────────

    pub fn load_dc_options(&self) -> Vec<DcOption> {
        let db = self.db();
        let Ok(mut st) = db.prepare("SELECT data FROM tg_dc") else {
            return Vec::new();
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| {
                rows.flatten()
                    .filter_map(|s| serde_json::from_str(&s).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn save_dc_option(&self, dc: &DcOption) {
        if let Ok(json) = serde_json::to_string(dc) {
            let _ = self.db().execute(
                "INSERT INTO tg_dc(id, data) VALUES(?1, ?2) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                params![dc.id, json],
            );
        }
    }

    pub fn load_peers(&self) -> Vec<PeerInfo> {
        let db = self.db();
        let Ok(mut st) = db.prepare("SELECT data FROM tg_peer") else {
            return Vec::new();
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| {
                rows.flatten()
                    .filter_map(|s| serde_json::from_str(&s).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn save_peer(&self, key: i64, peer: &PeerInfo) {
        if let Ok(json) = serde_json::to_string(peer) {
            let _ = self.db().execute(
                "INSERT INTO tg_peer(id, data) VALUES(?1, ?2) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                params![key, json],
            );
        }
    }

    pub fn load_updates_state(&self) -> Option<UpdatesState> {
        self.kv_get("updates_state")
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn save_updates_state(&self, state: &UpdatesState) {
        if let Ok(json) = serde_json::to_string(state) {
            self.kv_set("updates_state", &json);
        }
    }

    /// Выход из аккаунта: забываем ключи авторизации, но сохраняем переписку.
    pub fn clear_session(&self) {
        let db = self.db();
        let _ = db.execute_batch(
            "DELETE FROM tg_dc; DELETE FROM tg_peer; \
             DELETE FROM kv WHERE k IN ('updates_state', 'home_dc', 'me_name');",
        );
    }

    /// Вход в другой аккаунт: начисто стираем переписку предыдущего.
    pub fn clear_account_data(&self) {
        let _ = self.db().execute_batch(
            "DELETE FROM chats; DELETE FROM messages; DELETE FROM edits; DELETE FROM kv WHERE k = 'folders';",
        );
    }

    // ───────────────────────── чаты ─────────────────────────

    pub fn load_chats(&self) -> Vec<ChatRow> {
        let db = self.rd();
        let sql = format!("SELECT {CHAT_COLS} FROM chats");
        let Ok(mut st) = db.prepare(&sql) else {
            return Vec::new();
        };
        st.query_map([], chat_from_row)
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn upsert_chats(&self, chats: &[ChatRow]) {
        let mut db = self.db();
        let Ok(tx) = db.transaction() else { return };
        {
            let sql = format!(
                "INSERT OR REPLACE INTO chats({CHAT_COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)"
            );
            let Ok(mut st) = tx.prepare_cached(&sql) else {
                return;
            };
            for c in chats {
                let _ = st.execute(params![
                    c.id,
                    c.name,
                    c.kind as i32,
                    c.is_contact,
                    c.unread,
                    c.mentions,
                    c.reactions,
                    c.unread_mark,
                    c.muted,
                    c.pinned,
                    c.folder_id,
                    c.last_text,
                    c.last_date,
                    c.top_id,
                    c.read_outbox,
                    c.read_inbox,
                    c.photo_id,
                    c.last_out,
                    c.can_write,
                    c.photo_dc
                ]);
            }
        }
        let _ = tx.commit();
    }

    // ───────────────────────── сообщения ─────────────────────────

    /// Сохраняет сообщения пачкой. Если текст или вложение изменились, а
    /// `save_edits` включено — прежняя версия уходит в историю правок.
    pub fn upsert_messages(&self, msgs: &[MsgRow], save_edits: bool) -> Vec<UpsertOutcome> {
        let mut out = Vec::with_capacity(msgs.len());
        let mut db = self.db();
        let Ok(tx) = db.transaction() else {
            return out;
        };
        {
            let sel = format!("SELECT {MSG_COLS}, fts FROM messages WHERE chat_id = ?1 AND id = ?2");
            let ins = format!(
                "INSERT OR REPLACE INTO messages({MSG_COLS}, fts) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)"
            );
            let (Ok(mut sel), Ok(mut ins), Ok(mut ins_edit), Ok(mut fts_add), Ok(mut fts_del)) = (
                tx.prepare_cached(&sel),
                tx.prepare_cached(&ins),
                tx.prepare_cached(
                    "INSERT INTO edits(chat_id, msg_id, date, text, media_desc) VALUES(?1,?2,?3,?4,?5)",
                ),
                tx.prepare_cached(FTS_INSERT),
                tx.prepare_cached("DELETE FROM msg_fts WHERE rowid = ?1"),
            ) else {
                return out;
            };

            for m in msgs {
                let old = sel
                    .query_row(params![m.chat_id, m.id], |r| Ok((msg_from_row(r)?, r.get::<_, i64>(25)?)))
                    .optional()
                    .ok()
                    .flatten();
                let mut row = m.clone();
                let is_new = old.is_none();
                // Строка индекса поиска: прежняя, если текст не менялся.
                let mut fts = 0i64;
                if let Some((old, old_fts)) = old {
                    if old.text == row.text {
                        fts = old_fts;
                    } else if old_fts != 0 {
                        let _ = fts_del.execute([old_fts]);
                    }
                    // Локальные поля, которых нет на сервере, сохраняем.
                    row.deleted_at = old.deleted_at;
                    row.edits = old.edits;
                    if row.media_path.is_empty() {
                        row.media_path = old.media_path.clone();
                    }
                    if row.thumb.is_empty() {
                        row.thumb = old.thumb.clone();
                    }
                    if row.media_loc.is_empty() {
                        row.media_loc = old.media_loc.clone();
                    }
                    if row.full_loc.is_empty() {
                        row.full_loc = old.full_loc.clone();
                    }
                    let changed = old.text != row.text || old.media_desc != row.media_desc;
                    if changed && !old.service && save_edits {
                        let version_date = if old.edit_date != 0 {
                            old.edit_date
                        } else {
                            old.date
                        };
                        let _ = ins_edit.execute(params![
                            old.chat_id,
                            old.id,
                            version_date,
                            old.text,
                            old.media_desc
                        ]);
                        row.edits += 1;
                    }
                }
                if fts == 0 && !row.text.is_empty() {
                    fts = fts_insert(&mut fts_add, row.date, row.chat_id, row.id, &row.text).unwrap_or(0);
                }
                let _ = ins.execute(params![
                    row.chat_id,
                    row.id,
                    row.sender_id,
                    row.sender_name,
                    row.out,
                    row.date,
                    row.text,
                    row.media_kind as i32,
                    row.media_desc,
                    row.media_w,
                    row.media_h,
                    row.media_size,
                    row.media_path,
                    row.reply_to,
                    row.fwd_from,
                    row.edit_date,
                    row.deleted_at,
                    row.edits,
                    row.service,
                    row.grouped_id,
                    (!row.thumb.is_empty()).then_some(&row.thumb),
                    (!row.media_loc.is_empty()).then_some(&row.media_loc),
                    (!row.full_loc.is_empty()).then_some(&row.full_loc),
                    (!row.entities.is_empty()).then_some(&row.entities),
                    (!row.reactions.is_empty()).then_some(&row.reactions),
                    fts
                ]);
                out.push(UpsertOutcome {
                    row,
                    is_new,
                });
            }
        }
        let _ = tx.commit();
        out
    }

    /// Помечает сообщения удалёнными. `chat_id = None` — удаление в личке / обычной
    /// группе (Telegram не сообщает чат, но там id уникальны в пределах аккаунта).
    /// Возвращает затронутые пары (чат, id).
    pub fn mark_deleted(&self, chat_id: Option<i64>, ids: &[i32], at: i64) -> Vec<(i64, i32)> {
        if ids.is_empty() {
            return Vec::new();
        }
        let db = self.db();
        let marks = vec!["?"; ids.len()].join(",");
        let (find, upd) = match chat_id {
            Some(_) => (
                format!(
                    "SELECT chat_id, id FROM messages WHERE chat_id = ? AND deleted_at = 0 AND id IN ({marks})"
                ),
                format!(
                    "UPDATE messages SET deleted_at = ? WHERE chat_id = ? AND deleted_at = 0 AND id IN ({marks})"
                ),
            ),
            None => (
                format!(
                    "SELECT chat_id, id FROM messages WHERE chat_id > {CHANNEL_ID_BOUND} AND deleted_at = 0 AND id IN ({marks})"
                ),
                format!(
                    "UPDATE messages SET deleted_at = ? WHERE chat_id > {CHANNEL_ID_BOUND} AND deleted_at = 0 AND id IN ({marks})"
                ),
            ),
        };
        let mut find_params: Vec<i64> = Vec::new();
        if let Some(c) = chat_id {
            find_params.push(c);
        }
        find_params.extend(ids.iter().map(|&i| i as i64));
        let affected: Vec<(i64, i32)> = db
            .prepare(&find)
            .and_then(|mut st| {
                st.query_map(params_from_iter(find_params.iter()), |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let mut upd_params = vec![at];
        upd_params.extend(find_params);
        let _ = db.execute(&upd, params_from_iter(upd_params.iter()));
        affected
    }

    /// Полностью стирает сообщения (собственное удаление или выключено сохранение).
    pub fn remove_messages(&self, chat_id: Option<i64>, ids: &[i32]) -> Vec<(i64, i32)> {
        if ids.is_empty() {
            return Vec::new();
        }
        let db = self.db();
        let marks = vec!["?"; ids.len()].join(",");
        let filter = match chat_id {
            Some(c) => format!("chat_id = {c}"),
            None => format!("chat_id > {CHANNEL_ID_BOUND}"),
        };
        let affected: Vec<(i64, i32)> = db
            .prepare(&format!(
                "SELECT chat_id, id FROM messages WHERE {filter} AND id IN ({marks})"
            ))
            .and_then(|mut st| {
                st.query_map(params_from_iter(ids.iter()), |r| Ok((r.get(0)?, r.get(1)?)))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let _ = db.execute(
            &format!("DELETE FROM messages WHERE {filter} AND id IN ({marks})"),
            params_from_iter(ids.iter()),
        );
        affected
    }

    /// Сообщения, которые есть в базе в диапазоне `[min_id, max_id]`, но которых
    /// сервер не вернул — их удалили, пока клиент был закрыт.
    pub fn mark_missing_deleted(
        &self,
        chat_id: i64,
        min_id: i32,
        max_id: i32,
        present: &[i32],
        at: i64,
    ) -> Vec<i32> {
        let db = self.db();
        let known: Vec<i32> = db
            .prepare(
                "SELECT id FROM messages WHERE chat_id = ?1 AND id BETWEEN ?2 AND ?3 AND deleted_at = 0",
            )
            .and_then(|mut st| {
                st.query_map(params![chat_id, min_id, max_id], |r| r.get(0))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let present: std::collections::HashSet<i32> = present.iter().copied().collect();
        let missing: Vec<i32> = known.into_iter().filter(|id| !present.contains(id)).collect();
        if !missing.is_empty() {
            let marks = vec!["?"; missing.len()].join(",");
            let mut p: Vec<i64> = vec![at, chat_id];
            p.extend(missing.iter().map(|&i| i as i64));
            let _ = db.execute(
                &format!(
                    "UPDATE messages SET deleted_at = ? WHERE chat_id = ? AND id IN ({marks})"
                ),
                params_from_iter(p.iter()),
            );
        }
        missing
    }

    fn query_msgs(&self, sql: &str, p: impl rusqlite::Params) -> Vec<MsgRow> {
        let db = self.rd();
        db.prepare_cached(sql)
            .and_then(|mut st| {
                st.query_map(p, msg_from_row)
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default()
    }

    /// Последние `limit` сообщений чата, по возрастанию id.
    pub fn load_latest(&self, chat_id: i64, limit: usize) -> Vec<MsgRow> {
        let mut v = self.query_msgs(
            &format!("SELECT {MSG_COLS} FROM messages WHERE chat_id = ?1 ORDER BY id DESC LIMIT ?2"),
            params![chat_id, limit as i64],
        );
        v.reverse();
        v
    }

    /// `limit` сообщений до `before_id`, по возрастанию id.
    pub fn load_before(&self, chat_id: i64, before_id: i32, limit: usize) -> Vec<MsgRow> {
        let mut v = self.query_msgs(
            &format!(
                "SELECT {MSG_COLS} FROM messages WHERE chat_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3"
            ),
            params![chat_id, before_id, limit as i64],
        );
        v.reverse();
        v
    }

    /// Все сообщения чата с id в `[min_id, max_id]`, по возрастанию.
    pub fn load_range(&self, chat_id: i64, min_id: i32, max_id: i32) -> Vec<MsgRow> {
        self.query_msgs(
            &format!(
                "SELECT {MSG_COLS} FROM messages WHERE chat_id = ?1 AND id BETWEEN ?2 AND ?3 ORDER BY id"
            ),
            params![chat_id, min_id, max_id],
        )
    }

    pub fn get_message(&self, chat_id: i64, id: i32) -> Option<MsgRow> {
        self.query_msgs(
            &format!("SELECT {MSG_COLS} FROM messages WHERE chat_id = ?1 AND id = ?2"),
            params![chat_id, id],
        )
        .into_iter()
        .next()
    }

    pub fn set_media_path(&self, chat_id: i64, id: i32, path: &str) {
        let _ = self.db().execute(
            "UPDATE messages SET media_path = ?3 WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, id, path],
        );
    }

    pub fn set_media_loc(&self, chat_id: i64, id: i32, loc: &[u8]) {
        let _ = self.db().execute(
            "UPDATE messages SET media_loc = ?3 WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, id, loc],
        );
    }

    pub fn set_reactions(&self, chat_id: i64, id: i32, blob: &[u8]) {
        let _ = self.db().execute(
            "UPDATE messages SET reactions = ?3 WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, id, (!blob.is_empty()).then_some(blob)],
        );
    }

    pub fn set_full_loc(&self, chat_id: i64, id: i32, loc: &[u8]) {
        let _ = self.db().execute(
            "UPDATE messages SET full_loc = ?3 WHERE chat_id = ?1 AND id = ?2",
            params![chat_id, id, loc],
        );
    }

    /// Все сохранённые версии сообщения, от старых к новым.
    pub fn edits(&self, chat_id: i64, id: i32) -> Vec<EditRow> {
        let db = self.rd();
        db.prepare_cached(
            "SELECT date, text, media_desc FROM edits WHERE chat_id = ?1 AND msg_id = ?2 ORDER BY rowid",
        )
        .and_then(|mut st| {
            st.query_map(params![chat_id, id], |r| {
                Ok(EditRow {
                    date: r.get(0)?,
                    text: r.get(1)?,
                    media_desc: r.get(2)?,
                })
            })
            .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default()
    }

    /// Журнал удалённых сообщений по всем чатам (свежие сверху).
    pub fn deleted_log(&self, limit: usize) -> Vec<MsgRow> {
        self.query_msgs(
            &format!(
                "SELECT {MSG_COLS} FROM messages WHERE deleted_at != 0 ORDER BY deleted_at DESC, id DESC LIMIT ?1"
            ),
            params![limit as i64],
        )
    }

    pub fn clear_deleted_log(&self) {
        let _ = self
            .db()
            .execute("DELETE FROM messages WHERE deleted_at != 0", []);
    }

    /// Поиск по локальной истории (включая удалённые; старые версии правок не входят).
    /// Слова ищутся по началу через индекс FTS5; строка без слов (только эмодзи,
    /// знаки) — полным просмотром.
    pub fn search(&self, chat_id: Option<i64>, query: &str, limit: usize) -> Vec<MsgRow> {
        let fts = fts_query(query);
        if fts.is_empty() {
            return self.search_scan(chat_id, query, limit);
        }
        // Сначала берём из индекса N самых свежих совпадений (ключ упорядочен по дате),
        // и только для них читаем сами сообщения.
        let cols = msg_cols_m();
        let sql = |filter: &str| {
            format!(
                "SELECT {cols} FROM (SELECT rowid AS k, chat_id, msg_id FROM msg_fts \
                 WHERE msg_fts MATCH ?1 {filter} ORDER BY rowid DESC LIMIT ?2) f \
                 JOIN messages m ON m.chat_id = f.chat_id AND m.id = f.msg_id ORDER BY f.k DESC"
            )
        };
        match chat_id {
            Some(c) => self.query_msgs(&sql("AND chat_id = ?3"), params![fts, limit as i64, c]),
            None => self.query_msgs(&sql(""), params![fts, limit as i64]),
        }
    }

    fn search_scan(&self, chat_id: Option<i64>, query: &str, limit: usize) -> Vec<MsgRow> {
        let q = query.to_lowercase();
        match chat_id {
            Some(c) => self.query_msgs(
                &format!(
                    "SELECT {MSG_COLS} FROM messages WHERE chat_id = ?1 AND instr(ulower(text), ?2) > 0 \
                     ORDER BY date DESC LIMIT ?3"
                ),
                params![c, q, limit as i64],
            ),
            None => self.query_msgs(
                &format!(
                    "SELECT {MSG_COLS} FROM messages WHERE instr(ulower(text), ?1) > 0 \
                     ORDER BY date DESC LIMIT ?2"
                ),
                params![q, limit as i64],
            ),
        }
    }

    pub fn stats(&self) -> (i64, i64, i64) {
        let db = self.rd();
        let one = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
        (
            one("SELECT COUNT(*) FROM messages"),
            one("SELECT COUNT(*) FROM messages WHERE deleted_at != 0"),
            one("SELECT COUNT(*) FROM edits"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("rustgram-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Store::open(&dir.join("t.db")).unwrap()
    }

    fn msg(chat_id: i64, id: i32, text: &str) -> MsgRow {
        MsgRow { chat_id, id, date: id as i64, text: text.into(), ..Default::default() }
    }

    fn ids(rows: &[MsgRow]) -> Vec<i32> {
        rows.iter().map(|m| m.id).collect()
    }

    #[test]
    fn fts_search_follows_edits_and_deletes() {
        let s = temp_store("fts");
        s.upsert_messages(
            &[msg(1, 1, "Привет, мир"), msg(1, 2, "Релиз в пятницу"), msg(2, 3, "привет всем")],
            true,
        );
        // Без учёта регистра, по началу слова, новые сверху.
        assert_eq!(ids(&s.search(None, "ПРИВ", 10)), vec![3, 1]);
        assert_eq!(ids(&s.search(Some(1), "привет", 10)), vec![1]);
        assert_eq!(ids(&s.search(None, "релиз пят", 10)), vec![2]);

        // Повторное сохранение без изменений не плодит дубли.
        s.upsert_messages(&[msg(1, 1, "Привет, мир")], true);
        assert_eq!(ids(&s.search(None, "мир", 10)), vec![1]);

        // Правка: старое слово больше не находится, новое — находится.
        s.upsert_messages(&[msg(1, 1, "Пока, мир")], true);
        assert!(s.search(None, "привет", 10).iter().all(|m| m.id != 1));
        assert_eq!(ids(&s.search(None, "пока", 10)), vec![1]);

        // Удаление из базы чистит индекс.
        s.remove_messages(Some(1), &[1]);
        assert!(s.search(None, "пока", 10).is_empty());

        // Строка без слов ищется полным просмотром.
        s.upsert_messages(&[msg(2, 4, "🔥🔥")], true);
        assert_eq!(ids(&s.search(None, "🔥", 10)), vec![4]);
    }

    #[test]
    fn migrates_old_database_and_indexes_existing_messages() {
        let dir = std::env::temp_dir().join(format!("rustgram-test-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        {
            // База версии 0: старая схема и уже сохранённые сообщения.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.execute_batch(
                "INSERT INTO messages(chat_id, id, date, text) VALUES (1, 1, 100, 'Старое сообщение'),                  (1, 2, 200, 'Ещё одно старое'), (2, 1, 300, '');",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(ids(&s.search(None, "стар", 10)), vec![2, 1]);
        let v: i32 = s.db().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 6);
        // Повторное открытие не мигрирует второй раз.
        drop(s);
        let s = Store::open(&path).unwrap();
        assert_eq!(ids(&s.search(None, "ещё", 10)), vec![2]);
    }

    #[test]
    fn thumb_and_location_survive_upsert() {
        let s = temp_store("thumb");
        let mut m = msg(5, 1, "фото");
        m.thumb = vec![1, 2, 3];
        m.media_loc = vec![4, 5, 6];
        s.upsert_messages(&[m], true);
        // Повторное сохранение без превью (например, из другого пути) их не стирает.
        s.upsert_messages(&[msg(5, 1, "фото")], true);
        let got = s.get_message(5, 1).unwrap();
        assert_eq!(got.thumb, vec![1, 2, 3]);
        assert_eq!(got.media_loc, vec![4, 5, 6]);
    }
}
