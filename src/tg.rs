//! Telegram-воркер: живёт в tokio-рантайме в отдельном потоке, получает
//! команды от интерфейса и отправляет ему события.
//!
//! Всё, что касается приватности (режим призрака), сосредоточено здесь:
//! отметки о прочтении, статус «в сети» и «печатает…» отправляются только
//! через функции этого модуля и только если настройки это разрешают.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use grammers_client::client::{LoginToken, PasswordToken};
use grammers_client::media::{Downloadable, Media, PhotoSize};
use grammers_client::message::{InputMessage, Message};
use grammers_client::peer::{Dialog, Peer};
use grammers_client::update::Update;
use grammers_client::{Client, SignInError, tl};
use grammers_mtsender::{ConnectionParams, InvocationError, SenderPool, UpdatesConfiguration};
use grammers_session::types::{PeerId, PeerKind};
use grammers_session::Session;
use serde::{Deserialize, Serialize};
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::{Semaphore, mpsc};

use grammers_session::types::PeerRef;

use crate::config::{self, Settings};
use crate::session::DbSession;
use crate::store::{ChatKind, ChatRow, MediaKind, MsgRow, Store, now_ts};

const PAGE: usize = 50;
/// Подгрузка старых сообщений: максимум, что отдаёт Telegram за один запрос.
const PAGE_OLDER: usize = 100;

// ═══════════════════════════ протокол UI ↔ воркер ═══════════════════════════

#[derive(Debug, Clone)]
pub enum Cmd {
    /// Сохранить api_id/api_hash и подключиться.
    Connect,
    RequestCode(String),
    SubmitCode(String),
    SubmitPassword(String),
    Logout,
    OpenChat(i64),
    CloseChat,
    LoadOlder { chat: i64, before: i32 },
    JumpTo { chat: i64, id: i32 },
    Send { chat: i64, text: String, reply_to: Option<i32> },
    SendFiles { chat: i64, paths: Vec<PathBuf>, caption: String, reply_to: Option<i32> },
    Edit { chat: i64, id: i32, text: String },
    Delete { chat: i64, ids: Vec<i32>, revoke: bool },
    Forward { from: i64, ids: Vec<i32>, to: i64 },
    MarkRead(i64),
    ReadAll,
    Download { chat: i64, id: i32, open: bool },
    /// Картинка сообщения для ленты; `max` — длинная сторона после декодирования
    /// (0 — обычная, 640 px; у ячеек альбома — по размеру ячейки).
    LoadImage { chat: i64, id: i32, max: u32 },
    /// Фото для просмотрщика: полный размер, декодированный до `max` px по
    /// длинной стороне (0 — исходный, до 4096).
    LoadFull { chat: i64, id: i32, max: u32 },
    /// Видео для просмотрщика: скачать файл в кэш медиа (с ходом скачивания).
    LoadVideo { chat: i64, id: i32 },
    /// Упоминание @name в тексте: найти, чей это чат.
    ResolveUsername(String),
    /// Поставить свою реакцию (ключ из `reactions.rs`) или снять (`None`).
    React { chat: i64, id: i32, key: Option<String> },
    /// Быстрые реакции (доступные аккаунту, по порядку Telegram).
    LoadQuickReactions,
    /// Скачать аватарку, которой нет в кэше.
    LoadAvatar { chat: i64, photo_id: i64 },
    /// Размер стикеров в физических пикселях (зависит от масштаба экрана).
    SetStickerSize(u32),
    /// Скачать голосовое в кэш медиа (ответ — `Event::VoiceFile`).
    LoadVoice { chat: i64, id: i32 },
    /// Голосовое прослушано (в режиме призрака не отправляется).
    MarkListened { chat: i64, id: i32 },
    Typing(i64),
    SearchServer { chat: i64, query: String },
    SettingsChanged(Settings),
    /// Окно приложения на экране / свёрнуто в трей.
    SetActive(bool),
    RefreshDialogs,
    /// Скачать всю историю чата в локальную базу (повторно — остановить).
    SyncHistory(i64),
    /// Загрузить стикеры и GIF для панели.
    LoadPicker,
    /// Отправить стикер/GIF из панели (индекс в списке документов).
    SendDoc { chat: i64, idx: usize, reply_to: Option<i32> },
    /// Подробности о чате для панели профиля.
    LoadProfile(i64),
    SetMuted { chat: i64, muted: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AuthState {
    NeedApi,
    Connecting,
    NeedPhone,
    NeedCode,
    NeedPassword(String),
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HistoryMode {
    /// Заменить ленту и прокрутить вниз.
    Replace,
    /// Добавить более старые сообщения сверху.
    Prepend,
    /// Показать окно вокруг сообщения и прокрутить к нему.
    Around(i32),
}

pub enum Event {
    Auth(AuthState),
    /// Ошибка, которую нужно показать пользователю.
    Error(String),
    /// Короткое информационное сообщение.
    Info(String),
    /// Строка состояния соединения ("" — всё хорошо).
    Connection(String),
    Me { id: i64, name: String, phone: String, username: String },
    /// Полный список чатов (замена).
    Chats(Vec<ChatRow>),
    ChatUpdated(ChatRow),
    Folders(Vec<Folder>),
    History { chat: i64, msgs: Vec<MsgRow>, mode: HistoryMode, at_start: bool },
    /// Новое или изменённое сообщение. `notify` — стоит ли показать уведомление.
    MsgUpsert { row: MsgRow, is_new: bool, notify: bool },
    MsgDeleted { chat: i64, ids: Vec<i32>, at: i64 },
    MsgRemoved { chat: i64, ids: Vec<i32> },
    Image { chat: i64, id: i32, buf: SharedPixelBuffer<Rgba8Pixel> },
    Avatar { chat: i64, buf: SharedPixelBuffer<Rgba8Pixel> },
    /// Аватарки нет в кэше — нужно скачать.
    AvatarMissing { chat: i64, photo_id: i64 },
    /// Фон окна отрисован под текущий размер.
    Background(SharedPixelBuffer<Rgba8Pixel>),
    /// Кадры анимированного стикера готовы.
    Anim { chat: i64, id: i32, frames: Arc<crate::anim::Frames> },
    /// Состояние плеера голосовых (шлёт поток `audio`).
    Voice { chat: i64, id: i32, pos_ms: u32, dur_ms: u32, playing: bool, ended: bool },
    /// Фото для просмотрщика декодировано (`max` — запрошенный размер).
    ViewerImage { chat: i64, id: i32, buf: SharedPixelBuffer<Rgba8Pixel>, max: u32 },
    /// Кадр видео в просмотрщике (шлёт поток `player`) и позиция звука на нём.
    ViewerFrame { chat: i64, id: i32, buf: SharedPixelBuffer<Rgb8Pixel>, pos_ms: u32, dur_ms: u32 },
    /// Ход скачивания видео, байты.
    MediaProgress { chat: i64, id: i32, done: u64, total: u64 },
    /// Реакции сообщения изменились (`blob` — см. `reactions.rs`).
    Reactions { chat: i64, id: i32, blob: Vec<u8> },
    /// Быстрые реакции: эмодзи по порядку.
    QuickReactions(Vec<String>),
    /// Чат по упоминанию в тексте найден (откроется, если он есть в списке).
    OpenPeer { chat: i64, name: String },
    /// Видео скачано (`None` — не удалось).
    VideoFile { chat: i64, id: i32, path: Option<PathBuf> },
    /// Кадр играющего кружка (шлёт поток `player`): уже круглый, с кольцом прогресса.
    RoundFrame { chat: i64, id: i32, buf: SharedPixelBuffer<Rgba8Pixel> },
    /// Файл голосового скачан (`None` — не удалось).
    VoiceFile { chat: i64, id: i32, path: Option<PathBuf> },
    DownloadDone { chat: i64, id: i32, path: String, open: bool },
    DownloadFailed { chat: i64, id: i32 },
    ReadAllProgress { done: usize, total: usize },
    SyncProgress { chat: i64, done: usize, total: usize, finished: bool },
    /// Разделы панели стикеров/GIF: (заголовок, это GIF, индексы документов).
    PickerSections(Vec<(String, bool, Vec<usize>)>),
    PickerThumb { idx: usize, buf: SharedPixelBuffer<Rgba8Pixel> },
    Profile { chat: i64, phone: String, username: String, about: String, members: String },
    SearchResults { chat: i64, msgs: Vec<MsgRow> },
    Typing { chat: i64, text: String },
    UserStatus { chat: i64, text: String },
}

/// Папка Telegram (dialog filter).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Folder {
    pub id: i32,
    pub title: String,
    pub emoticon: String,
    pub include: Vec<i64>,
    pub exclude: Vec<i64>,
    pub pinned: Vec<i64>,
    pub contacts: bool,
    pub non_contacts: bool,
    pub groups: bool,
    pub broadcasts: bool,
    pub bots: bool,
    pub exclude_muted: bool,
    pub exclude_read: bool,
    pub exclude_archived: bool,
}

impl Folder {
    pub fn matches(&self, c: &ChatRow) -> bool {
        if self.pinned.contains(&c.id) || self.include.contains(&c.id) {
            return true;
        }
        if self.exclude.contains(&c.id) {
            return false;
        }
        if self.exclude_muted && c.muted {
            return false;
        }
        if self.exclude_read && c.unread == 0 && !c.unread_mark {
            return false;
        }
        if self.exclude_archived && c.folder_id == 1 {
            return false;
        }
        match c.kind {
            ChatKind::User | ChatKind::Saved => {
                (self.contacts && c.is_contact) || (self.non_contacts && !c.is_contact)
            }
            ChatKind::Bot => self.bots,
            ChatKind::Group => self.groups,
            ChatKind::Channel => self.broadcasts,
        }
    }
}

/// Канал событий в UI. Пробуждает цикл событий Slint не чаще, чем он успевает
/// разбирать очередь, — события склеиваются в пачки.
#[derive(Clone)]
pub struct EventSink {
    tx: std::sync::mpsc::Sender<Event>,
    scheduled: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl EventSink {
    pub fn new(
        tx: std::sync::mpsc::Sender<Event>,
        scheduled: Arc<AtomicBool>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self { tx, scheduled, wake }
    }

    pub fn send(&self, ev: Event) {
        if self.tx.send(ev).is_ok() && !self.scheduled.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    fn error(&self, ctx: &str, e: impl std::fmt::Display) {
        self.send(Event::Error(format!("{ctx}: {}", humanize_error(&e.to_string()))));
    }
}

#[derive(Clone)]
pub struct TgHandle {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl TgHandle {
    /// Обработчик-заглушка для демо-режима: команды никуда не уходят.
    pub fn dummy() -> Self {
        let (tx, _rx) = mpsc::unbounded_channel();
        Self { tx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

/// Запускает воркер в отдельном потоке со своим tokio-рантаймом.
pub fn spawn(store: Arc<Store>, settings: Settings, sink: EventSink) -> TgHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("telegram".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .thread_name("tg-worker")
                .build()
                .expect("tokio runtime");
            rt.block_on(worker_main(rx, store, settings, sink));
        })
        .expect("spawn telegram thread");
    TgHandle { tx }
}

// ═══════════════════════════ общее состояние ═══════════════════════════

struct Shared {
    settings: RwLock<Settings>,
    chats: Mutex<HashMap<i64, ChatRow>>,
    /// Имена всех встреченных пользователей/чатов (для пересланных и т.п.).
    names: Mutex<HashMap<i64, String>>,
    open_chat: AtomicI64,
    me_id: AtomicI64,
    active: AtomicBool,
    /// Сообщения, которые удалили мы сами: их не надо сохранять как «удалённые».
    self_deleted: Mutex<HashSet<i32>>,
    /// Когда последний раз отправляли «печатает…» по чатам.
    typing_sent: Mutex<HashMap<i64, Instant>>,
    images: Semaphore,
    avatars: Semaphore,
    /// Размер стикеров в физических пикселях.
    sticker_px: std::sync::atomic::AtomicU32,
    /// Очередь картинок для ленты: обслуживается с конца (LIFO), чтобы первым
    /// грузилось то, что пользователь видит сейчас, а не то, что уже пролистал.
    image_queue: Mutex<Vec<(i64, i32, u32)>>,
    /// Чаты, история которых сейчас скачивается целиком.
    syncing: Mutex<HashSet<i64>>,
    /// Документы стикеров и GIF для панели (индекс = id в интерфейсе).
    picker_docs: Mutex<Vec<tl::types::Document>>,
}

#[derive(Clone)]
struct Ctx {
    client: Client,
    session: Arc<DbSession>,
    store: Arc<Store>,
    sink: EventSink,
    sh: Arc<Shared>,
}

impl Ctx {
    fn settings(&self) -> Settings {
        self.sh.settings.read().map(|s| s.clone()).unwrap_or_default()
    }

    fn me(&self) -> i64 {
        self.sh.me_id.load(Ordering::Relaxed)
    }

    /// Ссылка на чат по его bot-API идентификатору (из кэша сессии).
    async fn peer_ref(&self, chat_id: i64) -> anyhow::Result<PeerRef> {
        let id = PeerId::from_bot_api_dialog_id(chat_id)
            .ok_or_else(|| anyhow::anyhow!("некорректный id чата {chat_id}"))?;
        self.session
            .peer_ref(id)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("чат не найден в кэше, обновите список чатов"))
    }

    fn chat(&self, id: i64) -> Option<ChatRow> {
        self.sh.chats.lock().ok()?.get(&id).cloned()
    }

    /// Изменить чат в памяти и в базе, отправить обновление в UI.
    fn update_chat(&self, id: i64, f: impl FnOnce(&mut ChatRow)) {
        let row = {
            let Ok(mut chats) = self.sh.chats.lock() else { return };
            let Some(c) = chats.get_mut(&id) else { return };
            f(c);
            c.clone()
        };
        self.store.upsert_chats(std::slice::from_ref(&row));
        self.sink.send(Event::ChatUpdated(row));
    }

    fn remember_name(&self, id: i64, name: &str) {
        if !name.is_empty()
            && let Ok(mut n) = self.sh.names.lock()
        {
            n.insert(id, name.to_string());
        }
    }

    fn name_of(&self, id: i64) -> Option<String> {
        if let Some(c) = self.chat(id) {
            return Some(c.name);
        }
        self.sh.names.lock().ok()?.get(&id).cloned()
    }

    // ───────────── приватность ─────────────

    /// Отправить «прочитано», если режим призрака это разрешает
    /// (или `force` — явное действие пользователя).
    async fn mark_read(&self, chat_id: i64, force: bool) {
        if !force && self.settings().ghost.block_read() {
            return;
        }
        let Ok(peer) = self.peer_ref(chat_id).await else { return };
        let chat = self.chat(chat_id);
        let res = self.client.mark_as_read(peer).await;
        if let Err(e) = res {
            log::warn!("mark_as_read {chat_id}: {e}");
            return;
        }
        if let Some(c) = &chat {
            if c.mentions > 0 {
                let _ = self.client.clear_mentions(peer).await;
            }
            if c.reactions > 0 {
                let _ = self
                    .client
                    .invoke(&tl::functions::messages::ReadReactions {
                        peer: (&peer).into(),
                        top_msg_id: None,
                        saved_peer_id: None,
                    })
                    .await;
            }
            if c.unread_mark {
                let _ = self
                    .client
                    .invoke(&tl::functions::messages::MarkDialogUnread {
                        unread: false,
                        parent_peer: None,
                        peer: tl::types::InputDialogPeer {
                            peer: (&peer).into(),
                        }
                        .into(),
                    })
                    .await;
            }
        }
        self.update_chat(chat_id, |c| {
            c.unread = 0;
            c.mentions = 0;
            c.reactions = 0;
            c.unread_mark = false;
            c.read_inbox = c.read_inbox.max(c.top_id);
        });
        self.after_action().await;
    }

    /// Статус «в сети» / «не в сети».
    async fn set_online(&self, online: bool) {
        let online = online && !self.settings().ghost.block_online();
        let _ = self
            .client
            .invoke(&tl::functions::account::UpdateStatus { offline: !online })
            .await;
    }

    /// Вызывается после любых действий, которые сервер может счесть
    /// активностью: в режиме призрака сразу шлём «не в сети».
    async fn after_action(&self) {
        if self.settings().ghost.block_online() {
            self.set_online(false).await;
        }
    }

    async fn send_typing(&self, chat_id: i64) {
        if self.settings().ghost.block_typing() {
            return;
        }
        {
            let Ok(mut t) = self.sh.typing_sent.lock() else { return };
            if t.get(&chat_id).is_some_and(|i| i.elapsed() < Duration::from_secs(5)) {
                return;
            }
            t.insert(chat_id, Instant::now());
        }
        let Ok(peer) = self.peer_ref(chat_id).await else { return };
        let _ = self
            .client
            .invoke(&tl::functions::messages::SetTyping {
                peer: (&peer).into(),
                top_msg_id: None,
                action: tl::enums::SendMessageAction::SendMessageTypingAction,
            })
            .await;
        self.after_action().await;
    }
}

// ═══════════════════════════ основной цикл ═══════════════════════════

struct Worker {
    store: Arc<Store>,
    sink: EventSink,
    sh: Arc<Shared>,
    session: Arc<DbSession>,
    ctx: Option<Ctx>,
    updates: Option<mpsc::Receiver<grammers_session::updates::UpdatesLike>>,
    login_token: Option<LoginToken>,
    password_token: Option<PasswordToken>,
    phone: String,
    started: bool,
}

async fn worker_main(
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    store: Arc<Store>,
    settings: Settings,
    sink: EventSink,
) {
    let sh = Arc::new(Shared {
        settings: RwLock::new(settings.clone()),
        chats: Mutex::new(HashMap::new()),
        names: Mutex::new(HashMap::new()),
        open_chat: AtomicI64::new(0),
        me_id: AtomicI64::new(store.kv_get("me_id").and_then(|s| s.parse().ok()).unwrap_or(0)),
        active: AtomicBool::new(true),
        self_deleted: Mutex::new(HashSet::new()),
        typing_sent: Mutex::new(HashMap::new()),
        images: Semaphore::new(4),
        avatars: Semaphore::new(4),
        sticker_px: std::sync::atomic::AtomicU32::new(192),
        image_queue: Mutex::new(Vec::new()),
        syncing: Mutex::new(HashSet::new()),
        picker_docs: Mutex::new(Vec::new()),
    });
    let session = Arc::new(DbSession::load(store.clone()));
    let mut w = Worker {
        store,
        sink,
        sh,
        session,
        ctx: None,
        updates: None,
        login_token: None,
        password_token: None,
        phone: String::new(),
        started: false,
    };

    if settings.has_api() {
        w.connect().await;
    } else {
        w.sink.send(Event::Auth(AuthState::NeedApi));
    }

    while let Some(cmd) = rx.recv().await {
        w.handle(cmd).await;
    }
}

impl Worker {
    async fn connect(&mut self) {
        let settings = self.sh.settings.read().map(|s| s.clone()).unwrap_or_default();
        if !settings.has_api() {
            self.sink.send(Event::Auth(AuthState::NeedApi));
            return;
        }
        if self.ctx.is_some() {
            return;
        }
        self.sink.send(Event::Auth(AuthState::Connecting));

        let params = ConnectionParams {
            device_model: "Rustgram Desktop".into(),
            system_version: "Windows".into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            updates_channel_capacity: NonZeroUsize::new(10_000).unwrap(),
            ..Default::default()
        };
        let pool = SenderPool::with_configuration(self.session.clone(), settings.api_id, params);
        let SenderPool { runner, handle, updates } = pool;
        tokio::spawn(runner.run());
        let client = Client::new(handle);
        let ctx = Ctx {
            client,
            session: self.session.clone(),
            store: self.store.clone(),
            sink: self.sink.clone(),
            sh: self.sh.clone(),
        };
        self.ctx = Some(ctx.clone());
        self.updates = Some(updates);

        // Мгновенный старт: если сессия есть, сразу показываем кэш.
        let cached_login = self.session.has_auth_key() && ctx.me() != 0;
        if cached_login {
            self.show_cached(&ctx);
        }

        let mut delay = 2;
        loop {
            match ctx.client.is_authorized().await {
                Ok(true) => {
                    self.on_authorized().await;
                    return;
                }
                Ok(false) => {
                    self.sink.send(Event::Connection(String::new()));
                    self.sink.send(Event::Auth(AuthState::NeedPhone));
                    return;
                }
                Err(InvocationError::Rpc(e)) => {
                    // Сервер ответил ошибкой — повтор не поможет.
                    log::warn!("is_authorized rpc: {e}");
                    self.sink.send(Event::Connection(String::new()));
                    if e.name.starts_with("API_ID") || e.name.contains("API_HASH") {
                        ctx.client.disconnect();
                        self.ctx = None;
                        self.sink.send(Event::Error(
                            "Telegram не принял api_id / api_hash. Проверьте их на my.telegram.org.".into(),
                        ));
                        self.sink.send(Event::Auth(AuthState::NeedApi));
                    } else {
                        self.sink.send(Event::Auth(AuthState::NeedPhone));
                    }
                    return;
                }
                Err(e) => {
                    log::warn!("is_authorized: {e}");
                    self.sink.send(Event::Connection(format!(
                        "Нет соединения с Telegram, повтор через {delay} с…"
                    )));
                    if !cached_login {
                        self.sink.send(Event::Auth(AuthState::Connecting));
                    }
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    delay = (delay * 2).min(30);
                }
            }
        }
    }

    /// Сбросить ключ авторизации и подключиться заново (чистая сессия).
    async fn reset_connection(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            ctx.client.disconnect();
        }
        self.updates = None;
        self.login_token = None;
        self.password_token = None;
        self.started = false;
        self.session.reset();
        self.connect().await;
    }

    fn show_cached(&self, ctx: &Ctx) {
        let chats = self.store.load_chats();
        if let Ok(mut map) = self.sh.chats.lock() {
            for c in &chats {
                map.insert(c.id, c.clone());
            }
        }
        self.sink.send(Event::Me {
            id: ctx.me(),
            name: self.store.kv_get("me_name").unwrap_or_default(),
            phone: self.store.kv_get("me_phone").unwrap_or_default(),
            username: self.store.kv_get("me_username").unwrap_or_default(),
        });
        self.sink.send(Event::Auth(AuthState::Ready));
        self.sink.send(Event::Chats(chats.clone()));
        if let Some(f) = self
            .store
            .kv_get("folders")
            .and_then(|s| serde_json::from_str::<Vec<Folder>>(&s).ok())
        {
            self.sink.send(Event::Folders(f));
        }
        // Аватарки грузятся лениво: интерфейс просит только видимые.
    }

    async fn on_authorized(&mut self) {
        let Some(ctx) = self.ctx.clone() else { return };
        self.sink.send(Event::Connection(String::new()));
        match ctx.client.get_me().await {
            Ok(me) => {
                let id = me.id().bot_api_dialog_id_unchecked();
                let prev: i64 = self.store.kv_get("me_id").and_then(|s| s.parse().ok()).unwrap_or(0);
                if prev != 0 && prev != id {
                    // Вошли в другой аккаунт — переписка прошлого не должна смешиваться.
                    self.store.clear_account_data();
                    if let Ok(mut c) = self.sh.chats.lock() {
                        c.clear();
                    }
                }
                let name = me.full_name();
                let phone = me.phone().map(|p| format!("+{p}")).unwrap_or_default();
                let username = me.username().map(|u| format!("@{u}")).unwrap_or_default();
                self.store.kv_set("me_id", &id.to_string());
                self.store.kv_set("me_name", &name);
                self.store.kv_set("me_phone", &phone);
                self.store.kv_set("me_username", &username);
                self.sh.me_id.store(id, Ordering::Relaxed);
                self.sink.send(Event::Me { id, name, phone, username });
                // Своя аватарка — для экрана настроек.
                let photo_id = me.photo().map(|p| p.photo_id).unwrap_or(0);
                if photo_id != 0 {
                    let actx = ctx.clone();
                    tokio::spawn(async move { load_avatar(&actx, id, photo_id).await });
                }
            }
            Err(e) => log::warn!("get_me: {e}"),
        }
        self.sink.send(Event::Auth(AuthState::Ready));

        if self.started {
            return;
        }
        self.started = true;

        // Поток обновлений.
        if let Some(updates) = self.updates.take() {
            let uctx = ctx.clone();
            tokio::spawn(async move {
                match uctx
                    .client
                    .stream_updates(updates, UpdatesConfiguration { catch_up: true })
                    .await
                {
                    Ok(mut stream) => loop {
                        match stream.next().await {
                            Ok(update) => handle_update(&uctx, update).await,
                            Err(e) => {
                                log::warn!("updates: {e}");
                                uctx.sink.send(Event::Connection(
                                    "Переподключение…".into(),
                                ));
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                uctx.sink.send(Event::Connection(String::new()));
                            }
                        }
                    },
                    Err(e) => uctx.sink.error("Обновления", e),
                }
            });
        }

        tokio::spawn(load_dialogs(ctx.clone()));
        tokio::spawn(load_folders(ctx.clone()));
        tokio::spawn(presence_loop(ctx.clone()));
    }

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Connect => {
                if let Ok(mut s) = self.sh.settings.write() {
                    *s = config::Settings::load();
                }
                self.connect().await;
            }
            Cmd::SettingsChanged(s) => {
                let ghost_on = s.ghost.block_online();
                if let Ok(mut cur) = self.sh.settings.write() {
                    *cur = s;
                }
                if let Some(ctx) = &self.ctx {
                    let ctx = ctx.clone();
                    tokio::spawn(async move {
                        if ghost_on {
                            ctx.set_online(false).await;
                        } else if ctx.sh.active.load(Ordering::Relaxed) {
                            ctx.set_online(true).await;
                        }
                    });
                }
            }
            Cmd::SetActive(active) => {
                self.sh.active.store(active, Ordering::Relaxed);
                if let Some(ctx) = &self.ctx {
                    let ctx = ctx.clone();
                    tokio::spawn(async move { ctx.set_online(active).await });
                }
            }
            Cmd::RequestCode(phone) => {
                let api_hash = self.sh.settings.read().map(|s| s.api_hash.clone()).unwrap_or_default();
                let phone = phone.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect::<String>();
                let mut restarts = 0;
                loop {
                    let Some(ctx) = self.ctx.clone() else { return };
                    match ctx.client.request_login_code(&phone, &api_hash).await {
                        Ok(token) => {
                            self.phone = phone;
                            self.login_token = Some(token);
                            self.password_token = None;
                            self.sink.send(Event::Auth(AuthState::NeedCode));
                            return;
                        }
                        // Telegram просит начать вход заново (обычно после прерванной
                        // попытки входа). Повторяем, а если не помогает — берём новый
                        // ключ авторизации, как это делают официальные клиенты.
                        Err(e) if is_rpc_prefix(&e, "AUTH_RESTART") && restarts < 3 => {
                            restarts += 1;
                            log::warn!("sendCode: AUTH_RESTART (попытка {restarts})");
                            if restarts == 3 {
                                self.reset_connection().await;
                            } else {
                                tokio::time::sleep(Duration::from_millis(800)).await;
                            }
                        }
                        Err(e) => {
                            let bad_api = is_rpc_prefix(&e, "API_ID");
                            self.sink.error("Не удалось отправить код", &e);
                            if bad_api {
                                ctx.client.disconnect();
                                self.ctx = None;
                                self.sink.send(Event::Auth(AuthState::NeedApi));
                            }
                            return;
                        }
                    }
                }
            }
            Cmd::SubmitCode(code) => {
                let (Some(ctx), Some(token)) = (self.ctx.clone(), self.login_token.as_ref()) else {
                    return;
                };
                match ctx.client.sign_in(token, code.trim()).await {
                    Ok(_) => {
                        self.login_token = None;
                        self.on_authorized().await;
                    }
                    Err(SignInError::PasswordRequired(pt)) => {
                        let hint = pt.hint().unwrap_or_default().to_string();
                        self.password_token = Some(pt);
                        self.sink.send(Event::Auth(AuthState::NeedPassword(hint)));
                    }
                    Err(SignInError::InvalidCode) => {
                        self.sink.send(Event::Error("Неверный код".into()))
                    }
                    Err(SignInError::SignUpRequired) => self.sink.send(Event::Error(
                        "Этот номер не зарегистрирован. Создайте аккаунт в официальном приложении.".into(),
                    )),
                    Err(e) => self.sink.error("Ошибка входа", e),
                }
            }
            Cmd::SubmitPassword(pw) => {
                let Some(ctx) = self.ctx.clone() else { return };
                // Параметры SRP одноразовые и быстро устаревают: перед каждой
                // попыткой берём свежие, иначе повторный ввод даёт SRP_ID_INVALID.
                let token = match ctx
                    .client
                    .invoke(&tl::functions::account::GetPassword {})
                    .await
                {
                    Ok(p) => PasswordToken::new(p.into()),
                    Err(e) => match self.password_token.take() {
                        Some(old) => {
                            log::warn!("account.getPassword: {e}");
                            old
                        }
                        None => {
                            self.sink.error("Ошибка входа", e);
                            return;
                        }
                    },
                };
                let hint = token.hint().unwrap_or_default().to_string();
                match ctx.client.check_password(token, pw.as_bytes()).await {
                    Ok(_) => {
                        self.password_token = None;
                        self.on_authorized().await;
                    }
                    Err(SignInError::InvalidPassword(_)) => {
                        self.sink.send(Event::Error("Неверный пароль".into()));
                        self.sink.send(Event::Auth(AuthState::NeedPassword(hint)));
                    }
                    Err(e) => {
                        self.sink.error("Ошибка входа", e);
                        self.sink.send(Event::Auth(AuthState::NeedPassword(hint)));
                    }
                }
            }
            Cmd::Logout => {
                if let Some(ctx) = self.ctx.take() {
                    let _ = ctx.client.sign_out().await;
                    ctx.client.disconnect();
                }
                self.session.reset();
                self.started = false;
                self.store.kv_del("me_id");
                self.sh.me_id.store(0, Ordering::Relaxed);
                if let Ok(mut c) = self.sh.chats.lock() {
                    c.clear();
                }
                self.sink.send(Event::Chats(Vec::new()));
                self.sink.send(Event::Info(
                    "Вы вышли из аккаунта. Сохранённая переписка осталась в базе.".into(),
                ));
                // Новое подключение для следующего входа.
                self.connect().await;
            }
            other => {
                let Some(ctx) = self.ctx.clone() else { return };
                // Открытый чат запоминаем сразу, до запуска задач: по нему
                // очередь картинок отбрасывает запросы из закрытых чатов.
                match &other {
                    Cmd::OpenChat(chat) | Cmd::JumpTo { chat, .. } => {
                        ctx.sh.open_chat.store(*chat, Ordering::Relaxed)
                    }
                    Cmd::CloseChat => ctx.sh.open_chat.store(0, Ordering::Relaxed),
                    _ => {}
                }
                tokio::spawn(run_cmd(ctx, other));
            }
        }
    }
}

/// Команды, которые выполняются параллельно, не блокируя основной цикл.
async fn run_cmd(ctx: Ctx, cmd: Cmd) {
    match cmd {
        Cmd::OpenChat(chat) => open_chat(&ctx, chat).await,
        Cmd::CloseChat => ctx.sh.open_chat.store(0, Ordering::Relaxed),
        Cmd::LoadOlder { chat, before } => load_older(&ctx, chat, before).await,
        Cmd::SyncHistory(chat) => sync_history(&ctx, chat).await,
        Cmd::LoadPicker => load_picker(&ctx).await,
        Cmd::SendDoc { chat, idx, reply_to } => send_doc(&ctx, chat, idx, reply_to).await,
        Cmd::LoadProfile(chat) => load_profile(&ctx, chat).await,
        Cmd::SetMuted { chat, muted } => set_muted(&ctx, chat, muted).await,
        Cmd::JumpTo { chat, id } => jump_to(&ctx, chat, id).await,
        Cmd::Send { chat, text, reply_to } => send_text(&ctx, chat, text, reply_to).await,
        Cmd::SendFiles { chat, paths, caption, reply_to } => {
            send_files(&ctx, chat, paths, caption, reply_to).await
        }
        Cmd::Edit { chat, id, text } => edit_message(&ctx, chat, id, text).await,
        Cmd::Delete { chat, ids, revoke } => delete_messages(&ctx, chat, ids, revoke).await,
        Cmd::Forward { from, ids, to } => forward(&ctx, from, ids, to).await,
        Cmd::MarkRead(chat) => ctx.mark_read(chat, true).await,
        Cmd::ReadAll => read_all(&ctx).await,
        Cmd::Download { chat, id, open } => download(&ctx, chat, id, open).await,
        Cmd::LoadAvatar { chat, photo_id } => load_avatar(&ctx, chat, photo_id).await,
        Cmd::SetStickerSize(px) => ctx.sh.sticker_px.store(px, Ordering::Relaxed),
        Cmd::LoadVoice { chat, id } => load_voice(&ctx, chat, id).await,
        Cmd::LoadFull { chat, id, max } => load_full(&ctx, chat, id, max).await,
        Cmd::LoadVideo { chat, id } => load_video(&ctx, chat, id).await,
        Cmd::React { chat, id, key } => react(&ctx, chat, id, key).await,
        Cmd::LoadQuickReactions => load_quick_reactions(&ctx).await,
        Cmd::ResolveUsername(name) => match ctx.client.resolve_username(&name).await {
            Ok(Some(peer)) => ctx.sink.send(Event::OpenPeer { chat: peer.id().bot_api_dialog_id_unchecked(), name }),
            Ok(None) => ctx.sink.send(Event::Error(format!("@{name} не найден"))),
            Err(e) => ctx.sink.error("Поиск по имени", e),
        },
        Cmd::MarkListened { chat, id } => mark_listened(&ctx, chat, id).await,
        Cmd::LoadImage { chat, id, max } => {
            if let Ok(mut q) = ctx.sh.image_queue.lock() {
                q.push((chat, id, max));
            }
            load_next_image(&ctx).await
        }
        Cmd::Typing(chat) => ctx.send_typing(chat).await,
        Cmd::SearchServer { chat, query } => search_server(&ctx, chat, query).await,
        Cmd::RefreshDialogs => {
            load_dialogs(ctx.clone()).await;
            load_folders(ctx).await;
        }
        _ => {}
    }
}

// ═══════════════════════════ диалоги и папки ═══════════════════════════

fn peer_display_name(peer: &Peer) -> String {
    match peer {
        Peer::User(u) => {
            if u.deleted() {
                "Удалённый аккаунт".into()
            } else {
                u.full_name()
            }
        }
        other => other.name().unwrap_or_default().to_string(),
    }
}

fn peer_kind(peer: &Peer) -> (ChatKind, bool) {
    match peer {
        Peer::User(u) if u.is_self() => (ChatKind::Saved, true),
        Peer::User(u) if u.is_bot() => (ChatKind::Bot, false),
        Peer::User(u) => (ChatKind::User, u.contact()),
        Peer::Channel(_) => (ChatKind::Channel, false),
        _ => (ChatKind::Group, false),
    }
}

/// id аватарки и DC, где она лежит.
fn peer_photo(peer: &Peer) -> (i64, i32) {
    match peer {
        Peer::User(u) => u.photo().map(|p| (p.photo_id, p.dc_id)),
        Peer::Group(g) => g.photo().map(|p| (p.photo_id, p.dc_id)),
        Peer::Channel(c) => c.photo().map(|p| (p.photo_id, p.dc_id)),
        _ => None,
    }
    .unwrap_or((0, 0))
}

fn chat_from_peer(peer: &Peer) -> ChatRow {
    let (kind, is_contact) = peer_kind(peer);
    ChatRow {
        id: peer.id().bot_api_dialog_id_unchecked(),
        name: if kind == ChatKind::Saved {
            "Избранное".into()
        } else {
            peer_display_name(peer)
        },
        kind,
        is_contact,
        pinned: -1,
        photo_id: peer_photo(peer).0,
        photo_dc: peer_photo(peer).1,
        can_write: match peer {
            Peer::Channel(c) => c.admin_rights().is_some(),
            _ => true,
        },
        ..Default::default()
    }
}

fn dialog_to_chat(ctx: &Ctx, d: &Dialog, pin_idx: &mut i32) -> ChatRow {
    let mut c = chat_from_peer(d.peer());
    if let tl::enums::Dialog::Dialog(x) = &d.raw {
        c.unread = x.unread_count;
        c.mentions = x.unread_mentions_count;
        c.reactions = x.unread_reactions_count;
        c.unread_mark = x.unread_mark;
        c.folder_id = x.folder_id.unwrap_or(0);
        c.top_id = x.top_message;
        c.read_inbox = x.read_inbox_max_id;
        c.read_outbox = x.read_outbox_max_id;
        let tl::enums::PeerNotifySettings::Settings(ns) = &x.notify_settings;
        c.muted = ns.mute_until.is_some_and(|t| t as i64 > now_ts());
        if x.pinned {
            c.pinned = *pin_idx;
            *pin_idx += 1;
        }
    }
    if let Some(m) = &d.last_message {
        let row = msg_to_row(ctx, m, c.id);
        c.last_text = preview_text(&row, c.kind);
        c.last_date = row.date;
        c.last_out = row.out;
    }
    if let Peer::User(u) = d.peer()
        && !u.is_self()
        && !u.is_bot()
    {
        ctx.sink.send(Event::UserStatus { chat: c.id, text: status_text(u.status()) });
    }
    c
}

async fn load_dialogs(ctx: Ctx) {
    ctx.sink.send(Event::Connection("Загрузка чатов…".into()));
    let mut iter = ctx.client.iter_dialogs();
    let mut all: Vec<ChatRow> = Vec::new();
    let (mut pin_main, mut pin_archive) = (0, 0);
    let mut last_emit = Instant::now();
    loop {
        match iter.next().await {
            Ok(Some(d)) => {
                let archived = matches!(&d.raw, tl::enums::Dialog::Dialog(x) if x.folder_id == Some(1));
                let pin = if archived { &mut pin_archive } else { &mut pin_main };
                let row = dialog_to_chat(&ctx, &d, pin);
                ctx.remember_name(row.id, &row.name);
                all.push(row);
                // Показываем список по мере загрузки.
                if last_emit.elapsed() > Duration::from_millis(400) {
                    merge_chats(&ctx, &all, false);
                    last_emit = Instant::now();
                }
            }
            Ok(None) => break,
            Err(e) => {
                ctx.sink.error("Загрузка чатов", e);
                break;
            }
        }
    }
    merge_chats(&ctx, &all, true);
    ctx.sink.send(Event::Connection(String::new()));
}

/// Аватарка чата: из кэша, а если её там нет — скачать (сразу из нужного DC)
/// и положить в кэш. Старые аватарки этого чата из кэша удаляются.
async fn load_avatar(ctx: &Ctx, chat: i64, photo_id: i64) {
    let Ok(_permit) = ctx.sh.avatars.acquire().await else { return };
    let key = crate::cache::avatar_key(chat, photo_id);
    let bytes = match crate::cache::get_or_import(&key, &avatar_path(chat, photo_id)) {
        Some(b) if !b.is_empty() => b,
        _ => {
            let Ok(peer) = ctx.peer_ref(chat).await else { return };
            let dc = ctx.chat(chat).map(|c| c.photo_dc).filter(|dc| *dc > 0);
            let f = StoredFile {
                dc,
                loc: tl::enums::InputFileLocation::InputPeerPhotoFileLocation(
                    tl::types::InputPeerPhotoFileLocation { big: false, peer: peer.into(), photo_id },
                ),
            };
            let mut it = ctx.client.iter_download(&f);
            let mut buf = Vec::new();
            loop {
                match it.next().await {
                    Ok(Some(chunk)) => buf.extend(chunk),
                    Ok(None) => break,
                    Err(e) => {
                        log::warn!("avatar {chat}: {e}");
                        return;
                    }
                }
            }
            crate::cache::remove_prefix(&format!("avatar:{chat}:"));
            crate::cache::put(&key, &buf);
            buf
        }
    };
    if let Ok(Some(px)) = tokio::task::spawn_blocking(move || decode_avatar(&bytes)).await {
        ctx.sink.send(Event::Avatar { chat, buf: px });
    }
}

/// Объединяет свежий список диалогов с тем, что уже известно.
fn merge_chats(ctx: &Ctx, fresh: &[ChatRow], complete: bool) {
    let list = {
        let Ok(mut map) = ctx.sh.chats.lock() else { return };
        let fresh_ids: HashSet<i64> = fresh.iter().map(|c| c.id).collect();
        for c in fresh {
            map.insert(c.id, c.clone());
        }
        if complete {
            // Чаты, которых больше нет в списке (вышли/удалили), убираем из списка,
            // но их сообщения остаются в базе.
            map.retain(|id, _| fresh_ids.contains(id));
        }
        map.values().cloned().collect::<Vec<_>>()
    };
    ctx.store.upsert_chats(fresh);
    if complete {
        ctx.store.upsert_chats(&list);
    }
    ctx.sink.send(Event::Chats(list));
}

fn text_of(t: &tl::enums::TextWithEntities) -> String {
    let tl::enums::TextWithEntities::Entities(t) = t;
    t.text.clone()
}

async fn load_folders(ctx: Ctx) {
    let res = ctx
        .client
        .invoke(&tl::functions::messages::GetDialogFilters {})
        .await;
    let filters = match res {
        Ok(tl::enums::messages::DialogFilters::Filters(f)) => f.filters,
        Err(e) => {
            log::warn!("folders: {e}");
            return;
        }
    };
    let me = ctx.me();
    let ids = |peers: &[tl::enums::InputPeer]| -> Vec<i64> {
        peers
            .iter()
            .map(|p| {
                let r: PeerRef = p.into();
                r.id.bot_api_dialog_id().unwrap_or(me)
            })
            .collect()
    };
    let mut out = Vec::new();
    for f in filters {
        match f {
            tl::enums::DialogFilter::Filter(f) => out.push(Folder {
                id: f.id,
                title: text_of(&f.title),
                emoticon: f.emoticon.unwrap_or_default(),
                include: ids(&f.include_peers),
                exclude: ids(&f.exclude_peers),
                pinned: ids(&f.pinned_peers),
                contacts: f.contacts,
                non_contacts: f.non_contacts,
                groups: f.groups,
                broadcasts: f.broadcasts,
                bots: f.bots,
                exclude_muted: f.exclude_muted,
                exclude_read: f.exclude_read,
                exclude_archived: f.exclude_archived,
            }),
            tl::enums::DialogFilter::Chatlist(f) => out.push(Folder {
                id: f.id,
                title: text_of(&f.title),
                emoticon: f.emoticon.unwrap_or_default(),
                include: ids(&f.include_peers),
                pinned: ids(&f.pinned_peers),
                ..Default::default()
            }),
            tl::enums::DialogFilter::Default => {}
        }
    }
    if let Ok(json) = serde_json::to_string(&out) {
        ctx.store.kv_set("folders", &json);
    }
    ctx.sink.send(Event::Folders(out));
}

/// Поддерживает статус «в сети» / «не в сети» согласно настройкам.
async fn presence_loop(ctx: Ctx) {
    let mut last_online = Instant::now() - Duration::from_secs(3600);
    loop {
        let s = ctx.settings();
        if s.ghost.block_online() {
            // Telegram может пометить нас «в сети» после запросов — перебиваем.
            ctx.set_online(false).await;
        } else if ctx.sh.active.load(Ordering::Relaxed) {
            if last_online.elapsed() > Duration::from_secs(240) {
                ctx.set_online(true).await;
                last_online = Instant::now();
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

// ═══════════════════════════ сообщения ═══════════════════════════

fn raw_fields(m: &Message) -> (i64, i64, i64, Option<tl::enums::MessageFwdHeader>) {
    match &m.raw {
        tl::enums::Message::Message(r) => (
            r.date as i64,
            if r.edit_hide { 0 } else { r.edit_date.unwrap_or(0) as i64 },
            r.grouped_id.unwrap_or(0),
            r.fwd_from.clone(),
        ),
        tl::enums::Message::Service(s) => (s.date as i64, 0, 0, None),
        tl::enums::Message::Empty(_) => (0, 0, 0, None),
    }
}

fn human_size(bytes: i64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} ГБ", b / 1024.0 / 1024.0 / 1024.0)
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} МБ", b / 1024.0 / 1024.0)
    } else if b >= 1024.0 {
        format!("{:.0} КБ", b / 1024.0)
    } else {
        format!("{bytes} Б")
    }
}

pub fn format_size(bytes: i64) -> String {
    human_size(bytes)
}

/// Волна голосового из `DocumentAttributeAudio` (5-битные значения, упакованные).
fn voice_waveform(d: &grammers_client::media::Document) -> Vec<u8> {
    if let Some(tl::enums::Document::Document(doc)) = &d.raw.document {
        for a in &doc.attributes {
            if let tl::enums::DocumentAttribute::Audio(a) = a
                && a.voice
            {
                return a.waveform.clone().unwrap_or_default();
            }
        }
    }
    Vec::new()
}

fn doc_attrs(d: &grammers_client::media::Document) -> (bool, bool) {
    // (голосовое, видеосообщение-кружок)
    let mut voice = false;
    let mut round = false;
    if let Some(tl::enums::Document::Document(doc)) = &d.raw.document {
        for a in &doc.attributes {
            match a {
                tl::enums::DocumentAttribute::Audio(a) if a.voice => voice = true,
                tl::enums::DocumentAttribute::Video(v) if v.round_message => round = true,
                _ => {}
            }
        }
    }
    (voice, round)
}

fn classify_media(m: &Message) -> (MediaKind, String, i32, i32, i64) {
    let Some(media) = m.media() else {
        return (MediaKind::None, String::new(), 0, 0, 0);
    };
    match media {
        Media::Photo(p) => {
            let (w, h) = p
                .thumbs()
                .iter()
                .filter_map(|s| match s {
                    grammers_client::media::PhotoSize::Size(s) => Some((s.width, s.height)),
                    _ => None,
                })
                .max_by_key(|(w, h)| w * h)
                .unwrap_or((0, 0));
            (MediaKind::Photo, "Фото".into(), w, h, p.size().unwrap_or(0) as i64)
        }
        Media::Sticker(s) => {
            let mime = s.document.mime_type().unwrap_or_default();
            let kind = match mime {
                "application/x-tgsticker" => MediaKind::AnimatedSticker,
                "image/webp" if !s.is_animated() => MediaKind::Sticker,
                _ => MediaKind::VideoSticker,
            };
            let (w, h) = s.document.resolution().unwrap_or((512, 512));
            (
                kind,
                s.emoji().to_string(),
                w,
                h,
                s.document.size().unwrap_or(0) as i64,
            )
        }
        Media::Document(d) => {
            let mime = d.mime_type().unwrap_or_default().to_string();
            let size = d.size().unwrap_or(0) as i64;
            let (w, h) = d.resolution().unwrap_or((0, 0));
            let (voice, round) = doc_attrs(&d);
            let name = d.name().filter(|n| !n.is_empty()).map(str::to_string);
            if voice {
                let dur = d.duration().unwrap_or(0.0) as i64;
                // media_w — длительность в секундах (для плеера в ленте).
                (MediaKind::Voice, format!("Голосовое {}:{:02}", dur / 60, dur % 60), dur as i32, 0, size)
            } else if round {
                // Кружок: media_w — длительность в секундах (как у голосовых).
                let dur = d.duration().unwrap_or(0.0).round() as i64;
                (MediaKind::Round, format!("Видеосообщение {}:{:02}", dur / 60, dur % 60), dur as i32, 0, size)
            } else if mime.starts_with("video/") {
                if d.is_animated() {
                    (MediaKind::Gif, name.unwrap_or_else(|| "GIF".into()), w, h, size)
                } else {
                    // Длительность — в подписи («Видео 0:15»): по ней лента рисует метку.
                    let dur = d.duration().unwrap_or(0.0).round() as i64;
                    (MediaKind::Video, format!("Видео {}:{:02}", dur / 60, dur % 60), w, h, size)
                }
            } else if mime.starts_with("audio/") {
                let title = match (d.performer(), d.audio_title()) {
                    (Some(p), Some(t)) => format!("{p} — {t}"),
                    (_, Some(t)) => t.to_string(),
                    _ => name.clone().unwrap_or_else(|| "Аудио".into()),
                };
                (MediaKind::Audio, title, 0, 0, size)
            } else {
                (MediaKind::Document, name.unwrap_or_else(|| "Файл".into()), 0, 0, size)
            }
        }
        Media::Contact(c) => (
            MediaKind::Other,
            format!("👤 Контакт: {} {} {}", c.first_name(), c.last_name(), c.phone_number()),
            0,
            0,
            0,
        ),
        Media::Poll(p) => (MediaKind::Other, format!("📊 Опрос: {}", text_of(p.question())), 0, 0, 0),
        Media::Geo(_) | Media::GeoLive(_) => (MediaKind::Other, "📍 Геопозиция".into(), 0, 0, 0),
        Media::Venue(v) => (MediaKind::Other, format!("📍 {}, {}", v.title(), v.address()), 0, 0, 0),
        Media::Dice(d) => (MediaKind::Other, format!("{} {}", d.emoji(), d.value()), 0, 0, 0),
        Media::WebPage(_) => (MediaKind::None, String::new(), 0, 0, 0),
        _ => (MediaKind::Other, "Вложение".into(), 0, 0, 0),
    }
}

fn action_text(ctx: &Ctx, m: &Message) -> String {
    use tl::enums::MessageAction as A;
    let who = m
        .sender()
        .map(peer_display_name)
        .unwrap_or_else(|| "Кто-то".into());
    let users = |ids: &[i64]| -> String {
        ids.iter()
            .map(|id| ctx.name_of(*id).unwrap_or_else(|| format!("#{id}")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match m.action() {
        Some(A::ChatCreate(a)) => format!("{who} создал(а) группу «{}»", a.title),
        Some(A::ChannelCreate(a)) => format!("Канал «{}» создан", a.title),
        Some(A::ChatEditTitle(a)) => format!("{who} изменил(а) название: «{}»", a.title),
        Some(A::ChatEditPhoto(_)) => format!("{who} изменил(а) фото"),
        Some(A::ChatDeletePhoto) => format!("{who} удалил(а) фото"),
        Some(A::ChatAddUser(a)) => format!("{who} добавил(а) {}", users(&a.users)),
        Some(A::ChatDeleteUser(a)) => format!("{who} удалил(а) {}", users(&[a.user_id])),
        Some(A::ChatJoinedByLink(_)) | Some(A::ChatJoinedByRequest) => {
            format!("{who} присоединился(-ась) по ссылке")
        }
        Some(A::PinMessage) => format!("{who} закрепил(а) сообщение"),
        Some(A::HistoryClear) => "История очищена".into(),
        Some(A::PhoneCall(c)) => {
            if c.video { "📹 Видеозвонок".into() } else { "📞 Звонок".into() }
        }
        Some(A::ScreenshotTaken) => format!("{who} сделал(а) скриншот"),
        Some(A::ContactSignUp) => format!("{who} теперь в Telegram"),
        Some(A::GroupCall(_)) => "Видеочат".into(),
        Some(A::ChatMigrateTo(_)) | Some(A::ChannelMigrateFrom(_)) => {
            "Группа преобразована в супергруппу".into()
        }
        Some(_) => "Служебное сообщение".into(),
        None => String::new(),
    }
}

fn msg_to_row(ctx: &Ctx, m: &Message, chat_id: i64) -> MsgRow {
    let (date, edit_date, grouped_id, fwd) = raw_fields(m);
    let me = ctx.me();
    let sender_id = m
        .sender_id()
        .map(|p| p.bot_api_dialog_id().unwrap_or(me))
        .unwrap_or(chat_id);
    let mut sender_name = m.sender().map(peer_display_name).unwrap_or_default();
    if sender_name.is_empty() {
        sender_name = ctx.name_of(sender_id).unwrap_or_default();
    }
    ctx.remember_name(sender_id, &sender_name);
    let fwd_from = fwd
        .map(|f| {
            let tl::enums::MessageFwdHeader::Header(h) = f;
            h.from_name
                .clone()
                .or_else(|| {
                    h.from_id
                        .as_ref()
                        .and_then(|p| ctx.name_of(PeerId::from(p).bot_api_dialog_id_unchecked()))
                })
                .unwrap_or_else(|| "скрытый пользователь".into())
        })
        .unwrap_or_default();
    let mut service = matches!(m.raw, tl::enums::Message::Service(_));
    let (media_kind, media_desc, media_w, media_h, media_size) =
        if let Some(tl::enums::MessageAction::PhoneCall(c)) = m.action() {
            // Звонки — отдельным «пузырём» с иконкой, как в Telegram.
            service = false;
            use tl::enums::PhoneCallDiscardReason as R;
            let missed = matches!(c.reason, Some(R::Missed) | Some(R::Busy));
            let kind = if c.video { "видеозвонок" } else { "звонок" };
            let title = match (m.outgoing(), missed) {
                (true, true) => format!("Отменённый {kind}"),
                (true, false) => format!("Исходящий {kind}"),
                (false, true) => format!("Пропущенный {kind}"),
                (false, false) => format!("Входящий {kind}"),
            };
            (MediaKind::Call, title, c.duration.unwrap_or(0), missed as i32, 0)
        } else if service {
            (MediaKind::None, String::new(), 0, 0, 0)
        } else {
            classify_media(m)
        };
    // Картинки: stripped-превью и адрес файла; голосовые: волна и адрес файла.
    let (thumb, media_loc) = if media_kind.is_inline_image() || media_kind == MediaKind::Voice {
        m.media().map(|md| media_thumb_loc(&md)).unwrap_or_default()
    } else {
        Default::default()
    };
    // Форматирование текста (служебные сообщения — свой текст, без него).
    let entities = match &m.raw {
        tl::enums::Message::Message(r) if !service => crate::format::pack(r.entities.as_deref().unwrap_or_default()),
        _ => Vec::new(),
    };
    let reactions = match &m.raw {
        tl::enums::Message::Message(r) => r.reactions.as_ref().map(crate::reactions::pack).unwrap_or_default(),
        _ => Vec::new(),
    };
    // У фото — ещё адрес полного размера для просмотрщика.
    let full_loc = match m.media() {
        Some(Media::Photo(p)) => full_photo_loc(&p),
        _ => Vec::new(),
    };
    MsgRow {
        chat_id,
        id: m.id(),
        sender_id,
        sender_name,
        out: m.outgoing(),
        date,
        text: if service {
            action_text(ctx, m)
        } else if media_kind == MediaKind::Call {
            String::new()
        } else {
            m.text().to_string()
        },
        media_kind,
        media_desc,
        media_w,
        media_h,
        media_size,
        media_path: String::new(),
        reply_to: m.reply_to_message_id().unwrap_or(0),
        fwd_from,
        edit_date,
        deleted_at: 0,
        edits: 0,
        service,
        grouped_id,
        thumb,
        media_loc,
        full_loc,
        entities,
        reactions,
    }
}

/// Текст для превью в списке чатов.
pub fn preview_text(m: &MsgRow, kind: ChatKind) -> String {
    let body = if !m.text.is_empty() {
        m.text.replace('\n', " ")
    } else {
        match m.media_kind {
            MediaKind::Photo => "🖼 Фото".into(),
            MediaKind::Video => "📹 Видео".into(),
            MediaKind::Round => "📹 Видеосообщение".into(),
            MediaKind::Gif => "GIF".into(),
            MediaKind::Voice => "🎤 Голосовое сообщение".into(),
            MediaKind::Audio => format!("🎵 {}", m.media_desc),
            MediaKind::Document => format!("📄 {}", m.media_desc),
            MediaKind::Sticker | MediaKind::AnimatedSticker | MediaKind::VideoSticker => {
                format!("{} Стикер", m.media_desc)
            }
            MediaKind::Other => m.media_desc.clone(),
            MediaKind::Call => format!("📞 {}", m.media_desc),
            MediaKind::None => String::new(),
        }
    };
    if m.service {
        return body;
    }
    let prefix = if m.out {
        "Вы: ".to_string()
    } else if kind == ChatKind::Group && !m.sender_name.is_empty() {
        format!("{}: ", m.sender_name.split(' ').next().unwrap_or(""))
    } else {
        String::new()
    };
    let mut s: String = format!("{prefix}{body}");
    if s.chars().count() > 120 {
        s = s.chars().take(120).collect();
    }
    s
}

async fn fetch_rows(
    ctx: &Ctx,
    chat: i64,
    offset_id: i32,
    limit: usize,
) -> anyhow::Result<Vec<MsgRow>> {
    let peer = ctx.peer_ref(chat).await?;
    let mut iter = ctx.client.iter_messages(peer).limit(limit);
    if offset_id > 0 {
        iter = iter.offset_id(offset_id);
    }
    let mut rows = Vec::with_capacity(limit);
    while let Some(m) = iter.next().await? {
        rows.push(msg_to_row(ctx, &m, chat));
    }
    Ok(rows)
}

/// Сохраняет страницу истории и помечает пропавшие (удалённые офлайн) сообщения.
fn save_page(ctx: &Ctx, chat: i64, rows: &[MsgRow], upper: i32) -> (i32, i32) {
    let s = ctx.settings();
    ctx.store.upsert_messages(rows, s.save_edits);
    let min = rows.iter().map(|r| r.id).min().unwrap_or(0);
    let max = rows.iter().map(|r| r.id).max().unwrap_or(0).max(upper);
    if !rows.is_empty() {
        let ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
        if s.save_deleted {
            let gone = ctx.store.mark_missing_deleted(chat, min, max, &ids, now_ts());
            if !gone.is_empty() {
                log::info!("{chat}: {} сообщений удалено, пока клиент был закрыт", gone.len());
            }
        }
    }
    (min, max)
}

async fn open_chat(ctx: &Ctx, chat: i64) {
    ctx.sh.open_chat.store(chat, Ordering::Relaxed);
    // 1. Мгновенно — из локальной базы.
    let cached = ctx.store.load_latest(chat, PAGE);
    ctx.sink.send(Event::History {
        chat,
        msgs: cached,
        mode: HistoryMode::Replace,
        at_start: false,
    });
    // 2. Свежие данные с сервера.
    match fetch_rows(ctx, chat, 0, PAGE).await {
        Ok(rows) => {
            if ctx.sh.open_chat.load(Ordering::Relaxed) != chat {
                return;
            }
            let at_start = rows.len() < PAGE;
            let (min, _) = save_page(ctx, chat, &rows, 0);
            let msgs = if rows.is_empty() {
                ctx.store.load_latest(chat, PAGE)
            } else {
                ctx.store.load_range(chat, min, i32::MAX)
            };
            ctx.sink.send(Event::History {
                chat,
                msgs,
                mode: HistoryMode::Replace,
                at_start,
            });
            if let Some(last) = rows.first() {
                ctx.update_chat(chat, |c| {
                    if last.id >= c.top_id {
                        c.top_id = last.id;
                        c.last_date = last.date;
                        c.last_text = preview_text(last, c.kind);
                        c.last_out = last.out;
                    }
                });
            }
        }
        Err(e) => ctx.sink.error("Загрузка истории", e),
    }
    // 3. Прочитать — только если не включён режим призрака.
    if ctx.sh.active.load(Ordering::Relaxed)
        && ctx.chat(chat).is_some_and(|c| c.unread > 0 || c.unread_mark || c.mentions > 0)
    {
        ctx.mark_read(chat, false).await;
    }
}

fn synced_key(chat: i64) -> String {
    format!("synced:{chat}")
}

async fn load_older(ctx: &Ctx, chat: i64, before: i32) {
    // Если история чата уже скачана целиком — отдаём из базы мгновенно.
    if ctx.store.kv_get(&synced_key(chat)).is_some() {
        let local = ctx.store.load_before(chat, before, PAGE_OLDER);
        let at_start = local.len() < PAGE_OLDER;
        ctx.sink.send(Event::History {
            chat,
            msgs: local,
            mode: HistoryMode::Prepend,
            at_start,
        });
        return;
    }
    let (msgs, at_start) = match fetch_rows(ctx, chat, before, PAGE_OLDER).await {
        Ok(rows) if !rows.is_empty() => {
            let at_start = rows.len() < PAGE_OLDER;
            let (min, _) = save_page(ctx, chat, &rows, before - 1);
            (ctx.store.load_range(chat, min, before - 1), at_start)
        }
        Ok(_) => (ctx.store.load_before(chat, before, PAGE_OLDER), true),
        Err(e) => {
            log::warn!("load_older: {e}");
            let local = ctx.store.load_before(chat, before, PAGE_OLDER);
            let end = local.is_empty();
            (local, end)
        }
    };
    ctx.sink.send(Event::History {
        chat,
        msgs,
        mode: HistoryMode::Prepend,
        at_start,
    });
}

async fn jump_to(ctx: &Ctx, chat: i64, id: i32) {
    ctx.sh.open_chat.store(chat, Ordering::Relaxed);
    let msgs = match fetch_rows(ctx, chat, id + 25, PAGE).await {
        Ok(rows) if !rows.is_empty() => {
            let (min, max) = save_page(ctx, chat, &rows, 0);
            ctx.store.load_range(chat, min, max)
        }
        _ => ctx.store.load_range(chat, id - 25, id + 25),
    };
    ctx.sink.send(Event::History {
        chat,
        msgs,
        mode: HistoryMode::Around(id),
        at_start: false,
    });
}

fn apply_sent(ctx: &Ctx, chat: i64, m: &Message) {
    let row = msg_to_row(ctx, m, chat);
    let saved = ctx.store.upsert_messages(std::slice::from_ref(&row), false);
    if let Some(o) = saved.into_iter().next() {
        ctx.update_chat(chat, |c| {
            c.top_id = c.top_id.max(o.row.id);
            c.last_date = o.row.date;
            c.last_text = preview_text(&o.row, c.kind);
            c.last_out = true;
        });
        ctx.sink.send(Event::MsgUpsert {
            row: o.row,
            is_new: true,
            notify: false,
        });
    }
}

async fn after_send(ctx: &Ctx, chat: i64) {
    let s = ctx.settings();
    if s.ghost.enabled && s.ghost.read_on_send {
        ctx.mark_read(chat, true).await;
    } else {
        ctx.after_action().await;
    }
}

async fn send_text(ctx: &Ctx, chat: i64, text: String, reply_to: Option<i32>) {
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => return ctx.sink.error("Отправка", e),
    };
    let msg = InputMessage::new().text(text).reply_to(reply_to);
    match ctx.client.send_message(peer, msg).await {
        Ok(m) => apply_sent(ctx, chat, &m),
        Err(e) => ctx.sink.error("Не удалось отправить", e),
    }
    after_send(ctx, chat).await;
}

fn is_photo_path(p: &Path) -> bool {
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let small = std::fs::metadata(p).map(|m| m.len() < 10 * 1024 * 1024).unwrap_or(false);
    small && matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp")
}

async fn send_files(
    ctx: &Ctx,
    chat: i64,
    paths: Vec<PathBuf>,
    caption: String,
    reply_to: Option<i32>,
) {
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => return ctx.sink.error("Отправка", e),
    };
    let total = paths.len();
    for (i, path) in paths.into_iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        ctx.sink.send(Event::Info(format!("Загрузка {name} ({}/{total})…", i + 1)));
        let uploaded = match ctx.client.upload_file(&path).await {
            Ok(u) => u,
            Err(e) => {
                ctx.sink.error(&format!("Не удалось загрузить {name}"), e);
                continue;
            }
        };
        let mut msg = InputMessage::new()
            .text(if i == 0 { caption.clone() } else { String::new() })
            .reply_to(if i == 0 { reply_to } else { None });
        msg = if is_photo_path(&path) {
            msg.photo(uploaded)
        } else {
            msg.document(uploaded)
        };
        match ctx.client.send_message(peer, msg).await {
            Ok(m) => apply_sent(ctx, chat, &m),
            Err(e) => ctx.sink.error(&format!("Не удалось отправить {name}"), e),
        }
    }
    ctx.sink.send(Event::Info(String::new()));
    after_send(ctx, chat).await;
}

async fn edit_message(ctx: &Ctx, chat: i64, id: i32, text: String) {
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => return ctx.sink.error("Редактирование", e),
    };
    match ctx
        .client
        .edit_message(peer, id, InputMessage::new().text(text.clone()))
        .await
    {
        Ok(()) => {
            if let Some(mut row) = ctx.store.get_message(chat, id) {
                row.text = text;
                row.edit_date = now_ts();
                let s = ctx.settings();
                if let Some(o) = ctx
                    .store
                    .upsert_messages(std::slice::from_ref(&row), s.save_edits)
                    .into_iter()
                    .next()
                {
                    ctx.sink.send(Event::MsgUpsert {
                        row: o.row,
                        is_new: false,
                        notify: false,
                    });
                }
            }
        }
        Err(e) => ctx.sink.error("Не удалось изменить", e),
    }
    ctx.after_action().await;
}

async fn delete_messages(ctx: &Ctx, chat: i64, ids: Vec<i32>, revoke: bool) {
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => return ctx.sink.error("Удаление", e),
    };
    if let Ok(mut s) = ctx.sh.self_deleted.lock() {
        s.extend(ids.iter().copied());
    }
    let res = if revoke || peer.id.kind() == PeerKind::Channel {
        ctx.client.delete_messages(peer, &ids).await.map(drop)
    } else {
        ctx.client
            .invoke(&tl::functions::messages::DeleteMessages {
                revoke: false,
                id: ids.clone(),
            })
            .await
            .map(drop)
    };
    match res {
        Ok(()) => {
            ctx.store.remove_messages(Some(chat), &ids);
            ctx.sink.send(Event::MsgRemoved { chat, ids });
        }
        Err(e) => ctx.sink.error("Не удалось удалить", e),
    }
    ctx.after_action().await;
}

async fn forward(ctx: &Ctx, from: i64, ids: Vec<i32>, to: i64) {
    let (src, dst) = match (ctx.peer_ref(from).await, ctx.peer_ref(to).await) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return ctx.sink.error("Пересылка", e),
    };
    match ctx.client.forward_messages(dst, &ids, src).await {
        Ok(msgs) => {
            for m in msgs.into_iter().flatten() {
                apply_sent(ctx, to, &m);
            }
            ctx.sink.send(Event::Info("Переслано".into()));
        }
        Err(e) => ctx.sink.error("Не удалось переслать", e),
    }
    ctx.after_action().await;
}

/// «Прочитать всё»: все чаты, группы, каналы, упоминания и реакции.
async fn read_all(ctx: &Ctx) {
    let targets: Vec<ChatRow> = ctx
        .sh
        .chats
        .lock()
        .map(|m| {
            m.values()
                .filter(|c| c.unread > 0 || c.unread_mark || c.mentions > 0 || c.reactions > 0)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let total = targets.len();
    ctx.sink.send(Event::ReadAllProgress { done: 0, total });
    for (i, c) in targets.iter().enumerate() {
        ctx.mark_read(c.id, true).await;
        ctx.sink.send(Event::ReadAllProgress { done: i + 1, total });
        // Небольшая пауза, чтобы не словить FLOOD_WAIT на больших аккаунтах.
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    ctx.after_action().await;
    ctx.sink.send(Event::Info(if total == 0 {
        "Непрочитанных нет".into()
    } else {
        format!("Прочитано чатов: {total}")
    }));
}

async fn search_server(ctx: &Ctx, chat: i64, query: String) {
    let Ok(peer) = ctx.peer_ref(chat).await else { return };
    let mut iter = ctx.client.search_messages(peer).query(&query);
    let mut rows = Vec::new();
    while rows.len() < 100 {
        match iter.next().await {
            Ok(Some(m)) => rows.push(msg_to_row(ctx, &m, chat)),
            Ok(None) => break,
            Err(e) => {
                ctx.sink.error("Поиск", e);
                break;
            }
        }
    }
    ctx.store.upsert_messages(&rows, ctx.settings().save_edits);
    ctx.sink.send(Event::SearchResults { chat, msgs: rows });
}

/// Скачивает всю историю чата в локальную базу пачками по 100 сообщений.
/// Повторный вызов для того же чата останавливает загрузку.
async fn sync_history(ctx: &Ctx, chat: i64) {
    {
        let Ok(mut set) = ctx.sh.syncing.lock() else { return };
        if !set.insert(chat) {
            set.remove(&chat);
            return;
        }
    }
    let running = |ctx: &Ctx| ctx.sh.syncing.lock().is_ok_and(|s| s.contains(&chat));
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => {
            ctx.sh.syncing.lock().map(|mut s| s.remove(&chat)).ok();
            ctx.sink.send(Event::SyncProgress { chat, done: 0, total: 0, finished: true });
            return ctx.sink.error("Загрузка истории", e);
        }
    };
    let mut iter = ctx.client.iter_messages(peer);
    let total = iter.total().await.unwrap_or(0);
    ctx.sink.send(Event::SyncProgress { chat, done: 0, total, finished: false });

    let mut batch: Vec<MsgRow> = Vec::with_capacity(200);
    let mut done = 0usize;
    // Нижняя граница предыдущей пачки: пропуски между пачками тоже проверяются
    // на удалённые сообщения.
    let mut prev_min = 0i32;
    let mut complete = false;
    let flush = |batch: &mut Vec<MsgRow>, prev_min: &mut i32| {
        if batch.is_empty() {
            return;
        }
        let upper = if *prev_min > 0 { *prev_min - 1 } else { 0 };
        let (min, _) = save_page(ctx, chat, batch, upper);
        *prev_min = min;
        batch.clear();
    };
    while running(ctx) {
        match iter.next().await {
            Ok(Some(m)) => {
                batch.push(msg_to_row(ctx, &m, chat));
                done += 1;
                if batch.len() >= 200 {
                    flush(&mut batch, &mut prev_min);
                    ctx.sink.send(Event::SyncProgress { chat, done, total, finished: false });
                }
            }
            Ok(None) => {
                complete = true;
                break;
            }
            Err(e) => {
                ctx.sink.error("Загрузка истории", e);
                break;
            }
        }
    }
    flush(&mut batch, &mut prev_min);
    ctx.sh.syncing.lock().map(|mut s| s.remove(&chat)).ok();
    if complete {
        ctx.store.kv_set(&synced_key(chat), "1");
    }
    ctx.sink.send(Event::SyncProgress { chat, done, total, finished: true });
    ctx.sink.send(Event::Info(if complete {
        format!("История загружена: {done} сообщений")
    } else {
        format!("Загрузка истории остановлена ({done} сообщений сохранено)")
    }));
}

// ═══════════════════════════ стикеры, GIF, профиль ═══════════════════════════

/// Обёртка документа, чтобы пользоваться загрузчиком grammers.
fn wrap_doc(doc: &tl::types::Document) -> grammers_client::media::Document {
    grammers_client::media::Document::from_raw_media(tl::types::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(tl::enums::Document::Document(doc.clone())),
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    })
}

fn docs_of(list: Vec<tl::enums::Document>) -> Vec<tl::types::Document> {
    list.into_iter()
        .filter_map(|d| match d {
            tl::enums::Document::Document(d) => Some(d),
            _ => None,
        })
        .collect()
}

/// Стикеры (избранные, недавние, установленные наборы) и сохранённые GIF.
async fn load_picker(ctx: &Ctx) {
    let already = ctx.sh.picker_docs.lock().map(|d| !d.is_empty()).unwrap_or(false);
    if already {
        return;
    }
    let mut sections: Vec<(String, bool, Vec<tl::types::Document>)> = Vec::new();
    if let Ok(tl::enums::messages::FavedStickers::Stickers(f)) =
        ctx.client.invoke(&tl::functions::messages::GetFavedStickers { hash: 0 }).await
    {
        sections.push(("Избранные".into(), false, docs_of(f.stickers)));
    }
    if let Ok(tl::enums::messages::RecentStickers::Stickers(r)) = ctx
        .client
        .invoke(&tl::functions::messages::GetRecentStickers { attached: false, hash: 0 })
        .await
    {
        sections.push(("Недавние".into(), false, docs_of(r.stickers)));
    }
    if let Ok(tl::enums::messages::SavedGifs::Gifs(g)) =
        ctx.client.invoke(&tl::functions::messages::GetSavedGifs { hash: 0 }).await
    {
        sections.push(("GIF".into(), true, docs_of(g.gifs)));
    }
    if let Ok(tl::enums::messages::AllStickers::Stickers(all)) =
        ctx.client.invoke(&tl::functions::messages::GetAllStickers { hash: 0 }).await
    {
        for set in all.sets.into_iter().take(12) {
            let tl::enums::StickerSet::Set(set) = set;
            let req = tl::functions::messages::GetStickerSet {
                stickerset: tl::types::InputStickerSetId { id: set.id, access_hash: set.access_hash }
                    .into(),
                hash: 0,
            };
            if let Ok(tl::enums::messages::StickerSet::Set(full)) = ctx.client.invoke(&req).await {
                sections.push((set.title.clone(), false, docs_of(full.documents)));
            }
        }
    }

    // Без повторов: один стикер может быть и в избранных, и в наборе.
    let mut seen = HashSet::new();
    let mut docs = Vec::new();
    let mut out = Vec::new();
    for (title, gif, list) in sections {
        let mut idxs = Vec::new();
        for d in list {
            if seen.insert(d.id) {
                idxs.push(docs.len());
                docs.push(d);
            }
        }
        if !idxs.is_empty() {
            out.push((title, gif, idxs));
        }
    }
    if let Ok(mut d) = ctx.sh.picker_docs.lock() {
        *d = docs.clone();
    }
    ctx.sink.send(Event::PickerSections(out));

    // Превью — статичные картинки (есть и у анимированных стикеров).
    let sem = Arc::new(Semaphore::new(6));
    for (idx, doc) in docs.into_iter().enumerate() {
        let ctx = ctx.clone();
        let sem = sem.clone();
        tokio::spawn(async move {
            let Ok(_permit) = sem.acquire().await else { return };
            let path = config::media_dir().join(format!("thumb_{}", doc.id));
            if !path.exists() {
                let wrapped = wrap_doc(&doc);
                let thumbs = wrapped.thumbs();
                let pick = thumbs
                    .iter()
                    .filter(|t| t.to_raw_input_location().is_some())
                    .max_by_key(|t| t.size());
                let tmp = path.with_extension("part");
                let res = match pick {
                    Some(t) => ctx.client.download_media(t, &tmp).await,
                    // Статичный стикер без превью — скачиваем сам файл (он маленький).
                    None if doc.mime_type == "image/webp" => ctx.client.download_media(&wrapped, &tmp).await,
                    None => return,
                };
                if res.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return;
                }
                let _ = std::fs::rename(&tmp, &path);
            }
            if let Ok(Some(buf)) =
                tokio::task::spawn_blocking(move || decode_image(&path, 160, false)).await
            {
                ctx.sink.send(Event::PickerThumb { idx, buf });
            }
        });
    }
}

async fn send_doc(ctx: &Ctx, chat: i64, idx: usize, reply_to: Option<i32>) {
    let Some(doc) = ctx.sh.picker_docs.lock().ok().and_then(|d| d.get(idx).cloned()) else {
        return;
    };
    let peer = match ctx.peer_ref(chat).await {
        Ok(p) => p,
        Err(e) => return ctx.sink.error("Отправка", e),
    };
    let media = tl::types::InputMediaDocument {
        spoiler: false,
        id: tl::types::InputDocument {
            id: doc.id,
            access_hash: doc.access_hash,
            file_reference: doc.file_reference.clone(),
        }
        .into(),
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
        query: None,
    };
    let msg = InputMessage::new().media(media).reply_to(reply_to);
    match ctx.client.send_message(peer, msg).await {
        Ok(m) => apply_sent(ctx, chat, &m),
        Err(e) => ctx.sink.error("Не удалось отправить", e),
    }
    after_send(ctx, chat).await;
}

/// Телефон, @username, «о себе» и число участников — для панели профиля.
async fn load_profile(ctx: &Ctx, chat: i64) {
    let Ok(peer_ref) = ctx.peer_ref(chat).await else { return };
    let (mut phone, mut username, mut about, mut members) =
        (String::new(), String::new(), String::new(), String::new());
    if let Ok(peer) = ctx.client.resolve_peer(peer_ref).await {
        username = peer.username().map(|u| format!("@{u}")).unwrap_or_default();
        if let Peer::User(u) = &peer {
            phone = u.phone().map(|p| format!("+{p}")).unwrap_or_default();
        }
    }
    match peer_ref.id.kind() {
        PeerKind::User => {
            if let Ok(tl::enums::users::UserFull::Full(full)) = ctx
                .client
                .invoke(&tl::functions::users::GetFullUser { id: (&peer_ref).into() })
                .await
            {
                let tl::enums::UserFull::Full(f) = full.full_user;
                about = f.about.unwrap_or_default();
            }
        }
        PeerKind::Channel => {
            if let Ok(tl::enums::messages::ChatFull::Full(full)) = ctx
                .client
                .invoke(&tl::functions::channels::GetFullChannel { channel: (&peer_ref).into() })
                .await
                && let tl::enums::ChatFull::ChannelFull(f) = full.full_chat
            {
                about = f.about;
                if let Some(n) = f.participants_count {
                    members = format!("{n} участников");
                }
            }
        }
        PeerKind::Chat => {
            if let Ok(tl::enums::messages::ChatFull::Full(full)) = ctx
                .client
                .invoke(&tl::functions::messages::GetFullChat {
                    chat_id: peer_ref.id.bare_id_unchecked(),
                })
                .await
                && let tl::enums::ChatFull::Full(f) = full.full_chat
            {
                about = f.about;
                if let tl::enums::ChatParticipants::Participants(p) = f.participants {
                    members = format!("{} участников", p.participants.len());
                }
            }
        }
    }
    ctx.sink.send(Event::Profile { chat, phone, username, about, members });
}

async fn set_muted(ctx: &Ctx, chat: i64, muted: bool) {
    let Ok(peer) = ctx.peer_ref(chat).await else { return };
    let req = tl::functions::account::UpdateNotifySettings {
        peer: tl::types::InputNotifyPeer { peer: (&peer).into() }.into(),
        settings: tl::types::InputPeerNotifySettings {
            show_previews: None,
            silent: None,
            mute_until: Some(if muted { i32::MAX } else { 0 }),
            sound: None,
            stories_muted: None,
            stories_hide_sender: None,
            stories_sound: None,
        }
        .into(),
    };
    match ctx.client.invoke(&req).await {
        Ok(_) => ctx.update_chat(chat, |c| c.muted = muted),
        Err(e) => ctx.sink.error("Уведомления", e),
    }
}

// ═══════════════════════════ медиа ═══════════════════════════

/// Файл медиа ленты в кэше: фото и превью видео — JPEG, стикер — WebP,
/// анимированный стикер — TGS, голосовое — OGG, GIF и кружок — MP4.
pub fn media_cache_path(chat: i64, id: i32, kind: MediaKind) -> PathBuf {
    let ext = match kind {
        MediaKind::Sticker => "webp",
        MediaKind::AnimatedSticker => "tgs",
        MediaKind::VideoSticker => "webm",
        MediaKind::Voice => "ogg",
        // GIF — это MP4 без звука, кружок — MP4 со звуком; у видео в кэше
        // лежит только превью (JPEG).
        MediaKind::Gif | MediaKind::Round => "mp4",
        _ => "jpg",
    };
    config::media_dir().join(format!("{chat}_{id}.{ext}"))
}

pub fn avatar_path(chat: i64, photo_id: i64) -> PathBuf {
    config::avatar_dir().join(format!("{chat}_{photo_id}.jpg"))
}

/// Декодирует картинку и уменьшает до `max` пикселей по большей стороне.
pub fn decode_image(path: &Path, max: u32, square: bool) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    Some(fit_image(img, max, square))
}

/// Аватарка из байтов файла (квадрат 160 px — исходный размер маленькой аватарки Telegram).
pub fn decode_avatar(bytes: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    Some(fit_image(image::load_from_memory(bytes).ok()?, 160, true))
}

/// Вписать картинку в `max` px (для `square` — центральный квадрат) и отдать RGBA.
/// Уменьшение — `fast_image_resize` (SIMD): в разы быстрее `image::thumbnail`.
/// JPEG (RGB) уменьшается до перевода в RGBA — конвертируется уже маленькая картинка.
pub fn fit_image(img: image::DynamicImage, max: u32, square: bool) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (img.width(), img.height());
    let (cx, cy, cw, ch) = if square {
        let s = w.min(h);
        ((w - s) / 2, (h - s) / 2, s, s)
    } else {
        (0, 0, w, h)
    };
    let scale = (max as f64 / cw.max(ch).max(1) as f64).min(1.0);
    let dw = ((cw as f64 * scale).round() as u32).max(1);
    let dh = ((ch as f64 * scale).round() as u32).max(1);
    let rgba = if (dw, dh) == (w, h) {
        img.into_rgba8()
    } else {
        match img {
            image::DynamicImage::ImageRgb8(rgb) => {
                let small = resize_fast(&rgb, (cx, cy, cw, ch), dw, dh);
                image::DynamicImage::ImageRgb8(small).into_rgba8()
            }
            other => resize_fast(&other.into_rgba8(), (cx, cy, cw, ch), dw, dh),
        }
    };
    let (w, h) = rgba.dimensions();
    SharedPixelBuffer::clone_from_slice(rgba.as_raw(), w, h)
}

fn resize_fast<P>(
    src: &image::ImageBuffer<P, Vec<u8>>,
    (cx, cy, cw, ch): (u32, u32, u32, u32),
    dw: u32,
    dh: u32,
) -> image::ImageBuffer<P, Vec<u8>>
where
    P: image::Pixel<Subpixel = u8> + 'static,
    image::ImageBuffer<P, Vec<u8>>: fast_image_resize::IntoImageView + fast_image_resize::IntoImageViewMut,
{
    use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
    let mut dst = image::ImageBuffer::<P, Vec<u8>>::new(dw, dh);
    let opts = ResizeOptions::new()
        .crop(cx as f64, cy as f64, cw as f64, ch as f64)
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    if Resizer::new().resize(src, &mut dst, &opts).is_err() {
        // Запасной путь — обычное уменьшение.
        let part = image::imageops::crop_imm(src, cx, cy, cw, ch).to_image();
        dst = image::imageops::thumbnail(&part, dw, dh);
    }
    dst
}

async fn get_media(ctx: &Ctx, chat: i64, id: i32) -> anyhow::Result<Media> {
    let peer = ctx.peer_ref(chat).await?;
    let msg = ctx
        .client
        .get_messages_by_id(peer, &[id])
        .await?
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| anyhow::anyhow!("сообщение недоступно (возможно, удалено)"))?;
    msg.media().ok_or_else(|| anyhow::anyhow!("в сообщении нет файла"))
}

/// Какой размер фото качать для ленты: ~800 px («x») — быстро и чётко.
fn pick_photo_size(thumbs: &[PhotoSize]) -> Option<&PhotoSize> {
    let ok = |t: &&PhotoSize| t.to_raw_input_location().is_some();
    thumbs
        .iter()
        .filter(ok)
        .find(|t| t.photo_type() == "x")
        .or_else(|| thumbs.iter().filter(ok).max_by_key(|t| t.size()))
}

/// Stripped-превью (у голосовых — волна) и адрес файла для ленты: фото,
/// стикера, голосового, GIF или превью видео.
fn media_thumb_loc(media: &Media) -> (Vec<u8>, Vec<u8>) {
    match media {
        Media::Photo(p) => {
            let thumbs = p.thumbs();
            let thumb = thumbs
                .iter()
                .find_map(|t| match t {
                    PhotoSize::Stripped(s) => Some(s.bytes.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let loc = pick_photo_size(&thumbs).and_then(|t| t.to_raw_input_location());
            (thumb, pack_loc(p.dc_id(), loc))
        }
        Media::Sticker(s) => (
            Vec::new(),
            pack_loc(s.document.dc_id(), s.document.to_raw_input_location()),
        ),
        Media::Document(d) => {
            let (voice, _) = doc_attrs(d);
            if voice {
                return (voice_waveform(d), pack_loc(d.dc_id(), d.to_raw_input_location()));
            }
            let thumbs = d.thumbs();
            let stripped = thumbs
                .iter()
                .find_map(|t| match t {
                    PhotoSize::Stripped(s) => Some(s.bytes.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            // Кружок — сам MP4 (обычно 1–3 МБ): первый кадр — превью, клик играет сразу.
            let (_, round) = doc_attrs(d);
            let video = d.mime_type().is_some_and(|m| m.starts_with("video/")) && !d.is_animated() && !round;
            let loc = if video {
                // Видео: в ленте — превью-картинка (~320 px), сам файл качается по клику.
                pick_photo_size(&thumbs).and_then(|t| t.to_raw_input_location())
            } else {
                // GIF: сам MP4 (обычно сотни КБ) — он играет прямо в ленте.
                d.to_raw_input_location()
            };
            (stripped, pack_loc(d.dc_id(), loc))
        }
        _ => (Vec::new(), Vec::new()),
    }
}

/// Адрес самого большого размера фото (для просмотрщика).
fn full_photo_loc(p: &grammers_client::media::Photo) -> Vec<u8> {
    let thumbs = p.thumbs();
    let best = thumbs.iter().filter(|t| t.to_raw_input_location().is_some()).max_by_key(|t| t.size());
    pack_loc(p.dc_id(), best.and_then(|t| t.to_raw_input_location()))
}

/// Временный файл загрузки: своё имя у каждой — один файл могут качать
/// одновременно (превью кружка и «играть», фото под экран и под зум).
fn part_path(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    path.with_extension(format!("{}.part", NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Фото в полном размере для просмотрщика (в ленте — ~800 px).
pub fn full_photo_path(chat: i64, id: i32) -> PathBuf {
    config::media_dir().join(format!("{chat}_{id}_full.jpg"))
}

/// DC (4 байта LE) + TL-сериализованный `InputFileLocation`.
fn pack_loc(dc: Option<i32>, loc: Option<tl::enums::InputFileLocation>) -> Vec<u8> {
    use tl::Serializable;
    match (dc, loc) {
        (Some(dc), Some(loc)) => {
            let mut v = dc.to_le_bytes().to_vec();
            v.extend(loc.to_bytes());
            v
        }
        _ => Vec::new(),
    }
}

/// Файл по сохранённому адресу: качается сразу из нужного DC, без запроса самого сообщения.
struct StoredFile {
    dc: Option<i32>,
    loc: tl::enums::InputFileLocation,
}

impl StoredFile {
    fn unpack(b: &[u8]) -> Option<Self> {
        use tl::Deserializable;
        let dc = i32::from_le_bytes(b.get(..4)?.try_into().ok()?);
        let loc = tl::enums::InputFileLocation::from_bytes(b.get(4..)?).ok()?;
        Some(Self { dc: Some(dc), loc })
    }
}

impl Downloadable for StoredFile {
    fn to_raw_input_location(&self) -> Option<tl::enums::InputFileLocation> {
        Some(self.loc.clone())
    }
    fn dc_id(&self) -> Option<i32> {
        self.dc
    }
}

/// Взять из очереди самую свежую картинку и загрузить её.
async fn load_next_image(ctx: &Ctx) {
    let Ok(_permit) = ctx.sh.images.acquire().await else { return };
    let Some((chat, id, max)) = ctx.sh.image_queue.lock().ok().and_then(|mut q| q.pop()) else {
        return;
    };
    // Чат уже закрыт — не тратим сеть; при повторном открытии запрос придёт снова.
    if chat != ctx.sh.open_chat.load(Ordering::Relaxed) {
        return;
    }
    load_image(ctx, chat, id, max).await;
}

/// Скачать файл сообщения в кэш медиа, если его там ещё нет. Возвращает путь.
async fn fetch_to_cache(ctx: &Ctx, row: &MsgRow) -> Option<PathBuf> {
    let (chat, id) = (row.chat_id, row.id);
    let own_file = matches!(row.media_kind, MediaKind::Voice | MediaKind::Round);
    if own_file && !row.media_path.is_empty() && Path::new(&row.media_path).exists() {
        return Some(PathBuf::from(&row.media_path));
    }
    let cache = media_cache_path(chat, id, row.media_kind);
    if cache.exists() {
        return Some(cache);
    }
    let _span = crate::perf::Span::new("media.fetch", row.media_size as usize);
    let tmp = part_path(&cache);
    let finish = |tmp: &Path| {
        // Файл уже положила другая загрузка (его могут уже читать) — эта лишняя.
        if std::fs::rename(tmp, &cache).is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        cache.exists().then(|| cache.clone())
    };
    // 1. По адресу, сохранённому вместе с сообщением, — без лишнего запроса.
    if let Some(f) = StoredFile::unpack(&row.media_loc) {
        match ctx.client.download_media(&f, &tmp).await {
            Ok(()) => return finish(&tmp),
            Err(e) => log::info!("media {chat}/{id}: stored location failed ({e}), refetching"),
        }
    }
    // 2. Адреса нет или ссылка на файл устарела — берём сообщение заново.
    let media = match get_media(ctx, chat, id).await {
        Ok(m) => m,
        Err(e) => {
            log::warn!("media {chat}/{id}: {e}");
            return None;
        }
    };
    let (_, loc) = media_thumb_loc(&media);
    let f = StoredFile::unpack(&loc)?;
    ctx.store.set_media_loc(chat, id, &loc);
    if let Err(e) = ctx.client.download_media(&f, &tmp).await {
        log::warn!("download media {chat}/{id}: {e}");
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    finish(&tmp)
}

async fn load_image(ctx: &Ctx, chat: i64, id: i32, max: u32) {
    let Some(row) = ctx.store.get_message(chat, id) else { return };
    let Some(cache) = fetch_to_cache(ctx, &row).await else { return };
    if row.media_kind == MediaKind::Gif {
        // Размер показа: рамка 360×380 логических пикселей, как у фото в ленте.
        let scale = ctx.sh.sticker_px.load(Ordering::Relaxed) as f32 / crate::ui::STICKER;
        let (w, h) = ((360.0 * scale) as u32, (380.0 * scale) as u32);
        crate::video::decode_gif(chat, id, cache, w, h, ctx.sink.clone());
        return;
    }
    if row.media_kind == MediaKind::VideoSticker {
        let px = ctx.sh.sticker_px.load(Ordering::Relaxed);
        crate::video::render_sticker(chat, id, cache, px, ctx.sink.clone());
        return;
    }
    if row.media_kind == MediaKind::Round {
        let scale = ctx.sh.sticker_px.load(Ordering::Relaxed) as f32 / crate::ui::STICKER;
        let px = (crate::ui::ROUND * scale).round() as u32;
        crate::video::round_poster(chat, id, cache, px, ctx.sink.clone());
        return;
    }
    if row.media_kind == MediaKind::AnimatedSticker {
        let px = ctx.sh.sticker_px.load(Ordering::Relaxed);
        let frames = tokio::task::spawn_blocking(move || {
            crate::anim::render_tgs(&std::fs::read(&cache).ok()?, px)
        })
        .await;
        match frames {
            Ok(Some(frames)) => ctx.sink.send(Event::Anim { chat, id, frames: Arc::new(frames) }),
            _ => log::warn!("sticker {chat}/{id}: стикер не отрисовался"),
        }
        return;
    }
    let max = match row.media_kind {
        MediaKind::Sticker => 192,
        _ if max > 0 => max,
        _ => 640,
    };
    let path = cache.clone();
    if let Ok(Some(buf)) = tokio::task::spawn_blocking(move || decode_image(&path, max, false)).await {
        ctx.sink.send(Event::Image { chat, id, buf });
    }
}

/// Фото для просмотрщика: файл полного размера (качается один раз), декодируется
/// до `max` px по длинной стороне в фоне.
async fn load_full(ctx: &Ctx, chat: i64, id: i32, max: u32) {
    let Some(row) = ctx.store.get_message(chat, id) else { return };
    let path = match fetch_full(ctx, &row).await {
        Some(p) => p,
        // Полный размер недоступен — хотя бы файл ленты.
        None => match fetch_to_cache(ctx, &row).await {
            Some(p) => p,
            None => return,
        },
    };
    let limit = if max == 0 { 4096 } else { max };
    let decoded = tokio::task::spawn_blocking(move || {
        let _span = crate::perf::Span::new("viewer.decode", limit as usize);
        decode_image(&path, limit, false)
    })
    .await;
    if let Ok(Some(buf)) = decoded {
        ctx.sink.send(Event::ViewerImage { chat, id, buf, max });
    }
}

/// Скачать фото в полном размере. Адрес — сохранённый при разборе сообщения;
/// у старых сообщений его нет, а ссылка на файл со временем устаревает — тогда
/// берётся свежая копия сообщения. Маленькое фото (полный размер = размер
/// ленты) — это и есть файл ленты.
async fn fetch_full(ctx: &Ctx, row: &MsgRow) -> Option<PathBuf> {
    let (chat, id) = (row.chat_id, row.id);
    let path = full_photo_path(chat, id);
    if path.exists() {
        return Some(path);
    }
    if row.media_kind != MediaKind::Photo {
        return None;
    }
    let mut loc = row.full_loc.clone();
    for attempt in 0..2 {
        if loc.is_empty() || attempt == 1 {
            let Ok(Media::Photo(p)) = get_media(ctx, chat, id).await else { return None };
            loc = full_photo_loc(&p);
            ctx.store.set_full_loc(chat, id, &loc);
        }
        if loc == row.media_loc {
            return None;
        }
        let f = StoredFile::unpack(&loc)?;
        let _span = crate::perf::Span::new("viewer.fetch", 0);
        let tmp = part_path(&path);
        match ctx.client.download_media(&f, &tmp).await {
            Ok(()) => {
                if std::fs::rename(&tmp, &path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
                return path.exists().then_some(path);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                log::info!("full photo {chat}/{id}: {e}");
            }
        }
    }
    None
}

/// Поставить или снять свою реакцию. Ответ сервера — новые реакции сообщения
/// (`send_reactions` у grammers его выбрасывает, поэтому запрос — свой).
async fn react(ctx: &Ctx, chat: i64, id: i32, key: Option<String>) {
    let res = async {
        let peer = ctx.peer_ref(chat).await?;
        let reaction = key.as_deref().and_then(crate::reactions::reaction_of).into_iter().collect();
        let updates = ctx
            .client
            .invoke(&tl::functions::messages::SendReaction {
                big: false,
                add_to_recent: true,
                peer: peer.into(),
                msg_id: id,
                reaction: Some(reaction),
            })
            .await?;
        let list = match updates {
            tl::enums::Updates::Updates(u) => u.updates,
            tl::enums::Updates::Combined(u) => u.updates,
            tl::enums::Updates::UpdateShort(u) => vec![u.update],
            _ => Vec::new(),
        };
        for u in &list {
            if matches!(u, tl::enums::Update::MessageReactions(_)) {
                on_raw(ctx, u).await;
            }
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = res {
        ctx.sink.error("Реакция", e);
        // Вернуть ленте настоящие реакции вместо поставленной локально.
        if let Some(m) = ctx.store.get_message(chat, id) {
            ctx.sink.send(Event::Reactions { chat, id, blob: m.reactions });
        }
    }
}

/// Быстрые реакции: доступные аккаунту обычные эмодзи по порядку Telegram.
/// Список кэшируется в базе по `hash` — сервер шлёт его заново, только если он изменился.
async fn load_quick_reactions(ctx: &Ctx) {
    let cached = ctx.store.kv_get("quick_reactions").unwrap_or_default();
    let hash = ctx.store.kv_get("quick_reactions_hash").and_then(|h| h.parse().ok()).unwrap_or(0);
    let list: Vec<String> = match ctx.client.invoke(&tl::functions::messages::GetAvailableReactions { hash }).await {
        Ok(tl::enums::messages::AvailableReactions::Reactions(r)) => {
            let list: Vec<String> = r
                .reactions
                .into_iter()
                .filter_map(|a| {
                    let tl::enums::AvailableReaction::Reaction(a) = a;
                    (!a.inactive && !a.premium).then_some(a.reaction)
                })
                .collect();
            ctx.store.kv_set("quick_reactions", &list.join("\n"));
            ctx.store.kv_set("quick_reactions_hash", &r.hash.to_string());
            list
        }
        Ok(tl::enums::messages::AvailableReactions::NotModified) | Err(_) => {
            cached.split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect()
        }
    };
    if !list.is_empty() {
        ctx.sink.send(Event::QuickReactions(list));
    }
}

/// Видео для просмотрщика в кэше медиа.
pub fn video_file_path(chat: i64, id: i32) -> PathBuf {
    config::media_dir().join(format!("{chat}_{id}.mp4"))
}

/// Скачать видео для просмотрщика (один раз), сообщая о ходе.
async fn load_video(ctx: &Ctx, chat: i64, id: i32) {
    let path = video_file_path(chat, id);
    if !path.exists() {
        let res = async {
            let media = get_media(ctx, chat, id).await?;
            let Media::Document(d) = &media else { anyhow::bail!("в сообщении нет видео") };
            let size = d.size().unwrap_or(0) as u64;
            let _span = crate::perf::Span::new("video.fetch", size as usize);
            download_progress(ctx, d, size, &path, |done| {
                ctx.sink.send(Event::MediaProgress { chat, id, done, total: size })
            })
            .await
        }
        .await;
        if let Err(e) = res {
            log::warn!("video {chat}/{id}: {e}");
            ctx.sink.send(Event::VideoFile { chat, id, path: None });
            return;
        }
    }
    ctx.sink.send(Event::VideoFile { chat, id, path: Some(path) });
}

/// Скачать файл частями по 512 КБ, по 4 параллельно (как `download_media` у
/// grammers для больших файлов), сообщая о ходе раз в ~0,2 с.
async fn download_progress<D: Downloadable>(
    ctx: &Ctx,
    d: &D,
    size: u64,
    path: &Path,
    mut progress: impl FnMut(u64),
) -> anyhow::Result<()> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    const CHUNK: u64 = 512 * 1024;
    const PARALLEL: usize = 4;
    let tmp = part_path(path);
    let res = async {
        if size == 0 {
            // Размер не известен — одним потоком, без хода.
            return Ok(ctx.client.download_media(d, &tmp).await?);
        }
        let mut file = tokio::fs::File::create(&tmp).await?;
        let chunks = size.div_ceil(CHUNK);
        let mut set = tokio::task::JoinSet::new();
        let (mut next, mut done, mut last) = (0u64, 0u64, Instant::now());
        loop {
            while set.len() < PARALLEL && next < chunks {
                let mut it = ctx.client.iter_download(d).skip_chunks(next as i32);
                let i = next;
                set.spawn(async move { (i, it.next().await) });
                next += 1;
            }
            let Some(joined) = set.join_next().await else { break };
            let (i, chunk) = joined?;
            let data = chunk?.unwrap_or_default();
            file.seek(std::io::SeekFrom::Start(i * CHUNK)).await?;
            file.write_all(&data).await?;
            done += data.len() as u64;
            if last.elapsed() > Duration::from_millis(200) {
                progress(done);
                last = Instant::now();
            }
        }
        file.flush().await?;
        progress(done);
        anyhow::Ok(())
    }
    .await;
    match res {
        Ok(()) => {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            anyhow::ensure!(path.exists(), "файл не сохранился");
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

async fn load_voice(ctx: &Ctx, chat: i64, id: i32) {
    let path = match ctx.store.get_message(chat, id) {
        Some(row) => fetch_to_cache(ctx, &row).await,
        None => None,
    };
    ctx.sink.send(Event::VoiceFile { chat, id, path });
}

/// Отметить голосовое прослушанным (у отправителя пропадёт синяя точка).
async fn mark_listened(ctx: &Ctx, chat: i64, id: i32) {
    if ctx.settings().ghost.block_read() {
        return;
    }
    let Ok(peer) = ctx.peer_ref(chat).await else { return };
    let res = match peer.id.kind() {
        PeerKind::Channel => ctx
            .client
            .invoke(&tl::functions::channels::ReadMessageContents { channel: (&peer).into(), id: vec![id] })
            .await
            .map(drop),
        _ => ctx
            .client
            .invoke(&tl::functions::messages::ReadMessageContents { id: vec![id] })
            .await
            .map(drop),
    };
    if let Err(e) = res {
        log::info!("read contents {chat}/{id}: {e}");
    }
    ctx.after_action().await;
}

fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() { "file".into() } else { cleaned }
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    (1..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap()
}

async fn download(ctx: &Ctx, chat: i64, id: i32, open: bool) {
    let Some(row) = ctx.store.get_message(chat, id) else { return };
    if !row.media_path.is_empty() && Path::new(&row.media_path).exists() {
        ctx.sink.send(Event::DownloadDone { chat, id, path: row.media_path, open });
        return;
    }
    let media = match get_media(ctx, chat, id).await {
        Ok(m) => m,
        Err(e) => {
            ctx.sink.error("Скачивание", e);
            ctx.sink.send(Event::DownloadFailed { chat, id });
            return;
        }
    };
    let ext = match &media {
        Media::Photo(_) => ".jpg".to_string(),
        Media::Document(d) => d
            .name()
            .and_then(|n| Path::new(n).extension().map(|e| format!(".{}", e.to_string_lossy())))
            .or_else(|| {
                d.mime_type()
                    .and_then(|m| m.split('/').nth(1))
                    .map(|s| format!(".{}", s.split(';').next().unwrap_or(s)))
            })
            .unwrap_or_default(),
        Media::Sticker(_) => ".webp".into(),
        _ => String::new(),
    };
    let base = match row.media_kind {
        MediaKind::Document | MediaKind::Audio if !row.media_desc.is_empty() => {
            if Path::new(&row.media_desc).extension().is_some() {
                row.media_desc.clone()
            } else {
                format!("{}{ext}", row.media_desc)
            }
        }
        _ => format!("{}_{}_{}{ext}", kind_prefix(row.media_kind), chat.unsigned_abs(), id),
    };
    let path = unique_path(&config::downloads_dir(), &sanitize_file_name(&base));
    let tmp = path.with_extension("part");
    match ctx.client.download_media(&media, &tmp).await {
        Ok(()) => {
            let _ = std::fs::rename(&tmp, &path);
            let p = path.to_string_lossy().to_string();
            ctx.store.set_media_path(chat, id, &p);
            ctx.sink.send(Event::DownloadDone { chat, id, path: p, open });
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            ctx.sink.error("Скачивание", e);
            ctx.sink.send(Event::DownloadFailed { chat, id });
        }
    }
}

fn kind_prefix(k: MediaKind) -> &'static str {
    match k {
        MediaKind::Photo => "photo",
        MediaKind::Video => "video",
        MediaKind::Voice => "voice",
        MediaKind::Gif => "gif",
        MediaKind::Sticker => "sticker",
        _ => "file",
    }
}

// ═══════════════════════════ обновления ═══════════════════════════

async fn handle_update(ctx: &Ctx, update: Update) {
    match update {
        Update::NewMessage(m) => on_message(ctx, &m, true).await,
        Update::MessageEdited(m) => on_message(ctx, &m, false).await,
        Update::MessageDeleted(d) => {
            let chat = d.channel_id().map(|c| PeerId::channel_unchecked(c).bot_api_dialog_id_unchecked());
            on_deleted(ctx, chat, d.messages());
        }
        Update::Raw(raw) => on_raw(ctx, &raw.raw).await,
        _ => {}
    }
}

async fn on_message(ctx: &Ctx, m: &Message, is_new_update: bool) {
    let chat_id = m.peer_id().bot_api_dialog_id().unwrap_or(ctx.me());
    // Неизвестный чат (новый диалог) — добавляем в список.
    if ctx.chat(chat_id).is_none() {
        let row = match m.peer() {
            Some(p) => chat_from_peer(p),
            None => ChatRow {
                id: chat_id,
                name: ctx.name_of(chat_id).unwrap_or_else(|| "Новый чат".into()),
                pinned: -1,
                can_write: true,
                ..Default::default()
            },
        };
        if let Ok(mut map) = ctx.sh.chats.lock() {
            map.insert(chat_id, row.clone());
        }
        ctx.store.upsert_chats(std::slice::from_ref(&row));
        ctx.sink.send(Event::ChatUpdated(row));
    }

    let row = msg_to_row(ctx, m, chat_id);
    let s = ctx.settings();
    let Some(outcome) = ctx
        .store
        .upsert_messages(std::slice::from_ref(&row), s.save_edits)
        .into_iter()
        .next()
    else {
        return;
    };
    let is_new = is_new_update && outcome.is_new;
    let chat = ctx.chat(chat_id).unwrap_or_default();
    let open = ctx.sh.open_chat.load(Ordering::Relaxed) == chat_id;
    let active = ctx.sh.active.load(Ordering::Relaxed);

    ctx.update_chat(chat_id, |c| {
        if outcome.row.id >= c.top_id {
            c.top_id = outcome.row.id;
            c.last_date = outcome.row.date;
            c.last_text = preview_text(&outcome.row, c.kind);
            c.last_out = outcome.row.out;
        }
        if is_new && !outcome.row.out {
            c.unread += 1;
            if m.mentioned() {
                c.mentions += 1;
            }
        }
    });

    let notify = is_new && !outcome.row.out && !chat.muted && !outcome.row.service;
    ctx.sink.send(Event::MsgUpsert {
        row: outcome.row.clone(),
        is_new,
        notify,
    });

    // Открытый чат в активном окне читаем сразу — если это не запрещено призраком.
    if is_new && !outcome.row.out && open && active && !s.ghost.block_read() {
        ctx.mark_read(chat_id, false).await;
    }
}

fn on_deleted(ctx: &Ctx, chat: Option<i64>, ids: &[i32]) {
    let ids: Vec<i32> = {
        let Ok(mut mine) = ctx.sh.self_deleted.lock() else { return };
        ids.iter().copied().filter(|id| !mine.remove(id)).collect()
    };
    if ids.is_empty() {
        return;
    }
    let s = ctx.settings();
    let affected = if s.save_deleted {
        ctx.store.mark_deleted(chat, &ids, now_ts())
    } else {
        ctx.store.remove_messages(chat, &ids)
    };
    let mut by_chat: HashMap<i64, Vec<i32>> = HashMap::new();
    for (c, id) in affected {
        by_chat.entry(c).or_default().push(id);
    }
    let at = now_ts();
    for (c, ids) in by_chat {
        if s.save_deleted {
            ctx.sink.send(Event::MsgDeleted { chat: c, ids, at });
        } else {
            ctx.sink.send(Event::MsgRemoved { chat: c, ids });
        }
    }
}

fn typing_text(action: &tl::enums::SendMessageAction) -> Option<&'static str> {
    use tl::enums::SendMessageAction as A;
    Some(match action {
        A::SendMessageTypingAction => "печатает…",
        A::SendMessageRecordAudioAction => "записывает голосовое…",
        A::SendMessageRecordRoundAction => "записывает видео…",
        A::SendMessageUploadPhotoAction(_) => "отправляет фото…",
        A::SendMessageUploadVideoAction(_) => "отправляет видео…",
        A::SendMessageUploadDocumentAction(_) => "отправляет файл…",
        A::SendMessageChooseStickerAction => "выбирает стикер…",
        A::SendMessageCancelAction => return None,
        _ => "что-то делает…",
    })
}

pub fn status_text(status: &tl::enums::UserStatus) -> String {
    use tl::enums::UserStatus as S;
    match status {
        S::Online(_) => "в сети".into(),
        S::Offline(o) => format!("был(а) {}", crate::ui::fmt_last_seen(o.was_online as i64)),
        S::Recently(_) => "был(а) недавно".into(),
        S::LastWeek(_) => "был(а) на этой неделе".into(),
        S::LastMonth(_) => "был(а) в этом месяце".into(),
        S::Empty => "был(а) давно".into(),
    }
}

async fn on_raw(ctx: &Ctx, u: &tl::enums::Update) {
    use tl::enums::Update as U;
    match u {
        U::MessageReactions(r) => {
            let chat = PeerId::from(&r.peer).bot_api_dialog_id().unwrap_or(ctx.me());
            let old = ctx.store.get_message(chat, r.msg_id).map(|m| m.reactions).unwrap_or_default();
            let blob = crate::reactions::merge(&old, &r.reactions);
            ctx.store.set_reactions(chat, r.msg_id, &blob);
            ctx.sink.send(Event::Reactions { chat, id: r.msg_id, blob });
        }
        U::ReadHistoryInbox(r) => {
            let chat = PeerId::from(&r.peer).bot_api_dialog_id().unwrap_or(ctx.me());
            let (max, left) = (r.max_id, r.still_unread_count);
            ctx.update_chat(chat, |c| {
                c.read_inbox = max;
                c.unread = left;
            });
        }
        U::ReadChannelInbox(r) => {
            let chat = PeerId::channel_unchecked(r.channel_id).bot_api_dialog_id_unchecked();
            let (max, left) = (r.max_id, r.still_unread_count);
            ctx.update_chat(chat, |c| {
                c.read_inbox = max;
                c.unread = left;
            });
        }
        U::ReadHistoryOutbox(r) => {
            let chat = PeerId::from(&r.peer).bot_api_dialog_id().unwrap_or(ctx.me());
            let max = r.max_id;
            ctx.update_chat(chat, |c| c.read_outbox = c.read_outbox.max(max));
        }
        U::ReadChannelOutbox(r) => {
            let chat = PeerId::channel_unchecked(r.channel_id).bot_api_dialog_id_unchecked();
            let max = r.max_id;
            ctx.update_chat(chat, |c| c.read_outbox = c.read_outbox.max(max));
        }
        U::DialogUnreadMark(r) => {
            if let tl::enums::DialogPeer::Peer(p) = &r.peer {
                let chat = PeerId::from(&p.peer).bot_api_dialog_id().unwrap_or(ctx.me());
                let unread = r.unread;
                ctx.update_chat(chat, |c| c.unread_mark = unread);
            }
        }
        U::UserTyping(t) => {
            if let Some(text) = typing_text(&t.action) {
                let chat = PeerId::user_unchecked(t.user_id).bot_api_dialog_id_unchecked();
                ctx.sink.send(Event::Typing { chat, text: text.into() });
            }
        }
        U::ChatUserTyping(t) => {
            if let Some(text) = typing_text(&t.action) {
                let chat = PeerId::chat_unchecked(t.chat_id).bot_api_dialog_id_unchecked();
                let who = ctx
                    .name_of(PeerId::from(&t.from_id).bot_api_dialog_id_unchecked())
                    .unwrap_or_default();
                let first = who.split(' ').next().unwrap_or("").to_string();
                ctx.sink.send(Event::Typing { chat, text: format!("{first} {text}").trim().into() });
            }
        }
        U::ChannelUserTyping(t) => {
            if let Some(text) = typing_text(&t.action) {
                let chat = PeerId::channel_unchecked(t.channel_id).bot_api_dialog_id_unchecked();
                let who = ctx
                    .name_of(PeerId::from(&t.from_id).bot_api_dialog_id_unchecked())
                    .unwrap_or_default();
                let first = who.split(' ').next().unwrap_or("").to_string();
                ctx.sink.send(Event::Typing { chat, text: format!("{first} {text}").trim().into() });
            }
        }
        U::UserStatus(s) => {
            let chat = PeerId::user_unchecked(s.user_id).bot_api_dialog_id_unchecked();
            ctx.sink.send(Event::UserStatus { chat, text: status_text(&s.status) });
        }
        U::DialogFilter(_) | U::DialogFilters | U::DialogFilterOrder(_) => {
            tokio::spawn(load_folders(ctx.clone()));
        }
        U::PinnedDialogs(_) | U::DialogPinned(_) | U::FolderPeers(_) => {
            tokio::spawn(load_dialogs(ctx.clone()));
        }
        U::NotifySettings(n) => {
            if let tl::enums::NotifyPeer::Peer(p) = &n.peer {
                let chat = PeerId::from(&p.peer).bot_api_dialog_id().unwrap_or(ctx.me());
                let tl::enums::PeerNotifySettings::Settings(ns) = &n.notify_settings;
                let muted = ns.mute_until.is_some_and(|t| t as i64 > now_ts());
                ctx.update_chat(chat, |c| c.muted = muted);
            }
        }
        _ => {}
    }
}

/// Делает текст ошибок Telegram понятнее.
fn humanize_error(e: &str) -> String {
    if e.contains("PHONE_NUMBER_INVALID") {
        "неверный номер телефона".into()
    } else if e.contains("AUTH_RESTART") {
        "Telegram попросил начать вход заново — нажмите «Получить код» ещё раз".into()
    } else if e.contains("SRP_ID_INVALID") {
        "проверка пароля устарела, нажмите «Войти» ещё раз".into()
    } else if e.contains("PHONE_CODE_EXPIRED") {
        "код устарел, запросите новый".into()
    } else if e.contains("FLOOD_WAIT") {
        format!("слишком много запросов, подождите ({e})")
    } else if e.contains("API_ID_INVALID") || e.contains("API_ID_PUBLISHED_FLOOD") {
        "неверные api_id / api_hash".into()
    } else if e.contains("CHAT_WRITE_FORBIDDEN") {
        "нет прав писать в этот чат".into()
    } else if e.contains("MESSAGE_NOT_MODIFIED") {
        "текст не изменился".into()
    } else if e.contains("MESSAGE_EDIT_TIME_EXPIRED") {
        "время на редактирование истекло".into()
    } else {
        e.to_string()
    }
}

fn is_rpc_prefix(e: &InvocationError, prefix: &str) -> bool {
    matches!(e, InvocationError::Rpc(r) if r.name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    #[test]
    fn fit_image_sizes() {
        let rgb = |w, h| image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h));
        let size = |b: slint::SharedPixelBuffer<slint::Rgba8Pixel>| (b.width(), b.height());
        assert_eq!(size(super::fit_image(rgb(800, 600), 640, false)), (640, 480));
        assert_eq!(size(super::fit_image(rgb(300, 200), 160, true)), (160, 160));
        assert_eq!(size(super::fit_image(rgb(100, 50), 640, false)), (100, 50));
        let rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::new(512, 512));
        assert_eq!(size(super::fit_image(rgba, 192, false)), (192, 192));
    }

    /// Сколько стоит показ фото в ленте: декод JPEG 800×600 и уменьшение до 640.
    /// Запуск: `cargo test --release decode_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn decode_cost() {
        let img = image::RgbImage::from_fn(800, 600, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&img).unwrap();
        let n = 30;
        let t = Instant::now();
        let mut decoded = Vec::new();
        for _ in 0..n {
            decoded.push(image::load_from_memory(&jpeg).unwrap());
        }
        let decode = t.elapsed() / n;
        let t = Instant::now();
        for d in &decoded {
            let _ = d.thumbnail(640, 640).to_rgba8();
        }
        let resize = t.elapsed() / n;
        let t = Instant::now();
        for d in decoded {
            let _ = super::fit_image(d, 640, false);
        }
        let fast = t.elapsed() / n;
        println!(
            "800x600 JPEG ({} KB): decode {decode:?}, image::thumbnail {resize:?}, fit_image (SIMD) {fast:?}",
            jpeg.len() / 1024
        );
    }
}
