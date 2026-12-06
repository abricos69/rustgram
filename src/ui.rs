//! Связка Slint-интерфейса с Telegram-воркером: модели, обработчики,
//! применение событий. Всё здесь выполняется в потоке интерфейса.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use slint::{Color, ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::config::{self, Settings};
use crate::store::{ChatKind, ChatRow, MediaKind, MsgRow, Store};
use crate::tg::{self, AuthState, Cmd, Event, EventSink, Folder, HistoryMode, TgHandle};
use crate::emoji::{self, EmojiLoader};
use crate::{
    AlbumCell, App, AppWindow, ChatItem, ReactionChip, TextBlock, TextPiece, EmojiCell, EmojiRow, FolderItem, MessageItem, PickCell, PickRow,
    RichLine, SearchItem, Seg, Tray, VersionItem,
};

// ═══════════════════════════ время ═══════════════════════════

const MONTHS: [&str; 12] = [
    "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября",
    "октября", "ноября", "декабря",
];
const WEEKDAYS: [&str; 7] = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];

fn tz() -> &'static jiff::tz::TimeZone {
    static TZ: OnceLock<jiff::tz::TimeZone> = OnceLock::new();
    TZ.get_or_init(jiff::tz::TimeZone::system)
}

#[derive(Clone, Copy, PartialEq)]
struct Dt {
    y: i32,
    m: i32,
    d: i32,
    hh: i32,
    mm: i32,
}

impl Dt {
    /// Номер дня (для сравнения дат и подсчёта разницы).
    fn day_number(&self) -> i64 {
        // Алгоритм days-from-civil (Howard Hinnant).
        let y = if self.m <= 2 { self.y - 1 } else { self.y } as i64;
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let m = self.m as i64;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + self.d as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    }
    fn weekday(&self) -> usize {
        // 1970-01-01 — четверг.
        ((self.day_number() + 3).rem_euclid(7)) as usize
    }
}

fn dt(ts: i64) -> Dt {
    let z = jiff::Timestamp::from_second(ts)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(tz().clone());
    Dt {
        y: z.year() as i32,
        m: z.month() as i32,
        d: z.day() as i32,
        hh: z.hour() as i32,
        mm: z.minute() as i32,
    }
}

fn now_dt() -> Dt {
    dt(crate::store::now_ts())
}

pub fn fmt_time(ts: i64) -> String {
    let t = dt(ts);
    format!("{:02}:{:02}", t.hh, t.mm)
}

fn fmt_day(ts: i64) -> String {
    let t = dt(ts);
    let now = now_dt();
    match now.day_number() - t.day_number() {
        0 => "Сегодня".into(),
        1 => "Вчера".into(),
        _ if t.y == now.y => format!("{} {}", t.d, MONTHS[(t.m - 1) as usize]),
        _ => format!("{} {} {}", t.d, MONTHS[(t.m - 1) as usize], t.y),
    }
}

fn fmt_chat_time(ts: i64) -> String {
    if ts == 0 {
        return String::new();
    }
    let t = dt(ts);
    let now = now_dt();
    match now.day_number() - t.day_number() {
        0 => format!("{:02}:{:02}", t.hh, t.mm),
        1..=6 => WEEKDAYS[t.weekday()].into(),
        _ => format!("{:02}.{:02}.{:02}", t.d, t.m, t.y % 100),
    }
}

pub fn fmt_last_seen(ts: i64) -> String {
    let t = dt(ts);
    let now = now_dt();
    match now.day_number() - t.day_number() {
        0 => format!("сегодня в {:02}:{:02}", t.hh, t.mm),
        1 => format!("вчера в {:02}:{:02}", t.hh, t.mm),
        _ => format!("{:02}.{:02}.{:02} в {:02}:{:02}", t.d, t.m, t.y % 100, t.hh, t.mm),
    }
}

fn fmt_full(ts: i64) -> String {
    let t = dt(ts);
    format!("{:02}.{:02}.{} {:02}:{:02}", t.d, t.m, t.y, t.hh, t.mm)
}

fn fmt_short(ts: i64) -> String {
    let t = dt(ts);
    if now_dt().day_number() == t.day_number() {
        format!("в {:02}:{:02}", t.hh, t.mm)
    } else {
        format!("{:02}.{:02} {:02}:{:02}", t.d, t.m, t.hh, t.mm)
    }
}

// ═══════════════════════════ мелкие помощники ═══════════════════════════

const PALETTE: [(u8, u8, u8); 7] = [
    (0xe1, 0x70, 0x76),
    (0xf2, 0x9b, 0x5a),
    (0xa6, 0x95, 0xe7),
    (0x7b, 0xc8, 0x62),
    (0x5c, 0xbf, 0xc4),
    (0x65, 0xaa, 0xdd),
    (0xee, 0x7a, 0xae),
];

fn color_for(id: i64) -> Color {
    let (r, g, b) = PALETTE[(id.unsigned_abs() % 7) as usize];
    Color::from_rgb_u8(r, g, b)
}

fn name_color_for(id: i64) -> Color {
    let (r, g, b) = PALETTE[(id.unsigned_abs() % 7) as usize];
    // Чуть светлее для подписи в пузыре.
    Color::from_rgb_u8(r.saturating_add(20), g.saturating_add(20), b.saturating_add(20))
}

fn initials(name: &str) -> String {
    let mut out = String::new();
    for w in name.split_whitespace().take(2) {
        if let Some(c) = w.chars().find(|c| c.is_alphanumeric()) {
            out.extend(c.to_uppercase());
        }
    }
    if out.is_empty() {
        name.chars().take(1).collect()
    } else {
        out
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn one_line(s: &str, max: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > max {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    } else {
        s
    }
}

fn open_path(path: &str) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

/// Примерная ширина строки Roboto 15px (для ширины «пузыря» с эмодзи).
/// Немного завышена: лишний запас лучше раннего переноса.
fn text_width(s: &str) -> f32 {
    s.chars()
        .map(|c| match c {
            ' ' => 4.0,
            'i' | 'l' | 'j' | '.' | ',' | '!' | '|' | ':' | ';' | 'I' | 'ї' | 'і' => 4.2,
            c if c == char::from(39) => 4.2,
            'm' | 'w' | 'M' | 'W' | 'ш' | 'щ' | 'ж' | 'ы' | 'ю' | 'Ш' | 'Щ' | 'Ж' | 'Ю' | 'Ы' => 12.0,
            c if c.is_ascii_digit() => 8.6,
            c if c.is_uppercase() => 10.2,
            c if c.is_ascii() => 7.6,
            _ => 8.4,
        })
        .sum()
}

/// Размер картинки в ленте с сохранением пропорций.
fn fit_size(w: i32, h: i32, kind: MediaKind) -> (f32, f32) {
    if kind == MediaKind::Round {
        return (ROUND, ROUND);
    }
    let sticker = kind.is_sticker();
    let (max_w, max_h) = if sticker { (STICKER, STICKER) } else { (360.0, 380.0) };
    let (w, h) = if w <= 0 || h <= 0 { (max_w, max_w * 0.75) } else { (w as f32, h as f32) };
    let scale = (max_w / w).min(max_h / h).min(if sticker { 1.0 } else { 2.0 });
    let (fw, fh) = (w * scale, h * scale);
    (fw.max(80.0), fh.max(60.0))
}

/// Столбиков в волне голосового (3 px + 2 px промежуток).
const VOICE_BARS: usize = crate::audio::WAVE_BARS as usize;

/// Длительность голосового, с: из сообщения, а у старых записей — из подписи «Голосовое 0:12».
fn voice_secs(m: &MsgRow) -> u32 {
    if m.media_w > 0 {
        return m.media_w as u32;
    }
    let t = m.media_desc.rsplit(' ').next().unwrap_or("");
    let mut it = t.split(':').map(|x| x.parse::<u32>().unwrap_or(0));
    match (it.next(), it.next()) {
        (Some(mm), Some(ss)) => mm * 60 + ss,
        _ => 0,
    }
}

/// Быстрые реакции, пока список аккаунта не пришёл (порядок — как у Telegram).
const QUICK_DEFAULT: [&str; 12] = ["👍", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🎉", "🙏", "👌"];
/// Сколько реакций в панели (два ряда по шесть).
const QUICK_COUNT: usize = 12;
/// «Сообщение», которое ждёт картинки эмодзи панели быстрых реакций.
const QUICK_KEY: (i64, i32) = (0, -1);

/// Ширина ряда реакций без переносов (для ширины «пузыря»).
fn reactions_width(chips: &[ReactionChip]) -> f32 {
    chips.iter().map(|c| 18.0 + 18.0 + 5.0 + text_width(&c.count) + 6.0).sum::<f32>()
}

/// Текст показывается блоками: есть форматирование или эмодзи-картинки.
fn needs_blocks(m: &MsgRow) -> bool {
    use unicode_segmentation::UnicodeSegmentation;
    !m.text.is_empty()
        && (!m.entities.is_empty() || (m.text.len() <= 2000 && m.text.graphemes(true).any(emoji::is_emoji)))
}

/// Длительность видео, с: из подписи «Видео 0:15» (у видео `media_w` — ширина кадра).
fn voice_secs_video(m: &MsgRow) -> u32 {
    let mut it = video_dur(m).split(':').map(|x| x.parse::<u32>().unwrap_or(0));
    match (it.next(), it.next()) {
        (Some(mm), Some(ss)) => mm * 60 + ss,
        _ => 0,
    }
}

fn fmt_dur(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn speed_label(t: f32) -> &'static str {
    if t > 1.75 {
        "2x"
    } else if t > 1.25 {
        "1.5x"
    } else {
        "1x"
    }
}

fn media_preview(m: &MsgRow) -> String {
    if !m.text.is_empty() {
        return one_line(&m.text, 90);
    }
    tg::preview_text(m, ChatKind::User)
}

// ═══════════════════════════ модель ленты ═══════════════════════════

/// Модель ленты: в отличие от `VecModel` умеет вставлять пачку строк в начало
/// одним уведомлением — подгрузка старых сообщений не перестраивает ленту.
#[derive(Default)]
struct FeedModel {
    items: RefCell<Vec<MessageItem>>,
    notify: slint::ModelNotify,
}

impl Model for FeedModel {
    type Data = MessageItem;

    fn row_count(&self) -> usize {
        self.items.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<MessageItem> {
        self.items.borrow().get(row).cloned()
    }

    fn set_row_data(&self, row: usize, data: MessageItem) {
        if let Some(slot) = self.items.borrow_mut().get_mut(row) {
            *slot = data;
        } else {
            return;
        }
        self.notify.row_changed(row);
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        &self.notify
    }
}

impl FeedModel {
    fn set_vec(&self, items: Vec<MessageItem>) {
        *self.items.borrow_mut() = items;
        self.notify.reset();
    }

    fn push(&self, item: MessageItem) {
        let row = {
            let mut v = self.items.borrow_mut();
            v.push(item);
            v.len() - 1
        };
        self.notify.row_added(row, 1);
    }

    fn remove(&self, row: usize) {
        if row < self.row_count() {
            self.items.borrow_mut().remove(row);
            self.notify.row_removed(row, 1);
        }
    }

    /// Вставить строки в начало (старые сообщения).
    fn prepend(&self, items: Vec<MessageItem>) {
        let n = items.len();
        if n == 0 {
            return;
        }
        {
            let mut v = self.items.borrow_mut();
            v.splice(0..0, items);
        }
        self.notify.row_added(0, n);
    }
}

// ═══════════════════════════ анимации ═══════════════════════════

/// Размер стикера в ленте, логические пиксели.
pub const STICKER: f32 = 180.0;
/// Диаметр кружка в ленте (логические пиксели).
pub const ROUND: f32 = 240.0;
/// Просмотрщик: поля вокруг снимка (стрелки по бокам, панель сверху, подпись снизу) —
/// те же, что в `PhotoViewer` (panels.slint).
const VIEWER_SIDE: f32 = 68.0;
const VIEWER_TOP: f32 = 64.0;
const VIEWER_BOTTOM: f32 = 24.0;
const VIEWER_BOTTOM_CAPTION: f32 = 72.0;

/// Просмотрщик медиа открытого чата: фото и видео, листание ←/→, зум.
#[derive(Default)]
struct Viewer {
    chat: i64,
    id: i32,
    /// Соседи текущего (предыдущий, следующий) — их снимки декодируются заранее.
    near: (Option<i32>, Option<i32>),
    /// Декодированные снимки (текущий и соседи): картинка и запрошенный размер, px.
    cache: HashMap<i32, (Image, u32)>,
    /// Запрошенные декодирования: (сообщение, размер).
    pending: HashSet<(i32, u32)>,
    /// Видео скачивается, чтобы начаться с доли `at`: (сообщение, at).
    waiting: Option<(i32, f32)>,
    /// Для замера: сколько снимков показано и сколько из них сразу чётко.
    shows: u32,
    sharp: u32,
}

/// Альбом: ширина (как у фото в ленте), минимальная ширина ячейки, промежуток.
const ALBUM_W: f32 = 360.0;
const ALBUM_MIN: f32 = 100.0;
const ALBUM_GAP: f32 = 2.0;

/// Может быть ячейкой альбома: фото или видео с `grouped_id`.
fn albumable(m: &MsgRow) -> bool {
    m.grouped_id != 0 && matches!(m.media_kind, MediaKind::Photo | MediaKind::Video)
}

/// Ячейки альбома по размерам снимков.
fn album_layout(members: &[&MsgRow]) -> Vec<crate::album::Rect> {
    let sizes: Vec<(f32, f32)> = members.iter().map(|m| (m.media_w as f32, m.media_h as f32)).collect();
    crate::album::layout(&sizes, ALBUM_W, ALBUM_MIN, ALBUM_GAP)
}

/// Длительность видео из подписи «Видео 0:15».
fn video_dur(m: &MsgRow) -> &str {
    m.media_desc.rsplit(' ').next().filter(|t| t.contains(':')).unwrap_or("")
}
/// Сколько памяти могут занимать сжатые кадры анимаций (всех чатов).
const ANIM_BUDGET: usize = 64 << 20;

/// Кадры анимаций (стикеры, видеостикеры, GIF). Живут вне состояния `Ui`:
/// их читает Slint прямо во время отрисовки (`anim-frame`), а в этот момент
/// состояние `Ui` может быть занято.
///
/// Кэш общий для всех чатов: при возврате в чат стикеры не рендерятся заново
/// (видеостикер — это ~0,2 с процессора). При переполнении первыми уходят
/// кадры других чатов, затем самые старые.
#[derive(Default)]
struct AnimStore {
    /// Открытый чат: кадры ищутся по (чат, сообщение).
    chat: i64,
    map: HashMap<(i64, i32), Arc<crate::anim::Frames>>,
    order: Vec<(i64, i32)>,
    bytes: usize,
}

thread_local! {
    static ANIMS: RefCell<AnimStore> = RefCell::new(AnimStore::default());
    /// Замеры: сколько раз и как долго Slint запрашивал кадры.
    static ANIM_CALLS: Cell<(u32, Duration)> = const { Cell::new((0, Duration::ZERO)) };
}

/// Сменился открытый чат (кадры остаются в кэше).
fn anims_open(chat: i64) {
    ANIMS.with(|a| a.borrow_mut().chat = chat);
}

fn anims_insert(chat: i64, id: i32, frames: Arc<crate::anim::Frames>) {
    ANIMS.with(|a| {
        let mut a = a.borrow_mut();
        let key = (chat, id);
        a.bytes += frames.bytes;
        if let Some(old) = a.map.insert(key, frames) {
            a.bytes -= old.bytes;
            a.order.retain(|k| *k != key);
        }
        a.order.push(key);
        while a.bytes > ANIM_BUDGET && a.order.len() > 1 {
            let open = a.chat;
            let pos = a.order.iter().position(|k| k.0 != open).unwrap_or(0);
            let victim = a.order.remove(pos);
            if let Some(f) = a.map.remove(&victim) {
                a.bytes -= f.bytes;
            }
        }
    });
}

/// Число кадров и длительность кадра анимации сообщения открытого чата.
fn anim_info(id: i32) -> Option<(i32, i32)> {
    ANIMS.with(|a| {
        let a = a.borrow();
        a.map.get(&(a.chat, id)).map(|f| (f.len() as i32, f.frame_ms()))
    })
}

// ═══════════════════════════ кэш картинок ═══════════════════════════

/// Сколько памяти (RGBA) могут занимать картинки ленты.
const IMAGE_BUDGET: usize = 160 << 20;
/// И аватарки (160×160 RGBA ≈ 100 КБ, то есть около 300 штук).
const AVATAR_BUDGET: usize = 32 << 20;

struct CachedImage {
    img: Image,
    bytes: usize,
    used: Cell<u64>,
}

/// Картинки с лимитом по памяти: при переполнении вытесняются давно
/// не показанные (картинки ленты — в первую очередь из других чатов).
struct ImageCache<K> {
    map: HashMap<K, CachedImage>,
    bytes: usize,
    budget: usize,
    tick: Cell<u64>,
}

impl<K: std::hash::Hash + Eq + Copy> ImageCache<K> {
    fn new(budget: usize) -> Self {
        Self { map: HashMap::new(), bytes: 0, budget, tick: Cell::new(0) }
    }

    fn touch(&self) -> u64 {
        let t = self.tick.get() + 1;
        self.tick.set(t);
        t
    }

    fn get(&self, key: &K) -> Option<Image> {
        let e = self.map.get(key)?;
        e.used.set(self.touch());
        Some(e.img.clone())
    }

    fn contains(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    /// Положить картинку; `keep` отмечает ключи, которые лучше не вытеснять.
    /// Возвращает вытесненные ключи.
    fn insert(&mut self, key: K, img: Image, bytes: usize, keep: impl Fn(&K) -> bool) -> Vec<K> {
        let used = Cell::new(self.touch());
        if let Some(old) = self.map.insert(key, CachedImage { img, bytes, used }) {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        let mut evicted = Vec::new();
        while self.bytes > self.budget {
            let victim = self
                .map
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(k, e)| (keep(k), e.used.get()))
                .map(|(k, _)| *k);
            let Some(v) = victim else { break };
            if let Some(e) = self.map.remove(&v) {
                self.bytes -= e.bytes;
            }
            evicted.push(v);
        }
        evicted
    }
}

// ═══════════════════════════ состояние UI ═══════════════════════════

struct Ui {
    window: AppWindow,
    tray: Option<Tray>,
    tg: TgHandle,
    store: Arc<Store>,
    settings: Settings,
    rx: std::sync::mpsc::Receiver<Event>,
    scheduled: Arc<AtomicBool>,

    me_id: i64,
    chats: HashMap<i64, ChatRow>,
    folders: Vec<Folder>,
    folder: i32,
    filter: String,
    chat_model: Rc<VecModel<ChatItem>>,
    chat_order: Vec<i64>,
    folder_model: Rc<VecModel<FolderItem>>,
    chats_dirty: bool,
    avatars: ImageCache<i64>,
    avatar_requested: HashSet<i64>,
    avatar_loader: crate::loader::AvatarLoader,
    /// Канал событий (для фоновой работы самого интерфейса, например в демо).
    sink: EventSink,
    /// Последний сообщённый воркеру размер стикеров, px.
    sent_sticker_px: u32,
    /// Отложенная перерисовка фона после изменения размера окна.
    bg_timer: slint::Timer,
    typing: HashMap<i64, (String, Instant)>,
    statuses: HashMap<i64, String>,
    drafts: HashMap<i64, String>,

    open: Option<i64>,
    msgs: Vec<MsgRow>,
    msg_model: Rc<FeedModel>,
    shown: Vec<i32>,
    images: ImageCache<(i64, i32)>,
    /// Плеер голосовых (поток `audio` создаётся при первом проигрывании).
    player: Option<crate::audio::Player>,
    /// Плеер кружков (видео по часам звука из `player`).
    video_player: Option<crate::player::VideoPlayer>,
    /// Для замера альбомов: картинок в кэше до открытия чата (число, байты).
    bench_images: (usize, usize),
    /// Голосовое в плеере (чат, сообщение) и идёт ли звук.
    voice: Option<(i64, i32)>,
    voice_playing: bool,
    /// Голосовое ждёт скачивания, чтобы заиграть с доли `f32`.
    voice_pending: Option<(i64, i32, f32)>,
    voice_tempo: f32,
    /// Уже отмеченные прослушанными в этом запуске.
    listened: HashSet<(i64, i32)>,
    /// Сообщения, где открыли спойлеры.
    revealed: HashSet<(i64, i32)>,
    /// Быстрые реакции (эмодзи по порядку Telegram) и запрошен ли их список.
    quick_reactions: Vec<String>,
    quick_requested: bool,
    /// Размытые превью фото открытого чата (декодируются из байтов самого сообщения).
    thumbs: RefCell<HashMap<i32, Image>>,
    image_requested: HashSet<(i64, i32)>,
    downloading: HashSet<(i64, i32)>,
    highlight: Option<(i32, Instant)>,
    /// Лента показывает не самые свежие сообщения (после перехода к сообщению).
    detached: bool,
    /// Запрос старых сообщений уже отправлен (защита от дублей).
    older_pending: bool,
    /// Демо-режим: история подгружается из локальной базы, без сети.
    demo: bool,
    /// Прогресс скачивания всей истории: чат → (загружено, всего).
    sync: HashMap<i64, (usize, usize)>,

    reply_to: Option<i32>,
    editing: Option<i32>,
    forward_ids: Vec<i32>,
    forward_from: i64,
    forward_model: Rc<VecModel<ChatItem>>,
    search_model: Rc<VecModel<SearchItem>>,
    local_search: Vec<MsgRow>,
    last_typing: Instant,
    last_notify: HashMap<i64, Instant>,

    visible: bool,
    minimized: bool,
    /// Панель стикеров/GIF: строки-модели и положение каждого документа.
    sticker_cells: Vec<Rc<VecModel<PickCell>>>,
    gif_cells: Vec<Rc<VecModel<PickCell>>>,
    pick_pos: HashMap<usize, (bool, usize, usize)>,
    picker_requested: bool,
    /// Сообщение, открытое в просмотрщике фото.
    /// Открытый просмотрщик медиа.
    viewer: Option<Viewer>,
    /// Эмодзи-картинки в стиле Telegram.
    emoji: EmojiLoader,
    emoji_imgs: HashMap<(String, u32), Image>,
    /// Какие сообщения ждут картинку эмодзи (перерисовать после загрузки).
    emoji_wait: RefCell<HashMap<(String, u32), HashSet<(i64, i32)>>>,
    emoji_cells: Vec<Rc<VecModel<EmojiCell>>>,
    emoji_pos: HashMap<String, Vec<(usize, usize)>>,
    _tick: slint::Timer,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => {
            log::warn!("UI state is busy (re-entrant call)");
            None
        }
    })
}

/// Разобрать все накопившиеся события от воркера (вызывается в цикле событий Slint).
fn drain_events() {
    with_ui(|ui| {
        ui.scheduled.store(false, Ordering::Release);
        let mut n = 0;
        while let Ok(ev) = ui.rx.try_recv() {
            ui.apply(ev);
            n += 1;
            // Не подвешиваем интерфейс на огромных пачках — доразберём следующим проходом.
            if n >= 2000 {
                if !ui.scheduled.swap(true, Ordering::AcqRel) {
                    let _ = slint::invoke_from_event_loop(drain_events);
                }
                break;
            }
        }
        ui.flush();
    });
}

/// Параметры демо-режима.
pub struct DemoOpts {
    /// Какую панель открыть сразу (для скриншотов).
    pub panel: String,
    /// Большая база для замеров: 2 000 чатов, чат на 100 000 сообщений.
    pub big: bool,
    /// Прогнать сценарий замеров и выйти.
    pub bench: bool,
}

/// Связь с воркером Telegram. Воркер запускается до создания окна, чтобы
/// подключение к серверу шло параллельно с инициализацией интерфейса.
pub struct WorkerLink {
    tg: TgHandle,
    rx: std::sync::mpsc::Receiver<Event>,
    scheduled: Arc<AtomicBool>,
    sink: EventSink,
}

pub fn start_worker(store: Arc<Store>, settings: &Settings, demo: bool) -> WorkerLink {
    let (tx, rx) = std::sync::mpsc::channel();
    let scheduled = Arc::new(AtomicBool::new(false));
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        let _ = slint::invoke_from_event_loop(drain_events);
    });
    let sink = EventSink::new(tx, scheduled.clone(), wake);
    let tg = if demo { TgHandle::dummy() } else { tg::spawn(store, settings.clone(), sink.clone()) };
    WorkerLink { tg, rx, scheduled, sink }
}

pub fn setup(
    window: &AppWindow,
    store: Arc<Store>,
    settings: Settings,
    demo: Option<DemoOpts>,
    link: WorkerLink,
) -> anyhow::Result<()> {
    let _span = crate::perf::Span::new("ui.setup", 0);
    let app = window.global::<App>();

    let chat_model = Rc::new(VecModel::<ChatItem>::default());
    let folder_model = Rc::new(VecModel::<FolderItem>::default());
    let msg_model = Rc::new(FeedModel::default());
    let forward_model = Rc::new(VecModel::<ChatItem>::default());
    let search_model = Rc::new(VecModel::<SearchItem>::default());
    app.set_chats(ModelRc::from(chat_model.clone()));
    app.set_folders(ModelRc::from(folder_model.clone()));
    app.set_messages(ModelRc::from(msg_model.clone()));
    app.set_forward_chats(ModelRc::from(forward_model.clone()));
    app.set_search_results(ModelRc::from(search_model.clone()));
    app.set_data_path(ss(format!("Папка данных: {}", config::data_dir().display())));
    app.set_screen(ss(if settings.has_api() { "connecting" } else { "api" }));

    // Канал событий воркер → UI.
    crate::perf::mark("models ready");
    // Трей (если система его поддерживает).
    let tray = match Tray::new() {
        Ok(t) => {
            t.set_ghost(settings.ghost.enabled);
            t.on_show_window(|| {
                with_ui(|u| u.show_window());
            });
            t.on_toggle_ghost(|| {
                with_ui(|u| u.toggle_ghost());
            });
            t.on_read_all(|| {
                with_ui(|u| u.tg.send(Cmd::ReadAll));
            });
            t.on_quit(|| {
                with_ui(|u| u.tg.send(Cmd::SetActive(false)));
                // Даём воркеру отправить «не в сети».
                std::thread::sleep(Duration::from_millis(300));
                let _ = slint::quit_event_loop();
            });
            Some(t)
        }
        Err(e) => {
            log::warn!("tray unavailable: {e}");
            None
        }
    };
    let has_tray = tray.is_some();
    crate::perf::mark("tray ready");

    // Закрытие окна: прячем в трей (если он есть), иначе выходим.
    window.window().on_close_requested(move || {
        if has_tray {
            with_ui(|u| u.hide_to_tray());
            slint::CloseRequestResponse::HideWindow
        } else {
            with_ui(|u| u.tg.send(Cmd::SetActive(false)));
            std::thread::sleep(Duration::from_millis(300));
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        }
    });

    register_callbacks(&app);

    let tick = slint::Timer::default();
    tick.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
        with_ui(|u| u.tick());
    });

    let ui = Ui {
        window: window.clone_strong(),
        tray,
        tg: link.tg,
        store,
        settings,
        rx: link.rx,
        scheduled: link.scheduled,
        me_id: 0,
        chats: HashMap::new(),
        folders: Vec::new(),
        folder: 0,
        filter: String::new(),
        chat_model,
        chat_order: Vec::new(),
        folder_model,
        chats_dirty: false,
        avatars: ImageCache::new(AVATAR_BUDGET),
        avatar_requested: HashSet::new(),
        avatar_loader: crate::loader::AvatarLoader::new(link.sink.clone()),
        sink: link.sink.clone(),
        sent_sticker_px: 0,
        bg_timer: slint::Timer::default(),
        typing: HashMap::new(),
        statuses: HashMap::new(),
        drafts: HashMap::new(),
        open: None,
        msgs: Vec::new(),
        msg_model,
        shown: Vec::new(),
        images: ImageCache::new(IMAGE_BUDGET),
        player: None,
        video_player: None,
        bench_images: (0, 0),
        voice: None,
        voice_playing: false,
        voice_pending: None,
        voice_tempo: 1.0,
        listened: HashSet::new(),
        revealed: HashSet::new(),
        quick_reactions: Vec::new(),
        quick_requested: false,
        thumbs: RefCell::new(HashMap::new()),
        image_requested: HashSet::new(),
        downloading: HashSet::new(),
        highlight: None,
        detached: false,
        older_pending: false,
        demo: false,
        sync: HashMap::new(),
        reply_to: None,
        editing: None,
        forward_ids: Vec::new(),
        forward_from: 0,
        forward_model,
        search_model,
        local_search: Vec::new(),
        last_typing: Instant::now() - Duration::from_secs(60),
        last_notify: HashMap::new(),
        visible: true,
        minimized: false,
        sticker_cells: Vec::new(),
        gif_cells: Vec::new(),
        pick_pos: HashMap::new(),
        picker_requested: false,
        viewer: None,
        emoji: EmojiLoader::new(Arc::new(|e, size, buf| {
            let _ = slint::invoke_from_event_loop(move || {
                with_ui(|u| u.on_emoji(e, size, buf));
            });
        })),
        emoji_imgs: HashMap::new(),
        emoji_wait: RefCell::new(HashMap::new()),
        emoji_cells: Vec::new(),
        emoji_pos: HashMap::new(),
        _tick: tick,
    };
    ui.push_settings();
    ui.update_stats();
    UI.with(|cell| *cell.borrow_mut() = Some(ui));
    if let Some(opts) = demo {
        with_ui(|u| u.start_demo(&opts));
        if opts.bench {
            run_bench();
        }
    }
    // События, пришедшие от воркера до создания интерфейса, ждут в канале.
    let _ = slint::invoke_from_event_loop(drain_events);
    with_ui(|u| u.schedule_background());
    Ok(())
}

/// Сценарий замеров (`--bench`): подгрузка старых сообщений, повторное открытие чата,
/// поиск. Итог пишется в журнал, после чего программа завершается.
fn run_bench() {
    use crate::{demo, perf};
    let step = Rc::new(std::cell::Cell::new(0u32));
    let phase = Rc::new(std::cell::Cell::new((0.0f64, Instant::now())));
    let started = Rc::new(std::cell::Cell::new(false));
    let ui_cpu = Rc::new(std::cell::Cell::new(0.0f64));
    let timer = Rc::new(slint::Timer::default());
    let keep = timer.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
        let n = step.get();
        step.set(n + 1);
        match n {
            // Даём окну показаться и отрисовать первый кадр.
            0..=5 => {}
            // 20 страниц по 100 старых сообщений (как при прокрутке вверх).
            6..=25 => {
                with_ui(|u| u.load_older());
            }
            // Прокрутка ленты из 2 000 сообщений: к началу и обратно вниз.
            26..=45 => {
                with_ui(|u| {
                    if n % 2 == 0 {
                        u.scroll_to(0, 1);
                    } else {
                        u.scroll_bottom();
                    }
                });
            }
            // Переоткрываем чат: сначала другой, потом снова большой.
            46..=55 => {
                with_ui(|u| {
                    let chat = if n % 2 == 0 { demo::BIG } else { demo::SAVED };
                    u.demo_open(chat);
                });
            }
            56..=60 => {
                with_ui(|u| {
                    u.app().set_search_all(true);
                    u.search(if n % 2 == 0 { "сообщение".into() } else { "релиз завтра".into() });
                });
            }
            // Простой: большой чат без анимаций, 4,5 с — базовая нагрузка.
            // RUSTGRAM_BENCH_TICK=1 — тикер анимаций идёт, но перерисовывать нечего.
            61 => {
                with_ui(|u| {
                    u.app().set_search_open(false);
                    u.demo_open(demo::BIG);
                    if let Ok(size) = std::env::var("RUSTGRAM_BENCH_SIZE")
                        && let Some((w, h)) = size.split_once('x')
                    {
                        let (w, h) = (w.parse().unwrap_or(1260.0), h.parse().unwrap_or(820.0));
                        u.window.window().set_size(slint::LogicalSize::new(w, h));
                    }
                    if std::env::var_os("RUSTGRAM_BENCH_TICK").is_some() {
                        u.app().set_anim_active(true);
                    }
                });
                phase.set((perf::cpu_ms(), Instant::now()));
            }
            91 => {
                let (cpu, t) = phase.get();
                log::info!(
                    target: "rustgram::perf",
                    "idle (no animations): CPU {:.0} ms over {:.1} s ({:.1}% of one core), RSS {:.0} MB",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::rss_mb()
                );
                with_ui(|u| u.demo_open(demo::STICKERS));
            }
            // Замер проигрывания начинается, когда все видимые стикеры отрисованы
            // (разовый рендер — отдельно, в anim.render / webm.render).
            92..=110 if !started.get() => {
                let pending = with_ui(|u| u.anims_pending()).unwrap_or(0);
                if pending == 0 || n == 110 {
                    started.set(true);
                    ANIM_CALLS.with(|c| c.set((0, Duration::ZERO)));
                    phase.set((perf::cpu_ms(), Instant::now()));
                }
            }
            // Чат со стикерами: кадры рендерятся один раз, дальше только проигрываются.
            121 => {
                let (cpu, t) = phase.get();
                let (calls, spent) = ANIM_CALLS.with(|c| c.get());
                log::info!(
                    target: "rustgram::perf",
                    "animated stickers playing: CPU {:.0} ms over {:.1} s ({:.1}% of one core), RSS {:.0} MB;                      anim-frame x{calls} = {:.1} ms",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::rss_mb(),
                    perf::ms(spent)
                );
                // Голосовое без звука: декодирование Opus идёт как обычно.
                with_ui(|u| {
                    u.demo_open(demo::VOICES);
                    u.player().send(crate::audio::Cmd::Volume(0.0));
                    u.voice_start(demo::VOICES, 2, 0.0);
                });
            }
            // Замер — после открытия звукового устройства (разовые ~20 мс на потоке audio).
            124 => phase.set((perf::cpu_ms(), Instant::now())),
            141 | 161 => {
                let (cpu, t) = phase.get();
                let (tempo, at) =
                    with_ui(|u| (u.voice_tempo, u.app().get_voice_time().to_string())).unwrap_or_default();
                log::info!(
                    target: "rustgram::perf",
                    "voice playing at {tempo}x (position {at}): CPU {:.0} ms over {:.1} s ({:.1}% of one core), RSS {:.0} MB",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::rss_mb()
                );
                with_ui(|u| {
                    if n == 141 {
                        u.voice_speed_next();
                    } else {
                        u.voice_stop();
                        u.demo_open(demo::VIDEOS);
                    }
                });
                phase.set((perf::cpu_ms(), Instant::now()));
            }
            // GIF: кадры декодируются один раз (gif.decode в итоге), дальше — из кэша.
            167 => phase.set((perf::cpu_ms(), Instant::now())),
            187 => {
                let (cpu, t) = phase.get();
                let (gifs, kb) = ANIMS.with(|a| {
                    let a = a.borrow();
                    (a.map.len(), a.bytes / 1024)
                });
                log::info!(
                    target: "rustgram::perf",
                    "GIFs playing ({gifs} in cache, {kb} KB): CPU {:.0} ms over {:.1} s ({:.1}% of one core), RSS {:.0} MB",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::rss_mb()
                );
                // Кружок без звука на 1x: звук, видео потоком и перерисовка круга.
                with_ui(|u| {
                    u.demo_open(demo::ROUNDS);
                    while u.voice_tempo > 1.01 {
                        u.voice_speed_next();
                    }
                    u.player().send(crate::audio::Cmd::Volume(0.0));
                    u.voice_start(demo::ROUNDS, 2, 0.0);
                });
            }
            // Замер — после разового старта (звук целиком, открытие файла и устройства).
            190 => {
                phase.set((perf::cpu_ms(), Instant::now()));
                ui_cpu.set(perf::thread_cpu_ms());
            }
            210 => {
                let (cpu, t) = phase.get();
                let at = with_ui(|u| u.app().get_voice_time().to_string()).unwrap_or_default();
                log::info!(
                    target: "rustgram::perf",
                    "round video playing at 1x (position {at}): CPU {:.0} ms over {:.1} s ({:.1}% of one core; UI thread {:.0} ms), RSS {:.0} MB",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::thread_cpu_ms() - ui_cpu.get(),
                    perf::rss_mb()
                );
                with_ui(|u| {
                    u.voice_stop();
                    // Альбомы: строки собираются из ячеек, картинки — под размер ячеек.
                    let before = (u.images.map.len(), u.images.bytes);
                    u.demo_open(demo::ALBUMS);
                    u.bench_images = before;
                });
            }
            226 => {
                let line = with_ui(|u| {
                    let (n, bytes) = u.bench_images;
                    let rows = u.shown.len();
                    let cells: usize = u.msgs.iter().filter(|m| albumable(m)).count();
                    format!(
                        "albums chat: {rows} feed rows for {} messages ({cells} album cells), {} images decoded = {:.1} MB",
                        u.msgs.len(),
                        u.images.map.len().saturating_sub(n),
                        u.images.bytes.saturating_sub(bytes) as f64 / 1048576.0
                    )
                })
                .unwrap_or_default();
                log::info!(target: "rustgram::perf", "{line}");
                // Просмотрщик: первый снимок альбома, дальше листаем вправо.
                with_ui(|u| u.open_viewer(11));
            }
            // Листание раз в 0,45 с: соседний снимок должен быть уже готов.
            229..=256 if n % 3 == 1 => {
                with_ui(|u| u.viewer_step(1));
            }
            258 => {
                let line = with_ui(|u| {
                    let v = u.viewer.as_ref()?;
                    let bytes: usize = v.cache.values().map(|(img, _)| (img.size().width * img.size().height * 4) as usize).sum();
                    Some(format!(
                        "viewer: {} steps, {} shown sharp at once (pre-decoded), cache {} images = {:.1} MB",
                        v.shows.saturating_sub(1),
                        v.sharp,
                        v.cache.len(),
                        bytes as f64 / 1048576.0
                    ))
                })
                .flatten()
                .unwrap_or_default();
                log::info!(target: "rustgram::perf", "{line}");
                // Видео в просмотрщике без звука: звук по ходу, кадры по его часам.
                with_ui(|u| {
                    u.viewer_close();
                    u.demo_open(demo::VIDEOS);
                    u.player().send(crate::audio::Cmd::Volume(0.0));
                    u.open_viewer(4);
                    u.viewer_play();
                });
            }
            // Замер — после разового старта (файл, декодеры, устройство).
            262 => {
                phase.set((perf::cpu_ms(), Instant::now()));
                ui_cpu.set(perf::thread_cpu_ms());
            }
            282 => {
                let (cpu, t) = phase.get();
                let at = with_ui(|u| u.app().get_voice_time().to_string()).unwrap_or_default();
                log::info!(
                    target: "rustgram::perf",
                    "viewer video playing (640x360 with sound, position {at}): CPU {:.0} ms over {:.1} s ({:.1}% of one core; UI thread {:.0} ms), RSS {:.0} MB",
                    perf::cpu_ms() - cpu,
                    t.elapsed().as_secs_f64(),
                    (perf::cpu_ms() - cpu) / (t.elapsed().as_secs_f64() * 10.0),
                    perf::thread_cpu_ms() - ui_cpu.get(),
                    perf::rss_mb()
                );
                with_ui(|u| u.viewer_close());
            }
            // Форматирование: строки ленты из блоков StyledText.
            284 => {
                let line = with_ui(|u| {
                    let t = Instant::now();
                    u.demo_open(demo::FORMAT);
                    format!(
                        "formatting chat: {} rows with styles, quotes, code and spoilers built in {:.2} ms",
                        u.shown.len(),
                        perf::ms(t.elapsed())
                    )
                })
                .unwrap_or_default();
                log::info!(target: "rustgram::perf", "{line}");
            }
            61..=284 => {}
            _ => {
                let (avatars, avatar_mb) =
                    with_ui(|u| (u.avatars.map.len(), u.avatars.bytes as f64 / 1048576.0)).unwrap_or_default();
                log::info!(
                    target: "rustgram::perf",
                    "BENCH SUMMARY (RSS {:.0} MB, CPU {:.0} ms, avatars decoded {} = {:.1} MB):{}",
                    perf::rss_mb(),
                    perf::cpu_ms(),
                    avatars,
                    avatar_mb,
                    perf::summary()
                );
                keep.stop();
                let _ = slint::quit_event_loop();
            }
        }
    });
}

pub fn shutdown() {
    with_ui(|u| u.tg.send(Cmd::SetActive(false)));
    std::thread::sleep(Duration::from_millis(200));
}

fn register_callbacks(app: &App<'_>) {
    macro_rules! cb {
        ($on:ident, |$ui:ident $(, $arg:ident)*| $body:expr) => {
            app.$on(move |$($arg),*| {
                with_ui(|$ui| { $body; });
            });
        };
    }

    // ── вход
    cb!(on_submit_api, |u, id, hash| u.submit_api(&id, &hash));
    cb!(on_submit_phone, |u, phone| {
        u.app().set_busy(true);
        u.app().set_phone_shown(phone.clone());
        u.tg.send(Cmd::RequestCode(phone.to_string()))
    });
    cb!(on_submit_code, |u, code| {
        u.app().set_busy(true);
        u.tg.send(Cmd::SubmitCode(code.to_string()))
    });
    cb!(on_submit_password, |u, pw| {
        u.app().set_busy(true);
        u.tg.send(Cmd::SubmitPassword(pw.to_string()))
    });
    cb!(on_back_to_phone, |u| u.app().set_screen(ss("phone")));
    app.on_open_link(|url| open_path(&url));

    // ── список чатов
    cb!(on_select_folder, |u, id| {
        u.folder = id;
        u.app().set_current_folder(id);
        u.chats_dirty = true;
        u.flush()
    });
    cb!(on_filter_chats, |u, q| {
        u.filter = q.to_lowercase();
        u.chats_dirty = true;
        u.flush()
    });
    cb!(on_open_chat, |u, id| {
        if id == "archive" {
            u.folder = 1;
            u.app().set_current_folder(1);
            u.chats_dirty = true;
            u.flush();
        } else if let Ok(id) = id.parse() {
            u.open_chat(id, None)
        }
    });
    cb!(on_chat_mark_read, |u, id| {
        if let Ok(id) = id.parse() {
            u.tg.send(Cmd::MarkRead(id))
        }
    });
    cb!(on_read_all, |u| u.tg.send(Cmd::ReadAll));
    cb!(on_toggle_ghost, |u| u.toggle_ghost());
    cb!(on_settings_changed, |u| u.settings_changed());
    cb!(on_logout, |u| u.logout());
    cb!(on_show_deleted_log, |u| u.show_deleted_log());
    cb!(on_clear_deleted_log, |u| {
        u.store.clear_deleted_log();
        u.show_deleted_log();
        u.update_stats();
        if let Some(chat) = u.open {
            u.msgs.retain(|m| m.deleted_at == 0);
            u.rebuild_messages(None);
            let _ = chat;
        }
    });
    cb!(on_refresh, |u| u.tg.send(Cmd::RefreshDialogs));

    // ── лента
    cb!(on_load_older, |u| u.load_older());
    cb!(on_sync_history, |u| {
        if let Some(chat) = u.open {
            if u.sync.remove(&chat).is_none() {
                u.sync.insert(chat, (0, 0));
            }
            u.refresh_sync_status();
            u.tg.send(Cmd::SyncHistory(chat))
        }
    });
    cb!(on_send, |u, text| u.send(text.to_string()));
    cb!(on_attach, |u| u.attach());
    cb!(on_typing, |u| u.typing());
    cb!(on_cancel_compose, |u| u.cancel_compose());
    cb!(on_mark_read, |u| {
        if let Some(c) = u.open {
            u.tg.send(Cmd::MarkRead(c))
        }
    });
    cb!(on_scroll_to_latest, |u| u.scroll_to_latest());
    cb!(on_reply, |u, id| u.start_reply(id));
    cb!(on_edit, |u, id| u.start_edit(id));
    cb!(on_delete, |u, id, revoke| u.delete(id, revoke));
    cb!(on_copy_text, |u, id| u.copy_text(id));
    cb!(on_forward, |u, id| u.start_forward(id));
    cb!(on_forward_to, |u, id| {
        if let Ok(to) = id.parse() {
            u.tg.send(Cmd::Forward {
                from: u.forward_from,
                ids: std::mem::take(&mut u.forward_ids),
                to,
            })
        }
    });
    cb!(on_filter_forward, |u, q| u.fill_forward(&q.to_lowercase()));
    cb!(on_download, |u, id| u.download(id, false));
    cb!(on_open_file, |u, id| u.open_file(id));
    cb!(on_load_image, |u, id| {
        if let Some(chat) = u.open {
            u.image_requested.insert((chat, id));
            let max = u.album_cell_px(id).unwrap_or(0);
            u.tg.send(Cmd::LoadImage { chat, id, max })
        }
    });
    cb!(on_request_image, |u, id| u.request_image(id));
    cb!(on_voice_toggle, |u, id| u.voice_toggle(id));
    cb!(on_voice_seek, |u, id, frac| u.voice_seek(id, frac));
    cb!(on_voice_speed_next, |u| u.voice_speed_next());
    cb!(on_window_resized, |u| {
        u.schedule_background();
        // Окно стало больше — снимку в просмотрщике нужна чёткость под новый размер.
        let zoom = u.app().get_viewer_zoom();
        u.viewer_zoomed(zoom);
    });
    // Кадр анимации: вызывается Slint во время отрисовки, состояние Ui не трогает.
    app.on_anim_frame(|id, frame| {
        let t = crate::perf::enabled().then(Instant::now);
        let img = ANIMS
            .with(|a| {
                let a = a.borrow();
                a.map.get(&(a.chat, id)).and_then(|f| f.image(frame.max(0) as usize))
            })
            .unwrap_or_default();
        if let Some(t) = t {
            ANIM_CALLS.with(|c| {
                let (n, d) = c.get();
                c.set((n + 1, d + t.elapsed()));
            });
        }
        img
    });
    cb!(on_request_avatar, |u, id| {
        if let Ok(id) = id.parse() {
            u.request_avatar(id)
        }
    });
    cb!(on_show_versions, |u, id| u.show_versions(id));
    cb!(on_goto_message, |u, id| u.goto_message(id));

    // ── поиск
    cb!(on_search, |u, q| u.search(q.to_string()));
    cb!(on_search_open_result, |u, chat, id| {
        if let Ok(chat) = chat.parse() {
            u.open_chat(chat, Some(id))
        }
    });

    cb!(on_open_picker, |u| u.toggle_picker());
    cb!(on_insert_emoji, |u, e| u.insert_emoji(e.to_string()));
    cb!(on_send_pick, |u, idx| {
        if let Some(chat) = u.open {
            let reply_to = u.reply_to.take();
            u.app().set_reply_id(0);
            u.tg.send(Cmd::SendDoc { chat, idx: idx as usize, reply_to })
        }
    });
    cb!(on_open_profile, |u| u.open_profile());
    cb!(on_toggle_mute, |u| {
        if let Some(chat) = u.open {
            let muted = !u.app().get_profile_muted();
            u.app().set_profile_muted(muted);
            u.tg.send(Cmd::SetMuted { chat, muted })
        }
    });
    cb!(on_viewer_download, |u| {
        if let Some(id) = u.viewer.as_ref().map(|v| v.id) {
            u.download(id, false)
        }
    });
    cb!(on_viewer_forward, |u| {
        if let Some(id) = u.viewer.as_ref().map(|v| v.id) {
            u.viewer_close();
            u.start_forward(id)
        }
    });
    cb!(on_viewer_external, |u| u.viewer_external());
    cb!(on_viewer_step, |u, d| u.viewer_step(d));
    cb!(on_viewer_zoomed, |u, z| u.viewer_zoomed(z));
    cb!(on_viewer_close, |u| u.viewer_close());
    cb!(on_viewer_play, |u| u.viewer_play());
    cb!(on_viewer_seek, |u, frac| u.viewer_seek(frac));
    cb!(on_text_link, |u, url| u.text_link(&url));
    cb!(on_reveal_spoiler, |u, id| u.reveal_spoiler(id));
    cb!(on_react, |u, id, key| u.react(id, key.to_string()));
    cb!(on_window_minimized, |u, m| {
        u.minimized = m;
        u.tg.send(Cmd::SetActive(u.visible && !m));
        u.update_anim_active();
    });
}

impl Ui {
    fn start_demo(&mut self, opts: &DemoOpts) {
        use crate::demo;
        self.demo = true;
        let first = if opts.big { demo::BIG } else { demo::ALICE };
        let chats = if opts.big { demo::seed_big(&self.store) } else { demo::seed(&self.store) };
        self.apply(Event::Me {
            id: demo::SAVED,
            name: "Демо Пользователь".into(),
            phone: "+7 900 000-00-00".into(),
            username: "@demo".into(),
        });
        self.apply(Event::Auth(AuthState::Ready));
        self.apply(Event::Chats(chats));
        self.apply(Event::Folders(vec![
            Folder {
                id: 2,
                title: "Личное".into(),
                contacts: true,
                non_contacts: true,
                ..Default::default()
            },
            Folder {
                id: 3,
                title: "Работа".into(),
                groups: true,
                ..Default::default()
            },
        ]));
        self.apply(Event::UserStatus { chat: demo::ALICE, text: "в сети".into() });
        self.flush();
        self.demo_open(first);
        self.update_stats();
        match opts.panel.as_str() {
            "settings" => self.app().set_settings_open(true),
            "versions" => self.show_versions(95),
            "deleted" => self.show_deleted_log(),
            "readall" => self.app().set_confirm_read_all(true),
            "picker" => self.toggle_picker(),
            "stickers" => self.demo_open(demo::STICKERS),
            "voices" => self.demo_open(demo::VOICES),
            "videos" => self.demo_open(demo::VIDEOS),
            "rounds" => self.demo_open(demo::ROUNDS),
            "albums" => self.demo_open(demo::ALBUMS),
            "formatting" => self.demo_open(demo::FORMAT),
            // Реакции: в «пузыре», вне его (альбом) и открытая панель быстрых реакций.
            "reactions" => {
                self.app().set_demo_quick_for(2);
                self.demo_open(demo::FORMAT);
            }
            // То же с открытым спойлером.
            "formatting-open" => {
                self.demo_open(demo::FORMAT);
                self.reveal_spoiler(4);
            }
            // Просмотрщик: снимок альбома (листание, подпись) и он же с зумом.
            "viewer" => {
                self.demo_open(demo::ALBUMS);
                self.open_viewer(11);
            }
            // Видео в просмотрщике играет (без звука) — кадр и полоса управления.
            "viewer-video" => {
                self.demo_open(demo::VIDEOS);
                self.player().send(crate::audio::Cmd::Volume(0.0));
                self.open_viewer(4);
                self.viewer_play();
            }
            "viewer-zoom" => {
                self.demo_open(demo::ALBUMS);
                self.open_viewer(14);
                self.app().set_viewer_zoom(2.5);
                self.viewer_zoomed(2.5);
            }
            // Начало чата с альбомами: альбомы из 2 и 3 снимков.
            "albums-top" => {
                self.demo_open(demo::ALBUMS);
                self.scroll_to(0, 1);
                self.app().set_at_bottom(false);
            }
            // Кружок играет (без звука) — для снимка: кадр видео и кольцо прогресса.
            "round-playing" => {
                self.demo_open(demo::ROUNDS);
                self.player().send(crate::audio::Cmd::Volume(0.0));
                self.voice_start(demo::ROUNDS, 2, 0.0);
            }
            // Голосовое играет (без звука) на 1.5x — для снимка состояния плеера.
            "voice-playing" => {
                self.demo_open(demo::VOICES);
                self.player().send(crate::audio::Cmd::Volume(0.0));
                self.voice_speed_next();
                self.voice_start(demo::VOICES, 3, 0.3);
            }
            "profile" => self.open_profile(),
            "search" => {
                self.app().set_search_open(true);
                self.app().set_search_all(true);
                self.search("сообщение".into());
            }
            _ => {}
        }
    }

    /// Открыть чат в демо-режиме: история берётся из локальной базы, без воркера.
    fn demo_open(&mut self, chat: i64) {
        let _span = crate::perf::Span::new("chat.open", 0);
        self.open_chat(chat, None);
        let msgs = self.store.load_latest(chat, 50);
        self.apply(Event::History { chat, msgs, mode: HistoryMode::Replace, at_start: false });
    }

    fn app(&self) -> App<'_> {
        self.window.global::<App>()
    }

    fn toast(&self, text: impl AsRef<str>, error: bool) {
        let app = self.app();
        app.set_toast(ss(text));
        app.set_toast_error(error);
        app.set_toast_serial(app.get_toast_serial() + 1);
    }

    // ───────────── настройки ─────────────

    fn push_settings(&self) {
        let app = self.app();
        let s = &self.settings;
        app.set_ghost(s.ghost.enabled);
        app.set_ghost_no_read(s.ghost.no_read);
        app.set_ghost_no_online(s.ghost.no_online);
        app.set_ghost_no_typing(s.ghost.no_typing);
        app.set_ghost_read_on_send(s.ghost.read_on_send);
        app.set_save_deleted(s.save_deleted);
        app.set_save_edits(s.save_edits);
        app.set_show_deleted(s.show_deleted);
        app.set_auto_photos(s.auto_photos);
        app.set_autoplay_gifs(s.autoplay_gifs);
        app.set_gpu(s.gpu);
        if let Some(t) = &self.tray {
            t.set_ghost(s.ghost.enabled);
        }
    }

    fn settings_changed(&mut self) {
        let old_show_deleted = self.settings.show_deleted;
        let app = self.window.global::<App>();
        let s = &mut self.settings;
        s.ghost.enabled = app.get_ghost();
        s.ghost.no_read = app.get_ghost_no_read();
        s.ghost.no_online = app.get_ghost_no_online();
        s.ghost.no_typing = app.get_ghost_no_typing();
        s.ghost.read_on_send = app.get_ghost_read_on_send();
        s.save_deleted = app.get_save_deleted();
        s.save_edits = app.get_save_edits();
        s.show_deleted = app.get_show_deleted();
        s.auto_photos = app.get_auto_photos();
        s.autoplay_gifs = app.get_autoplay_gifs();
        s.gpu = app.get_gpu();
        self.settings.save();
        self.tg.send(Cmd::SettingsChanged(self.settings.clone()));
        if let Some(t) = &self.tray {
            t.set_ghost(self.settings.ghost.enabled);
        }
        if old_show_deleted != self.settings.show_deleted {
            self.rebuild_messages(None);
        }
        self.refresh_header();
    }

    fn toggle_ghost(&mut self) {
        self.settings.ghost.enabled = !self.settings.ghost.enabled;
        self.settings.save();
        self.push_settings();
        self.tg.send(Cmd::SettingsChanged(self.settings.clone()));
        self.toast(
            if self.settings.ghost.enabled {
                "👻 Режим призрака включён: вас не видно в сети, прочтения не отправляются"
            } else {
                "Режим призрака выключен"
            },
            false,
        );
        self.refresh_header();
    }

    fn update_stats(&self) {
        let (total, deleted, edits) = self.store.stats();
        self.app().set_stats(ss(format!(
            "В локальной базе: {total} сообщений, из них удалённых: {deleted}, сохранённых правок: {edits}."
        )));
    }

    fn submit_api(&mut self, id: &str, hash: &str) {
        let Ok(api_id) = id.trim().parse::<i32>() else {
            self.toast("api_id должен быть числом", true);
            return;
        };
        let hash = hash.trim();
        if hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            self.toast("api_hash — это 32 символа (0-9, a-f)", true);
            return;
        }
        self.settings.api_id = api_id;
        self.settings.api_hash = hash.to_string();
        self.settings.save();
        self.app().set_screen(ss("connecting"));
        self.tg.send(Cmd::Connect);
    }

    fn logout(&mut self) {
        self.close_chat();
        self.chats.clear();
        self.avatars = ImageCache::new(AVATAR_BUDGET);
        self.avatar_requested.clear();
        self.chats_dirty = true;
        self.app().set_screen(ss("connecting"));
        self.tg.send(Cmd::Logout);
    }

    // ───────────── окно / трей ─────────────

    fn show_window(&mut self) {
        let _ = self.window.show();
        self.window.window().set_minimized(false);
        self.visible = true;
        self.minimized = false;
        self.tg.send(Cmd::SetActive(true));
        self.update_anim_active();
    }

    fn hide_to_tray(&mut self) {
        self.visible = false;
        self.tg.send(Cmd::SetActive(false));
        self.update_anim_active();
    }

    fn tick(&mut self) {
        let before = self.typing.len();
        self.typing.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(6));
        if self.typing.len() != before {
            self.chats_dirty = true;
            self.refresh_header();
            self.flush();
        }
        if let Some((id, t)) = self.highlight
            && t.elapsed() > Duration::from_millis(1500)
        {
            self.highlight = None;
            self.refresh_row(id);
        }
    }

    // ───────────── события воркера ─────────────

    fn apply(&mut self, ev: Event) {
        match ev {
            Event::Voice { chat, id, pos_ms, dur_ms, playing, ended } => {
                self.on_voice_state(chat, id, pos_ms, dur_ms, playing, ended)
            }
            Event::RoundFrame { chat, id, buf } => self.on_round_frame(chat, id, buf),
            Event::ViewerImage { chat, id, buf, max } => self.on_viewer_image(chat, id, buf, max),
            Event::ViewerFrame { chat, id, buf, pos_ms, dur_ms } => self.on_viewer_frame(chat, id, buf, pos_ms, dur_ms),
            Event::MediaProgress { chat, id, done, total } => self.on_media_progress(chat, id, done, total),
            Event::VideoFile { chat, id, path } => self.on_video_file(chat, id, path),
            Event::OpenPeer { chat, name } => self.open_peer(chat, name),
            Event::Reactions { chat, id, blob } => self.on_reactions(chat, id, blob),
            Event::QuickReactions(list) => self.set_quick_reactions(list),
            Event::VoiceFile { chat, id, path } => {
                if self.downloading.remove(&(chat, id)) && self.open == Some(chat) {
                    self.refresh_row(id);
                }
                let at = self.voice_pending.filter(|p| (p.0, p.1) == (chat, id)).map(|p| p.2);
                match (at, path) {
                    (Some(at), Some(path)) if self.open == Some(chat) => self.voice_play(chat, id, path, at),
                    (Some(_), None) => {
                        self.voice_pending = None;
                        let round = self.find(id).is_some_and(|m| m.media_kind == MediaKind::Round);
                        let what = if round { "видеосообщение" } else { "голосовое сообщение" };
                        self.apply(Event::Error(format!("Не удалось скачать {what}")));
                    }
                    _ => {}
                }
            }
            Event::Auth(state) => {
                let app = self.app();
                app.set_busy(false);
                match state {
                    AuthState::NeedApi => app.set_screen(ss("api")),
                    AuthState::Connecting => {
                        if app.get_screen() != "main" {
                            app.set_screen(ss("connecting"))
                        }
                    }
                    AuthState::NeedPhone => app.set_screen(ss("phone")),
                    AuthState::NeedCode => app.set_screen(ss("code")),
                    AuthState::NeedPassword(hint) => {
                        app.set_password_hint(ss(hint));
                        app.set_screen(ss("password"));
                    }
                    AuthState::Ready => app.set_screen(ss("main")),
                }
            }
            Event::Error(e) => {
                self.app().set_busy(false);
                self.toast(e, true);
            }
            Event::Info(s) => {
                if !s.is_empty() {
                    self.toast(s, false);
                }
            }
            Event::Connection(s) => self.app().set_connection(ss(s)),
            Event::Me { id, name, phone, username } => {
                self.me_id = id;
                let app = self.app();
                app.set_me_initials(ss(initials(&name)));
                app.set_me_name(ss(name));
                app.set_me_phone(ss(phone));
                app.set_me_username(ss(username));
            }
            Event::Chats(list) => {
                self.chats = list.into_iter().map(|c| (c.id, c)).collect();
                self.chats_dirty = true;
                self.refresh_header();
            }
            Event::ChatUpdated(c) => {
                let id = c.id;
                let outbox_changed = self
                    .chats
                    .get(&id)
                    .is_some_and(|old| old.read_outbox != c.read_outbox);
                self.chats.insert(id, c);
                self.chats_dirty = true;
                if self.open == Some(id) {
                    self.refresh_header();
                    if outbox_changed {
                        self.refresh_read_marks();
                    }
                }
            }
            Event::Folders(f) => {
                self.folders = f;
                self.chats_dirty = true;
            }
            Event::History { chat, msgs, mode, at_start } => {
                if self.open == Some(chat) {
                    self.apply_history(msgs, mode, at_start);
                }
            }
            Event::MsgUpsert { row, is_new, notify } => {
                if notify {
                    self.maybe_notify(&row);
                }
                if self.open == Some(row.chat_id) {
                    self.upsert_message(row, is_new);
                }
            }
            Event::MsgDeleted { chat, ids, at } => {
                if self.open == Some(chat) {
                    // Из альбома ушёл снимок — строки ленты сдвигаются, проще собрать заново.
                    let mut regroup = false;
                    for id in ids {
                        if let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) {
                            self.msgs[i].deleted_at = at;
                            if self.settings.show_deleted {
                                self.refresh_row(id);
                            } else if self.msgs[i].grouped_id != 0 {
                                regroup = true;
                            } else {
                                self.remove_row(id);
                            }
                        }
                    }
                    if regroup {
                        self.rebuild_messages(None);
                    }
                }
            }
            Event::MsgRemoved { chat, ids } => {
                if self.open == Some(chat) {
                    let mut regroup = false;
                    for id in ids {
                        if let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) {
                            if self.msgs.remove(i).grouped_id != 0 {
                                regroup = true;
                            } else {
                                self.remove_row(id);
                            }
                        }
                    }
                    if regroup {
                        self.rebuild_messages(None);
                    }
                }
            }
            Event::Image { chat, id, buf } => {
                let bytes = buf.as_bytes().len();
                let open = self.open;
                for k in self.images.insert((chat, id), Image::from_rgba8(buf), bytes, |k| Some(k.0) == open) {
                    // Вытесненную картинку можно будет запросить снова.
                    self.image_requested.remove(&k);
                }
                if self.open == Some(chat) && !self.refresh_album_cell(id) {
                    self.refresh_row(id);
                }
                // Превью видео (или фото, пока чёткого нет) — и в просмотрщик.
                if let Some(v) = &self.viewer
                    && v.chat == chat
                    && v.id == id
                    && !v.cache.contains_key(&id)
                    && let Some(img) = self.images.get(&(chat, id))
                {
                    let app = self.app();
                    app.set_viewer_image(img);
                    app.set_viewer_loaded(true);
                }
            }
            Event::Avatar { chat, buf } => {
                let bytes = buf.as_bytes().len();
                let img = Image::from_rgba8(buf);
                if chat == self.me_id {
                    self.app().set_me_avatar(img.clone());
                    self.app().set_me_has_avatar(true);
                }
                let (me, open) = (self.me_id, self.open);
                for k in self.avatars.insert(chat, img, bytes, |k| *k == me || Some(*k) == open) {
                    // Вытесненную аватарку можно будет запросить снова.
                    self.avatar_requested.remove(&k);
                }
                self.chats_dirty = true;
                if self.open == Some(chat) {
                    self.refresh_header();
                }
            }
            Event::Background(buf) => {
                let app = self.app();
                app.set_background(Image::from_rgba8(buf));
                app.set_has_background(true);
            }
            Event::Anim { chat, id, frames } => {
                anims_insert(chat, id, frames);
                if self.open == Some(chat) {
                    self.refresh_row(id);
                }
                self.update_anim_active();
            }
            Event::AvatarMissing { chat, photo_id } => {
                if !self.demo {
                    self.tg.send(Cmd::LoadAvatar { chat, photo_id });
                }
            }
            Event::DownloadDone { chat, id, path, open } => {
                self.downloading.remove(&(chat, id));
                if self.open == Some(chat)
                    && let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id)
                {
                    self.msgs[i].media_path = path.clone();
                    self.refresh_row(id);
                }
                if open {
                    open_path(&path);
                } else {
                    self.toast(format!("Сохранено: {path}"), false);
                }
            }
            Event::DownloadFailed { chat, id } => {
                self.downloading.remove(&(chat, id));
                if self.open == Some(chat) {
                    self.refresh_row(id);
                }
            }
            Event::SyncProgress { chat, done, total, finished } => {
                if finished {
                    self.sync.remove(&chat);
                    // Чат открыт и стоит в начале ленты — дать снова подгружать историю.
                    if self.open == Some(chat) {
                        self.app().set_history_start(false);
                    }
                } else {
                    self.sync.insert(chat, (done, total));
                }
                self.refresh_sync_status();
            }
            Event::PickerSections(sections) => self.apply_picker_sections(sections),
            Event::PickerThumb { idx, buf } => {
                if let Some(&(gif, row, col)) = self.pick_pos.get(&idx) {
                    let rows = if gif { &self.gif_cells } else { &self.sticker_cells };
                    if let Some(model) = rows.get(row) {
                        model.set_row_data(
                            col,
                            PickCell { idx: idx as i32, img: Image::from_rgba8(buf), loaded: true },
                        );
                    }
                }
            }
            Event::Profile { chat, phone, username, about, members } => {
                if self.open == Some(chat) {
                    let app = self.app();
                    app.set_profile_phone(ss(phone));
                    app.set_profile_username(ss(username));
                    app.set_profile_about(ss(about));
                    app.set_profile_members(ss(members));
                }
            }
            Event::ReadAllProgress { done, total } => {
                self.app().set_read_all_progress(ss(if done < total {
                    format!("Прочитываем… {done} / {total}")
                } else {
                    String::new()
                }));
            }
            Event::SearchResults { chat, msgs } => {
                if self.open == Some(chat) && !self.app().get_search_all() {
                    let mut all = std::mem::take(&mut self.local_search);
                    let known: HashSet<i32> = all.iter().map(|m| m.id).collect();
                    all.extend(msgs.into_iter().filter(|m| !known.contains(&m.id)));
                    all.sort_by(|a, b| b.date.cmp(&a.date));
                    self.show_search(&all);
                    self.local_search = all;
                }
            }
            Event::Typing { chat, text } => {
                self.typing.insert(chat, (text, Instant::now()));
                self.chats_dirty = true;
                if self.open == Some(chat) {
                    self.refresh_header();
                }
            }
            Event::UserStatus { chat, text } => {
                self.statuses.insert(chat, text);
                if self.open == Some(chat) {
                    self.refresh_header();
                }
            }
        }
    }

    /// Применить отложенные изменения (список чатов перестраивается один раз за пачку).
    fn flush(&mut self) {
        if self.chats_dirty {
            self.chats_dirty = false;
            self.rebuild_chats();
        }
    }

    fn maybe_notify(&mut self, row: &MsgRow) {
        let active = self.visible && !self.minimized;
        if active && self.open == Some(row.chat_id) {
            return;
        }
        if self
            .last_notify
            .get(&row.chat_id)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        {
            return;
        }
        self.last_notify.insert(row.chat_id, Instant::now());
        let Some(chat) = self.chats.get(&row.chat_id) else { return };
        let title = if chat.kind == ChatKind::Group && !row.sender_name.is_empty() {
            format!("{} — {}", row.sender_name, chat.name)
        } else {
            chat.name.clone()
        };
        let body = media_preview(row);
        std::thread::spawn(move || {
            let _ = notify_rust::Notification::new()
                .appname("Rustgram")
                .summary(&title)
                .body(&body)
                .show();
        });
    }

    // ───────────── список чатов ─────────────

    fn in_folder(&self, c: &ChatRow) -> (bool, i32) {
        match self.folder {
            0 => (c.folder_id != 1, c.pinned),
            1 => (c.folder_id == 1, c.pinned),
            id => match self.folders.iter().find(|f| f.id == id) {
                Some(f) => (
                    f.matches(c),
                    f.pinned.iter().position(|p| *p == c.id).map(|p| p as i32).unwrap_or(-1),
                ),
                None => (c.folder_id != 1, c.pinned),
            },
        }
    }

    fn chat_item(&self, c: &ChatRow, pin: i32) -> ChatItem {
        let typing = self
            .typing
            .get(&c.id)
            .map(|(t, _)| t.clone())
            .unwrap_or_default();
        let avatar = self.avatars.get(&c.id);
        ChatItem {
            id: ss(c.id.to_string()),
            name: ss(&c.name),
            initials: ss(initials(&c.name)),
            color: if c.kind == ChatKind::Saved { Color::from_rgb_u8(0x4f, 0x9c, 0xe8) } else { color_for(c.id) },
            has_avatar: avatar.is_some() && c.kind != ChatKind::Saved,
            avatar: avatar.unwrap_or_default(),
            preview: ss(&c.last_text),
            time: ss(fmt_chat_time(c.last_date)),
            unread: c.unread,
            mentions: c.mentions,
            muted: c.muted,
            pinned: pin >= 0,
            unread_mark: c.unread_mark,
            out_state: if c.last_out && c.kind != ChatKind::Saved {
                if c.top_id <= c.read_outbox { 2 } else { 1 }
            } else {
                0
            },
            typing: ss(typing),
            kind: c.kind as i32,
        }
    }

    fn rebuild_chats(&mut self) {
        let _span = crate::perf::Span::new("chats.rebuild", self.chats.len());
        let filter = self.filter.clone();
        let mut list: Vec<(&ChatRow, i32)> = self
            .chats
            .values()
            .filter_map(|c| {
                let (ok, pin) = self.in_folder(c);
                (ok && (filter.is_empty() || c.name.to_lowercase().contains(&filter)))
                    .then_some((c, pin))
            })
            .collect();
        list.sort_by(|(a, pa), (b, pb)| match (*pa >= 0, *pb >= 0) {
            (true, true) => pa.cmp(pb),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => b.last_date.cmp(&a.last_date).then(b.id.cmp(&a.id)),
        });
        let mut items: Vec<ChatItem> = list.iter().map(|(c, p)| self.chat_item(c, *p)).collect();
        let mut order: Vec<i64> = list.iter().map(|(c, _)| c.id).collect();

        // Строка «Архив» сверху основного списка, как в Telegram.
        if self.folder == 0 && filter.is_empty() {
            let mut archived: Vec<&ChatRow> =
                self.chats.values().filter(|c| c.folder_id == 1).collect();
            if !archived.is_empty() {
                archived.sort_by(|a, b| b.last_date.cmp(&a.last_date));
                let unread = archived.iter().filter(|c| c.unread > 0 || c.unread_mark).count();
                let preview = archived
                    .iter()
                    .take(6)
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                items.insert(
                    0,
                    ChatItem {
                        id: ss("archive"),
                        name: ss("Архив"),
                        preview: ss(preview),
                        unread: unread as i32,
                        muted: true,
                        kind: 5,
                        ..Default::default()
                    },
                );
                order.insert(0, i64::MIN);
            }
        }

        // Если порядок не изменился — обновляем только изменившиеся строки
        // (список не пересоздаётся, прокрутка не прыгает).
        if order == self.chat_order && self.chat_model.row_count() == items.len() {
            for (i, item) in items.into_iter().enumerate() {
                if self.chat_model.row_data(i).as_ref() != Some(&item) {
                    self.chat_model.set_row_data(i, item);
                }
            }
        } else {
            self.chat_model.set_vec(items);
            self.chat_order = order;
        }

        // Вкладки папок с числом непрочитанных чатов.
        let count = |pred: &dyn Fn(&ChatRow) -> bool| -> i32 {
            self.chats
                .values()
                .filter(|c| (c.unread > 0 || c.unread_mark) && !c.muted && pred(c))
                .count() as i32
        };
        let mut tabs = vec![FolderItem {
            id: 0,
            title: ss("Все чаты"),
            unread: count(&|c| c.folder_id != 1),
        }];
        for f in &self.folders {
            tabs.push(FolderItem {
                id: f.id,
                title: ss(if f.emoticon.is_empty() {
                    f.title.clone()
                } else {
                    format!("{} {}", f.emoticon, f.title)
                }),
                unread: count(&|c| f.matches(c)),
            });
        }
        // Вкладка архива видна, только пока он открыт (вход — строкой «Архив»).
        if self.folder == 1 {
            tabs.push(FolderItem {
                id: 1,
                title: ss("Архив"),
                unread: count(&|c| c.folder_id == 1),
            });
        }
        let same = self.folder_model.row_count() == tabs.len()
            && tabs
                .iter()
                .enumerate()
                .all(|(i, t)| self.folder_model.row_data(i).as_ref() == Some(t));
        if !same {
            self.folder_model.set_vec(tabs);
        }

        // Значок непрочитанного в трее.
        if let Some(t) = &self.tray {
            t.set_unread(count(&|_| true));
        }
    }

    fn fill_forward(&self, q: &str) {
        let mut list: Vec<&ChatRow> = self
            .chats
            .values()
            .filter(|c| c.can_write && (q.is_empty() || c.name.to_lowercase().contains(q)))
            .collect();
        list.sort_by(|a, b| {
            (b.kind == ChatKind::Saved)
                .cmp(&(a.kind == ChatKind::Saved))
                .then(b.last_date.cmp(&a.last_date))
        });
        let items: Vec<ChatItem> = list.iter().take(300).map(|c| self.chat_item(c, -1)).collect();
        self.forward_model.set_vec(items);
    }

    // ───────────── открытый чат ─────────────

    fn close_chat(&mut self) {
        if let Some(old) = self.open.take() {
            let draft = self.app().get_draft().to_string();
            if draft.is_empty() {
                self.drafts.remove(&old);
            } else {
                self.drafts.insert(old, draft);
            }
            self.tg.send(Cmd::CloseChat);
        }
        self.msgs.clear();
        self.shown.clear();
        self.msg_model.set_vec(Vec::new());
        // Запросы и превью относятся к закрытому чату: при повторном открытии
        // видимые картинки запросятся заново (из кэша на диске — мгновенно).
        self.image_requested.clear();
        self.thumbs.borrow_mut().clear();
        anims_open(0);
        self.update_anim_active();
        self.voice_stop();
        self.reply_to = None;
        self.editing = None;
        let app = self.app();
        app.set_open_id(ss(""));
        app.set_reply_id(0);
        app.set_edit_id(0);
        app.set_draft(ss(""));
    }

    fn open_chat(&mut self, id: i64, at: Option<i32>) {
        // Быстрые реакции: сразу — обычный набор, список аккаунта — один раз с сервера.
        if !self.quick_requested {
            self.quick_requested = true;
            self.set_quick_reactions(QUICK_DEFAULT.iter().map(|e| e.to_string()).collect());
            if !self.demo {
                self.tg.send(Cmd::LoadQuickReactions);
            }
        }
        if self.open == Some(id) {
            match at {
                Some(msg) => self.goto_message(msg),
                None => self.app().set_focus_request(self.app().get_focus_request() + 1),
            }
            return;
        }
        self.close_chat();
        self.open = Some(id);
        anims_open(id);
        self.update_anim_active();
        self.detached = at.is_some();
        self.older_pending = false;
        self.refresh_sync_status();
        self.search_model.set_vec(Vec::new());
        self.local_search.clear();
        let app = self.app();
        app.set_open_id(ss(id.to_string()));
        app.set_history_start(false);
        app.set_loading_older(false);
        app.set_at_bottom(true);
        app.set_search_status(ss(""));
        app.set_draft(ss(self.drafts.get(&id).cloned().unwrap_or_default()));
        app.set_focus_request(app.get_focus_request() + 1);
        self.refresh_header();
        self.request_avatar(id);
        match at {
            Some(msg) => self.tg.send(Cmd::JumpTo { chat: id, id: msg }),
            None => self.tg.send(Cmd::OpenChat(id)),
        }
    }

    fn refresh_header(&self) {
        let Some(id) = self.open else { return };
        let app = self.app();
        let chat = self.chats.get(&id);
        let name = chat.map(|c| c.name.clone()).unwrap_or_default();
        let kind = chat.map(|c| c.kind).unwrap_or_default();
        let typing = self.typing.get(&id).map(|(t, _)| t.clone());
        let (status, active) = match typing {
            Some(t) => (t, true),
            None => match kind {
                ChatKind::Saved => ("заметки для себя".to_string(), false),
                ChatKind::Bot => ("бот".to_string(), false),
                ChatKind::Group => ("группа".to_string(), false),
                ChatKind::Channel => ("канал".to_string(), false),
                ChatKind::User => {
                    let s = self.statuses.get(&id).cloned().unwrap_or_else(|| "был(а) недавно".into());
                    let online = s == "в сети";
                    (s, online)
                }
            },
        };
        app.set_open_name(ss(&name));
        app.set_open_status(ss(status));
        app.set_open_status_active(active);
        app.set_open_initials(ss(initials(&name)));
        app.set_open_color(color_for(id));
        let avatar = self.avatars.get(&id);
        app.set_open_has_avatar(avatar.is_some() && kind != ChatKind::Saved);
        app.set_open_avatar(avatar.unwrap_or_default());
        app.set_open_read_only(chat.is_some_and(|c| !c.can_write));
        // Кнопка «Прочитать» нужна, когда призрак не даёт прочитать автоматически.
        let unread = chat.map(|c| if c.unread_mark && c.unread == 0 { 1 } else { c.unread }).unwrap_or(0);
        app.set_open_unread(if self.settings.ghost.block_read() { unread } else { 0 });
    }

    fn build_item(&self, m: &MsgRow, prev: Option<&MsgRow>) -> MessageItem {
        let chat = self.chats.get(&m.chat_id);
        let is_group = chat.is_some_and(|c| c.kind == ChatKind::Group);
        let new_day = prev.is_none_or(|p| dt(p.date).day_number() != dt(m.date).day_number());
        // Альбом: одна строка, снимки — ячейками мозаики, подпись — из того
        // сообщения альбома, где она есть, время и прочтение — по последнему.
        let members = self.album_members(m);
        let caption = members.iter().find(|x| !x.text.is_empty()).copied().unwrap_or(m);
        let last = members.last().copied().unwrap_or(m);
        let album = (!members.is_empty()).then(|| self.album_cells(&members));
        // Сообщение только из 1–3 эмодзи показываем крупно, как в Telegram.
        let jumbo = !m.service && m.media_kind == MediaKind::None && {
            use unicode_segmentation::UnicodeSegmentation;
            let gs: Vec<&str> = m.text.graphemes(true).filter(|g| !g.trim().is_empty()).collect();
            !gs.is_empty() && gs.len() <= 3 && gs.iter().all(|g| emoji::is_emoji(g))
        };
        // Крупные эмодзи — картинками; иначе текст с форматированием или
        // эмодзи-картинками — блоками (StyledText по абзацам).
        let lines = if jumbo { self.rich_lines(caption, true) } else { None };
        let (blocks, spoiler) = if !jumbo && needs_blocks(caption) { self.text_blocks(caption) } else { (Vec::new(), false) };
        let chips = self.reaction_chips(m);
        let show_sender = is_group
            && !m.out
            && !m.service
            && (new_day || prev.is_none_or(|p| p.sender_id != m.sender_id || p.service));

        let (reply_name, reply_text) = if m.reply_to != 0 {
            let r = match self.msgs.binary_search_by_key(&m.reply_to, |x| x.id) {
                Ok(i) => Some(self.msgs[i].clone()),
                Err(_) => self.store.get_message(m.chat_id, m.reply_to),
            };
            match r {
                Some(r) => (
                    if r.out { "Вы".to_string() } else { r.sender_name.clone() },
                    media_preview(&r),
                ),
                None => ("Сообщение".into(), "…".into()),
            }
        } else {
            (String::new(), String::new())
        };

        let key = (m.chat_id, m.id);
        let image = self.images.get(&key);
        let has_image = m.media_kind.is_inline_image();
        let anim = if matches!(m.media_kind, MediaKind::AnimatedSticker | MediaKind::VideoSticker | MediaKind::Gif) {
            anim_info(m.id)
        } else {
            None
        };
        let thumb = if has_image && image.is_none() && !m.thumb.is_empty() {
            self.thumb_image(m)
        } else {
            None
        };
        let (iw, ih) = match &album {
            Some((_, w, h)) => (*w, *h),
            None => fit_size(m.media_w, m.media_h, m.media_kind),
        };
        let size = if m.media_size > 0 { tg::format_size(m.media_size) } else { String::new() };
        let missed_call = m.media_kind == MediaKind::Call && m.media_h == 1;
        let (title, sub) = match m.media_kind {
            MediaKind::Call => {
                let dur = if m.media_w > 0 {
                    format!(" · {}:{:02}", m.media_w / 60, m.media_w % 60)
                } else {
                    String::new()
                };
                (m.media_desc.clone(), format!("{}{dur}", fmt_time(m.date)))
            }
            MediaKind::Voice => ("Голосовое сообщение".to_string(), format!("{} · {size}", m.media_desc.trim_start_matches("Голосовое "))),
            MediaKind::Gif => ("GIF".into(), size),
            MediaKind::Round => (fmt_dur(voice_secs(m)), size),
            // Метка на превью: длительность из подписи «Видео 0:15».
            MediaKind::Video => (video_dur(m).to_string(), size),
            MediaKind::Photo => ("Фото".into(), size),
            MediaKind::AnimatedSticker | MediaKind::VideoSticker => (m.media_desc.clone(), String::new()),
            _ => (m.media_desc.clone(), size),
        };
        let read = m.out && chat.is_some_and(|c| c.read_outbox >= last.id);
        let deleted = if members.is_empty() { m.deleted_at != 0 } else { members.iter().all(|x| x.deleted_at != 0) };

        MessageItem {
            id: m.id,
            out: m.out,
            service: m.service,
            day: ss(if new_day { fmt_day(m.date) } else { String::new() }),
            sender: ss(&m.sender_name),
            sender_color: name_color_for(m.sender_id),
            show_sender,
            text: ss(&caption.text),
            time: ss(fmt_time(last.date)),
            edited: caption.edit_date != 0,
            edits: caption.edits,
            deleted,
            deleted_time: ss(if m.deleted_at != 0 { fmt_short(m.deleted_at) } else { String::new() }),
            fwd: ss(&m.fwd_from),
            reply_id: m.reply_to,
            reply_name: ss(reply_name),
            reply_text: ss(reply_text),
            media_kind: m.media_kind as i32,
            media_title: ss(title),
            media_sub: ss(sub),
            has_image,
            // У альбома картинки — в ячейках, строка их не запрашивает.
            image_loaded: image.is_some() || anim.is_some() || album.is_some(),
            is_album: album.is_some(),
            album: match album {
                Some((cells, _, _)) => ModelRc::new(VecModel::from(cells)),
                None => ModelRc::default(),
            },
            anim: anim.is_some(),
            anim_frames: anim.map(|a| a.0).unwrap_or(1),
            anim_ms: anim.map(|a| a.1).unwrap_or(33),
            has_thumb: thumb.is_some(),
            thumb: thumb.unwrap_or_default(),
            image: image.clone().unwrap_or_default(),
            wave: if m.media_kind == MediaKind::Voice {
                ModelRc::new(VecModel::from(crate::audio::waveform_bars(&m.thumb, VOICE_BARS)))
            } else {
                ModelRc::default()
            },
            img_w: iw,
            img_h: ih,
            downloading: missed_call
                || self.downloading.contains(&key)
                || (has_image && image.is_none() && self.image_requested.contains(&key)),
            downloaded: !m.media_path.is_empty(),
            read,
            highlight: self.highlight.is_some_and(|(h, _)| h == m.id || members.iter().any(|x| x.id == h)),
            compact: !jumbo
                && m.reactions.is_empty()
                && m.media_kind == MediaKind::None
                && m.reply_to == 0
                && m.fwd_from.is_empty()
                && !show_sender
                && !m.text.contains(char::from(10))
                && m.text.chars().count() <= 42,
            cont: !new_day
                && prev.is_some_and(|p| {
                    !p.service && p.sender_id == m.sender_id && p.out == m.out && m.date - p.date < 600
                }),
            rich: lines.is_some(),
            lines: ModelRc::new(VecModel::from(lines.unwrap_or_default())),
            formatted: !blocks.is_empty(),
            blocks: ModelRc::new(VecModel::from(blocks)),
            spoiler,
            has_reactions: !chips.is_empty(),
            reactions_w: reactions_width(&chips),
            reactions: ModelRc::new(VecModel::from(chips)),
            jumbo,
        }
    }

    /// Перестроить ленту целиком; `scroll_to` — строка, к которой прокрутить.
    /// Перестроить ленту целиком; `scroll` — (строка, режим прокрутки):
    /// 0 — вниз, 1 — показать строку, 2 — удержать строку после подгрузки старых.
    fn rebuild_messages(&mut self, scroll: Option<(usize, i32)>) {
        let _span = crate::perf::Span::new("feed.rebuild", self.msgs.len());
        let mut items = Vec::with_capacity(self.msgs.len());
        let mut ids = Vec::with_capacity(self.msgs.len());
        for (i, m) in self.msgs.iter().enumerate() {
            if !self.visible(m) || self.in_album_tail(i) {
                continue;
            }
            items.push(self.build_item(m, self.prev_visible(i)));
            ids.push(m.id);
        }
        self.shown = ids;
        self.msg_model.set_vec(items);
        if let Some((row, mode)) = scroll {
            self.scroll_to(row, mode);
        }
    }

    fn scroll_to(&self, row: usize, mode: i32) {
        let app = self.app();
        app.set_scroll_mode(mode);
        app.set_scroll_row(row as i32);
        app.set_scroll_request(app.get_scroll_request() + 1);
    }

    fn scroll_bottom(&self) {
        if !self.shown.is_empty() {
            self.scroll_to(self.shown.len() - 1, 0);
        }
        self.app().set_at_bottom(true);
    }

    /// Строка чата появилась на экране (вызывается из Slint): аватарка
    /// читается из кэша в фоне, а если её там нет — скачивается воркером.
    fn request_avatar(&mut self, chat: i64) {
        if self.avatars.contains(&chat) || self.avatar_requested.contains(&chat) {
            return;
        }
        let Some(photo_id) = self.chats.get(&chat).map(|c| c.photo_id).filter(|p| *p != 0) else {
            return;
        };
        self.avatar_requested.insert(chat);
        self.avatar_loader.load(chat, photo_id);
    }

    /// Перерисовать фон под размер окна — через 150 мс после последнего изменения
    /// размера, в фоновом потоке.
    fn schedule_background(&self) {
        let sink = self.sink.clone();
        let weak = self.window.as_weak();
        self.bg_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(150), move || {
            let Some(w) = weak.upgrade() else { return };
            let size = w.window().size();
            let scale = w.window().scale_factor();
            if size.width == 0 || size.height == 0 {
                return;
            }
            let sink = sink.clone();
            std::thread::spawn(move || {
                let _span = crate::perf::Span::new("background.render", (size.width * size.height) as usize);
                sink.send(Event::Background(crate::background::render(size.width, size.height, scale)));
            });
        });
    }

    /// Тикер анимаций идёт, только если в открытом чате есть анимации и окно видно.
    /// Сколько запрошенных анимаций открытого чата ещё не отрисовано (для замеров).
    fn anims_pending(&self) -> usize {
        let Some(chat) = self.open else { return 0 };
        self.image_requested
            .iter()
            .filter(|(c, id)| {
                *c == chat
                    && anim_info(*id).is_none()
                    && self.find(*id).is_some_and(|m| {
                        matches!(m.media_kind, MediaKind::AnimatedSticker | MediaKind::VideoSticker | MediaKind::Gif)
                    })
            })
            .count()
    }

    fn update_anim_active(&self) {
        let any = ANIMS.with(|a| {
            let a = a.borrow();
            a.map.keys().any(|k| k.0 == a.chat)
        });
        let on = any && self.visible && !self.minimized;
        if self.app().get_anim_active() != on {
            self.app().set_anim_active(on);
        }
    }

    /// Строка с картинкой появилась на экране (вызывается из Slint).
    fn request_image(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        let key = (chat, id);
        if self.images.contains(&key) || anim_info(id).is_some() || self.image_requested.contains(&key) {
            return;
        }
        let Some(kind) = self.find(id).map(|m| m.media_kind) else { return };
        let px = (STICKER * self.window.window().scale_factor()).round() as u32;
        if self.demo {
            // В демо нет сети: GIF и превью видео лежат в кэше заранее.
            if kind == MediaKind::Gif {
                self.image_requested.insert(key);
                let scale = self.window.window().scale_factor();
                let (w, h) = ((360.0 * scale) as u32, (380.0 * scale) as u32);
                let path = tg::media_cache_path(chat, id, kind);
                crate::video::decode_gif(chat, id, path, w, h, self.sink.clone());
            } else if matches!(kind, MediaKind::Video | MediaKind::Photo) {
                self.image_requested.insert(key);
                let sink = self.sink.clone();
                let max = self.album_cell_px(id).unwrap_or(640);
                std::thread::spawn(move || {
                    if let Some(buf) = tg::decode_image(&tg::media_cache_path(chat, id, kind), max, false) {
                        sink.send(Event::Image { chat, id, buf });
                    }
                });
            }
            if kind == MediaKind::VideoSticker {
                self.image_requested.insert(key);
                crate::video::render_sticker(chat, id, tg::media_cache_path(chat, id, kind), px, self.sink.clone());
            }
            if kind == MediaKind::Round {
                self.image_requested.insert(key);
                let round_px = (ROUND * self.window.window().scale_factor()).round() as u32;
                let path = tg::media_cache_path(chat, id, kind);
                crate::video::round_poster(chat, id, path, round_px, self.sink.clone());
            }
            // В демо нет сети: анимированные стикеры лежат в кэше заранее.
            if kind == MediaKind::AnimatedSticker {
                self.image_requested.insert(key);
                let sink = self.sink.clone();
                std::thread::spawn(move || {
                    let path = tg::media_cache_path(chat, id, kind);
                    let frames = std::fs::read(path).ok().and_then(|b| crate::anim::render_tgs(&b, px));
                    if let Some(frames) = frames {
                        sink.send(Event::Anim { chat, id, frames: Arc::new(frames) });
                    }
                });
            }
            return;
        }
        // Стикеры маленькие — грузим их всегда; GIF и фото (и превью видео, и
        // кружки) — по настройкам.
        let auto = match kind {
            k if k.is_sticker() => true,
            MediaKind::Gif => self.settings.autoplay_gifs,
            _ => self.settings.auto_photos,
        };
        if !auto {
            return;
        }
        if px != self.sent_sticker_px {
            self.sent_sticker_px = px;
            self.tg.send(Cmd::SetStickerSize(px));
        }
        self.image_requested.insert(key);
        let max = self.album_cell_px(id).unwrap_or(0);
        self.tg.send(Cmd::LoadImage { chat, id, max });
    }

    /// Размытое превью из stripped-байтов сообщения (кэшируется на время открытого чата).
    fn thumb_image(&self, m: &MsgRow) -> Option<Image> {
        if let Some(img) = self.thumbs.borrow().get(&m.id) {
            return Some(img.clone());
        }
        let img = Image::from_rgba8(crate::thumb::decode(&m.thumb)?);
        self.thumbs.borrow_mut().insert(m.id, img.clone());
        Some(img)
    }

    // ───────────── голосовые ─────────────

    fn player(&mut self) -> &crate::audio::Player {
        let sink = self.sink.clone();
        self.player.get_or_insert_with(|| crate::audio::Player::new(sink))
    }

    fn video_player(&mut self) -> &crate::player::VideoPlayer {
        let audio = self.player().clone();
        let sink = self.sink.clone();
        self.video_player.get_or_insert_with(|| crate::player::VideoPlayer::new(audio, sink))
    }

    /// Кадр играющего кружка (уже круглый, с кольцом прогресса) — вместо превью.
    fn on_round_frame(&mut self, chat: i64, id: i32, buf: SharedPixelBuffer<Rgba8Pixel>) {
        if self.voice != Some((chat, id)) {
            return;
        }
        let app = self.app();
        app.set_round_frame(Image::from_rgba8_premultiplied(buf));
        app.set_round_live(true);
    }

    fn voice_toggle(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        if self.voice != Some((chat, id)) {
            return self.voice_start(chat, id, 0.0);
        }
        self.voice_playing = !self.voice_playing;
        self.app().set_voice_playing(self.voice_playing);
        let cmd = if self.voice_playing { crate::audio::Cmd::Resume } else { crate::audio::Cmd::Pause };
        self.player().send(cmd);
    }

    fn voice_seek(&mut self, id: i32, frac: f32) {
        let Some(chat) = self.open else { return };
        if self.voice != Some((chat, id)) {
            return self.voice_start(chat, id, frac);
        }
        self.app().set_voice_progress(frac);
        self.player().send(crate::audio::Cmd::Seek(frac));
    }

    fn voice_speed_next(&mut self) {
        self.voice_tempo = match self.voice_tempo {
            t if t < 1.25 => 1.5,
            t if t < 1.75 => 2.0,
            _ => 1.0,
        };
        self.app().set_voice_speed(ss(speed_label(self.voice_tempo)));
        let t = self.voice_tempo;
        self.player().send(crate::audio::Cmd::Tempo(t));
    }

    /// Начать голосовое или кружок: из кэша — сразу, иначе — после скачивания
    /// (голосовое — десятки КБ, кружок — 1–3 МБ).
    fn voice_start(&mut self, chat: i64, id: i32, at: f32) {
        let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) else { return };
        let m = &self.msgs[i];
        let cached = tg::media_cache_path(chat, id, m.media_kind);
        let path = if cached.exists() {
            Some(cached)
        } else if !m.media_path.is_empty() && Path::new(&m.media_path).exists() {
            Some(PathBuf::from(&m.media_path))
        } else {
            None
        };
        match path {
            Some(path) => self.voice_play(chat, id, path, at),
            None => {
                self.voice_pending = Some((chat, id, at));
                if self.downloading.insert((chat, id)) {
                    self.refresh_row(id);
                    self.tg.send(Cmd::LoadVoice { chat, id });
                }
            }
        }
    }

    fn voice_play(&mut self, chat: i64, id: i32, path: PathBuf, at: f32) {
        self.voice_pending = None;
        self.voice = Some((chat, id));
        self.voice_playing = true;
        let msg = self.msgs.binary_search_by_key(&id, |m| m.id).ok().map(|i| &self.msgs[i]);
        let dur = msg.map(voice_secs).unwrap_or(0);
        let incoming = msg.is_some_and(|m| !m.out);
        let round = msg.is_some_and(|m| m.media_kind == MediaKind::Round);
        let app = self.app();
        app.set_round_live(false);
        app.set_voice_id(id);
        app.set_voice_playing(true);
        app.set_voice_progress(at);
        app.set_voice_time(ss(format!("{} / {}", fmt_dur((dur as f32 * at) as u32), fmt_dur(dur))));
        let tempo = self.voice_tempo;
        self.player().send(crate::audio::Cmd::Tempo(tempo));
        if round {
            let px = (ROUND * self.window.window().scale_factor()).round() as u32;
            // Файл скачан по клику (автозагрузка выключена) — превью из него же.
            if !self.images.contains(&(chat, id)) && self.image_requested.insert((chat, id)) {
                crate::video::round_poster(chat, id, path.clone(), px, self.sink.clone());
            }
            let mode = crate::player::Mode::Round { px };
            let cmd = crate::player::Cmd::Play { key: (chat, id), path, at, dur_ms: dur * 1000, mode };
            self.video_player().send(cmd);
        } else {
            self.player().send(crate::audio::Cmd::Play { key: (chat, id), path, at });
        }
        // «Прослушано»: у отправителя пропадёт синяя точка. В режиме призрака воркер её не шлёт.
        if incoming && self.listened.insert((chat, id)) && !self.demo {
            self.tg.send(Cmd::MarkListened { chat, id });
        }
    }

    fn voice_stop(&mut self) {
        if self.voice.take().is_some()
            && let Some(p) = &self.player
        {
            p.send(crate::audio::Cmd::Stop);
        }
        self.voice_pending = None;
        self.voice_playing = false;
        let app = self.app();
        app.set_voice_id(0);
        app.set_voice_playing(false);
        app.set_voice_progress(0.0);
        app.set_round_live(false);
        app.set_viewer_live(false);
    }

    fn on_voice_state(&mut self, chat: i64, id: i32, pos_ms: u32, dur_ms: u32, playing: bool, ended: bool) {
        if self.voice != Some((chat, id)) {
            return;
        }
        if ended {
            self.voice = None;
            self.voice_playing = false;
            let app = self.app();
            app.set_voice_id(0);
            app.set_voice_playing(false);
            app.set_voice_progress(0.0);
            app.set_round_live(false);
            app.set_viewer_live(false);
            // Видео из просмотрщика ничего за собой не запускает.
            if self.find(id).is_some_and(|m| m.media_kind == MediaKind::Video) {
                return;
            }
            // Следующее голосовое или кружок ниже по ленте играет сразу, как в Telegram.
            let next = self
                .msgs
                .iter()
                .find(|m| m.id > id && matches!(m.media_kind, MediaKind::Voice | MediaKind::Round))
                .map(|m| m.id);
            if let Some(next) = next
                && self.open == Some(chat)
            {
                self.voice_start(chat, next, 0.0);
            }
            return;
        }
        self.voice_playing = playing;
        let app = self.app();
        app.set_voice_playing(playing);
        app.set_voice_progress(if dur_ms > 0 { pos_ms as f32 / dur_ms as f32 } else { 0.0 });
        app.set_voice_time(ss(format!("{} / {}", fmt_dur(pos_ms / 1000), fmt_dur(dur_ms / 1000))));
    }

    /// Перестроить строку ленты, где показано сообщение `id` (у ячейки альбома — строку альбома).
    fn refresh_row(&self, id: i32) {
        let id = self.row_of(id);
        let Some(idx) = self.shown.iter().position(|x| *x == id) else { return };
        let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) else { return };
        let prev = self.prev_visible(i);
        let item = self.build_item(&self.msgs[i], prev);
        if idx < self.msg_model.row_count() {
            self.msg_model.set_row_data(idx, item);
        }
    }

    fn prev_visible(&self, i: usize) -> Option<&MsgRow> {
        self.prev_visible_idx(i).map(|j| &self.msgs[j])
    }

    /// Сообщение видно в ленте (удалённые — по настройке).
    fn visible(&self, m: &MsgRow) -> bool {
        self.settings.show_deleted || m.deleted_at == 0
    }

    fn prev_visible_idx(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|&j| self.visible(&self.msgs[j]))
    }

    /// `msgs[i]` продолжает альбом: своей строки у него нет — он ячейка в строке
    /// первого сообщения альбома.
    fn in_album_tail(&self, i: usize) -> bool {
        let m = &self.msgs[i];
        albumable(m) && self.prev_visible(i).is_some_and(|p| albumable(p) && p.grouped_id == m.grouped_id)
    }

    /// Строка ленты, в которой показано сообщение: оно само или начало его альбома.
    fn row_of(&self, id: i32) -> i32 {
        let Ok(mut i) = self.msgs.binary_search_by_key(&id, |m| m.id) else { return id };
        while self.in_album_tail(i) {
            match self.prev_visible_idx(i) {
                Some(j) => i = j,
                None => break,
            }
        }
        self.msgs[i].id
    }

    /// Видимые сообщения альбома, который начинается с `m` (пусто — это не альбом).
    fn album_members(&self, m: &MsgRow) -> Vec<&MsgRow> {
        if !albumable(m) {
            return Vec::new();
        }
        let Ok(i) = self.msgs.binary_search_by_key(&m.id, |x| x.id) else { return Vec::new() };
        let mut out = vec![&self.msgs[i]];
        for x in self.msgs[i + 1..].iter().filter(|x| self.visible(x)) {
            if !albumable(x) || x.grouped_id != m.grouped_id {
                break;
            }
            out.push(x);
        }
        if out.len() < 2 {
            out.clear();
        }
        out
    }

    /// Сообщения, на которые действует команда строки: весь альбом или одно.
    fn album_ids(&self, id: i32) -> Vec<i32> {
        let members = self.find(id).map(|m| self.album_members(m)).unwrap_or_default();
        if members.is_empty() { vec![id] } else { members.iter().map(|m| m.id).collect() }
    }

    /// Сообщение с подписью альбома (правка, история правок, копирование текста).
    fn caption_id(&self, id: i32) -> i32 {
        let members = self.find(id).map(|m| self.album_members(m)).unwrap_or_default();
        members.iter().find(|m| !m.text.is_empty()).map(|m| m.id).unwrap_or(id)
    }

    /// id строк ленты: видимые сообщения без продолжений альбомов.
    fn row_ids(&self) -> Vec<i32> {
        (0..self.msgs.len())
            .filter(|&i| self.visible(&self.msgs[i]) && !self.in_album_tail(i))
            .map(|i| self.msgs[i].id)
            .collect()
    }

    /// Ячейки альбома и его размер.
    fn album_cells(&self, members: &[&MsgRow]) -> (Vec<AlbumCell>, f32, f32) {
        let rects = album_layout(members);
        let (w, h) = crate::album::bounds(&rects);
        let cells = members.iter().zip(&rects).map(|(m, r)| self.album_cell(m, r)).collect();
        (cells, w, h)
    }

    fn album_cell(&self, m: &MsgRow, r: &crate::album::Rect) -> AlbumCell {
        let key = (m.chat_id, m.id);
        let image = self.images.get(&key);
        let thumb = if image.is_none() && !m.thumb.is_empty() { self.thumb_image(m) } else { None };
        let video = m.media_kind == MediaKind::Video;
        AlbumCell {
            id: m.id,
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
            video,
            duration: ss(if video { video_dur(m) } else { "" }),
            downloading: self.downloading.contains(&key) || (image.is_none() && self.image_requested.contains(&key)),
            deleted: m.deleted_at != 0,
            image_loaded: image.is_some(),
            image: image.unwrap_or_default(),
            has_thumb: thumb.is_some(),
            thumb: thumb.unwrap_or_default(),
        }
    }

    /// Картинка пришла для ячейки альбома: обновить только эту ячейку, а не строку.
    fn refresh_album_cell(&self, id: i32) -> bool {
        let lead = self.row_of(id);
        let Some(idx) = self.shown.iter().position(|x| *x == lead) else { return false };
        let Some(item) = self.msg_model.row_data(idx).filter(|it| it.is_album) else { return false };
        let Some((ci, old)) = (0..item.album.row_count())
            .filter_map(|c| item.album.row_data(c).map(|x| (c, x)))
            .find(|(_, x)| x.id == id)
        else {
            return false;
        };
        let Some(m) = self.find(id) else { return false };
        let r = crate::album::Rect { x: old.x, y: old.y, w: old.w, h: old.h };
        item.album.set_row_data(ci, self.album_cell(m, &r));
        true
    }

    /// Сколько пикселей нужно картинке ячейки альбома по длинной стороне, чтобы
    /// закрыть ячейку без растяжения (`None` — сообщение не в альбоме).
    fn album_cell_px(&self, id: i32) -> Option<u32> {
        let lead = self.find(self.row_of(id))?;
        let members = self.album_members(lead);
        let i = members.iter().position(|m| m.id == id)?;
        let r = album_layout(&members)[i];
        let m = members[i];
        let scale = self.window.window().scale_factor();
        let (iw, ih) = (m.media_w.max(1) as f32, m.media_h.max(1) as f32);
        let cover = (r.w * scale / iw).max(r.h * scale / ih);
        Some(((cover * iw.max(ih)).ceil() as u32).clamp(64, 640))
    }

    fn remove_row(&mut self, id: i32) {
        if let Some(idx) = self.shown.iter().position(|x| *x == id) {
            self.shown.remove(idx);
            if idx < self.msg_model.row_count() {
                self.msg_model.remove(idx);
            }
        }
    }

    fn refresh_read_marks(&self) {
        let Some(chat) = self.open.and_then(|id| self.chats.get(&id)) else { return };
        for (idx, id) in self.shown.iter().enumerate() {
            if let Some(mut item) = self.msg_model.row_data(idx)
                && item.out
                && !item.read
                && *id <= chat.read_outbox
            {
                item.read = true;
                self.msg_model.set_row_data(idx, item);
            }
        }
    }

    fn apply_history(&mut self, msgs: Vec<MsgRow>, mode: HistoryMode, at_start: bool) {
        self.app().set_loading_older(false);
        if mode == HistoryMode::Prepend {
            self.older_pending = false;
        }
        if at_start {
            self.app().set_history_start(true);
        }
        match mode {
            HistoryMode::Replace => {
                if self.detached {
                    return;
                }
                // Сохраняем подгруженные ранее старые сообщения, если они примыкают.
                let min_new = msgs.first().map(|m| m.id).unwrap_or(i32::MAX);
                let mut all = std::mem::take(&mut self.msgs);
                let split = all.partition_point(|m| m.id < min_new);
                let old_tail = all.split_off(split);
                all.extend(msgs);
                self.msgs = all;
                let was_empty = self.shown.is_empty();
                let at_bottom = self.app().get_at_bottom();
                let new_ids = self.row_ids();
                let n = new_ids.len();
                let old_n = self.shown.len();
                if !was_empty && n >= old_n && new_ids[..old_n] == self.shown[..] {
                    // Та же лента (плюс, возможно, новые в конце) — обычный ответ сервера
                    // после показа локальной копии. Обновляем только изменившиеся строки.
                    let _span = crate::perf::Span::new("feed.patch", n);
                    // Изменились — и новые сообщения альбомов: их ячейки дописываются
                    // в уже показанную строку альбома.
                    let changed: Vec<i32> = self.msgs[split..]
                        .iter()
                        .filter(|m| match old_tail.binary_search_by_key(&m.id, |o| o.id) {
                            Ok(i) => old_tail[i] != **m,
                            Err(_) => m.grouped_id != 0,
                        })
                        .map(|m| m.id)
                        .collect();
                    for id in changed {
                        self.refresh_row(id);
                    }
                    for id in &new_ids[old_n..] {
                        let Ok(i) = self.msgs.binary_search_by_key(id, |m| m.id) else { continue };
                        let item = self.build_item(&self.msgs[i], self.prev_visible(i));
                        self.shown.push(*id);
                        self.msg_model.push(item);
                    }
                    if at_bottom && n > old_n {
                        self.scroll_bottom();
                    }
                } else {
                    self.rebuild_messages(if was_empty || at_bottom {
                        n.checked_sub(1).map(|r| (r, 0))
                    } else {
                        None
                    });
                }
                // Сообщений меньше, чем помещается на экран, — сразу подгружаем старые.
                if n < 25 && !at_start && !self.app().get_history_start() {
                    self.load_older();
                }
            }
            HistoryMode::Prepend => {
                let first = self.msgs.first().map(|m| m.id).unwrap_or(i32::MAX);
                let older: Vec<MsgRow> = msgs.into_iter().filter(|m| m.id < first).collect();
                if older.is_empty() {
                    self.app().set_history_start(true);
                    return;
                }
                let _span = crate::perf::Span::new("feed.prepend", older.len());
                let n_older = older.len();
                let mut all = older;
                all.append(&mut self.msgs);
                self.msgs = all;
                // Строим только новые строки и вставляем их в начало одним уведомлением.
                let mut items = Vec::new();
                let mut ids = Vec::new();
                for (i, m) in self.msgs[..n_older].iter().enumerate() {
                    if !self.visible(m) || self.in_album_tail(i) {
                        continue;
                    }
                    items.push(self.build_item(m, self.prev_visible(i)));
                    ids.push(m.id);
                }
                let mut added = ids.len();
                let old_first = self.shown.first().copied();
                self.shown.splice(0..0, ids);
                self.msg_model.prepend(items);
                match old_first {
                    // Граница страниц разрезала альбом: бывшая первая строка — его
                    // продолжение, а весь альбом уже в последней подгруженной строке.
                    Some(id) if self.row_of(id) != id => {
                        if added < self.shown.len() {
                            self.shown.remove(added);
                            self.msg_model.remove(added);
                        }
                        added = added.saturating_sub(1);
                    }
                    // У бывшего первого сообщения появился предшественник:
                    // разделитель дня и подпись отправителя могли измениться.
                    Some(id) => self.refresh_row(id),
                    None => {}
                }
                // Держим на экране то же сообщение, что было первым.
                self.scroll_to(added, 2);
            }
            HistoryMode::Around(target) => {
                self.detached = true;
                self.msgs = msgs;
                self.highlight = Some((target, Instant::now()));
                let lead = self.msgs.iter().find(|m| m.id >= target && self.visible(m)).map(|m| self.row_of(m.id));
                let row = lead.and_then(|l| self.row_ids().iter().position(|&x| x == l)).unwrap_or(0);
                self.rebuild_messages(Some((row, 1)));
                self.app().set_at_bottom(false);
            }
        }
    }

    fn upsert_message(&mut self, row: MsgRow, is_new: bool) {
        match self.msgs.binary_search_by_key(&row.id, |m| m.id) {
            Ok(i) => {
                let id = row.id;
                self.msgs[i] = row;
                self.refresh_row(id);
            }
            Err(i) => {
                if self.detached {
                    return;
                }
                let at_bottom = self.app().get_at_bottom();
                let visible = self.settings.show_deleted || row.deleted_at == 0;
                if i == self.msgs.len() {
                    let out = row.out;
                    self.msgs.push(row);
                    if visible {
                        let last = self.msgs.len() - 1;
                        if self.in_album_tail(last) {
                            // Следующий снимок альбома — ячейка в строке альбома.
                            self.refresh_row(self.msgs[last].id);
                        } else {
                            let item = self.build_item(&self.msgs[last], self.prev_visible(last));
                            self.shown.push(self.msgs[last].id);
                            self.msg_model.push(item);
                        }
                    }
                    if is_new && (at_bottom || out) {
                        self.scroll_bottom();
                    }
                } else {
                    self.msgs.insert(i, row);
                    self.rebuild_messages(None);
                }
            }
        }
    }

    fn load_older(&mut self) {
        let Some(chat) = self.open else { return };
        if self.older_pending {
            return;
        }
        match self.msgs.first() {
            Some(first) if self.demo => {
                let rows = self.store.load_before(chat, first.id, 100);
                let at_start = rows.len() < 100;
                self.older_pending = true;
                self.apply_history(rows, HistoryMode::Prepend, at_start);
            }
            Some(first) => {
                self.older_pending = true;
                self.app().set_loading_older(true);
                self.tg.send(Cmd::LoadOlder { chat, before: first.id });
            }
            None => self.app().set_loading_older(false),
        }
    }

    fn refresh_sync_status(&self) {
        let app = self.app();
        match self.open.and_then(|c| self.sync.get(&c)) {
            Some((done, total)) => {
                app.set_syncing(true);
                app.set_sync_status(ss(if *total > 0 {
                    format!("загрузка истории: {done} из {total}")
                } else {
                    "загрузка истории…".to_string()
                }));
            }
            None => {
                app.set_syncing(false);
                app.set_sync_status(ss(""));
            }
        }
    }

    fn scroll_to_latest(&mut self) {
        if self.detached
            && let Some(chat) = self.open
        {
            self.detached = false;
            self.older_pending = false;
            self.msgs.clear();
            self.shown.clear();
            self.msg_model.set_vec(Vec::new());
            self.app().set_history_start(false);
            self.tg.send(Cmd::OpenChat(chat));
        } else {
            self.scroll_bottom();
        }
    }

    fn goto_message(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        let row_id = self.row_of(id);
        if let Some(row) = self.shown.iter().position(|x| *x == row_id) {
            self.highlight = Some((id, Instant::now()));
            self.refresh_row(id);
            self.scroll_to(row, 1);
        } else {
            self.tg.send(Cmd::JumpTo { chat, id });
        }
    }

    // ───────────── отправка и действия ─────────────

    fn send(&mut self, text: String) {
        let Some(chat) = self.open else { return };
        let text = text.trim_end().to_string();
        if text.trim().is_empty() {
            return;
        }
        if let Some(id) = self.editing.take() {
            self.tg.send(Cmd::Edit { chat, id, text });
        } else {
            let reply_to = self.reply_to.take();
            if self.detached {
                self.scroll_to_latest();
            }
            self.tg.send(Cmd::Send { chat, text, reply_to });
        }
        self.drafts.remove(&chat);
        let app = self.app();
        app.set_draft(ss(""));
        app.set_reply_id(0);
        app.set_edit_id(0);
    }

    fn cancel_compose(&mut self) {
        let was_edit = self.editing.take().is_some();
        self.reply_to = None;
        let app = self.app();
        app.set_reply_id(0);
        app.set_edit_id(0);
        if was_edit {
            app.set_draft(ss(""));
        }
    }

    fn find(&self, id: i32) -> Option<&MsgRow> {
        self.msgs
            .binary_search_by_key(&id, |m| m.id)
            .ok()
            .map(|i| &self.msgs[i])
    }

    fn start_reply(&mut self, id: i32) {
        let Some(m) = self.find(id).cloned() else { return };
        self.editing = None;
        self.reply_to = Some(id);
        let app = self.app();
        app.set_edit_id(0);
        app.set_reply_id(id);
        app.set_reply_name(ss(if m.out { "Ответ себе".to_string() } else { format!("Ответ {}", m.sender_name) }));
        app.set_reply_text(ss(media_preview(&m)));
        app.set_focus_request(app.get_focus_request() + 1);
    }

    fn start_edit(&mut self, id: i32) {
        let target = if id < 0 {
            self.msgs
                .iter()
                .rev()
                .find(|m| m.out && m.deleted_at == 0 && !m.service)
                .cloned()
        } else {
            self.find(self.caption_id(id)).cloned()
        };
        let Some(m) = target else { return };
        if !m.out {
            return;
        }
        self.reply_to = None;
        self.editing = Some(m.id);
        let app = self.app();
        app.set_reply_id(0);
        app.set_edit_id(m.id);
        app.set_reply_text(ss(media_preview(&m)));
        app.set_draft(ss(&m.text));
        app.set_focus_request(app.get_focus_request() + 1);
    }

    fn delete(&mut self, id: i32, revoke: bool) {
        let Some(chat) = self.open else { return };
        let Some(m) = self.find(id).cloned() else { return };
        // Строка альбома удаляет весь альбом, как в Telegram.
        let ids = self.album_ids(id);
        if m.deleted_at != 0 {
            // Сообщение уже удалено на сервере — убираем только нашу копию.
            self.store.remove_messages(Some(chat), &ids);
            self.msgs.retain(|x| !ids.contains(&x.id));
            if m.grouped_id != 0 {
                self.rebuild_messages(None);
            } else {
                self.remove_row(id);
            }
            self.update_stats();
            return;
        }
        self.tg.send(Cmd::Delete { chat, ids, revoke });
    }

    fn copy_text(&self, id: i32) {
        let Some(m) = self.find(self.caption_id(id)) else { return };
        let text = if m.text.is_empty() { m.media_desc.clone() } else { m.text.clone() };
        match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            Ok(()) => self.toast("Текст скопирован", false),
            Err(e) => self.toast(format!("Не удалось скопировать: {e}"), true),
        }
    }

    fn start_forward(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        self.forward_from = chat;
        self.forward_ids = self.album_ids(id);
        self.fill_forward("");
        self.app().set_forward_open(true);
    }

    fn download(&mut self, id: i32, open: bool) {
        let Some(chat) = self.open else { return };
        self.downloading.insert((chat, id));
        self.refresh_row(id);
        self.tg.send(Cmd::Download { chat, id, open });
    }

    fn open_file(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        let Some(m) = self.find(id).cloned() else { return };
        // Анимированные и видеостикеры играют в ленте, кружок — тоже (по клику).
        if matches!(m.media_kind, MediaKind::AnimatedSticker | MediaKind::VideoSticker) {
            return;
        }
        if m.media_kind == MediaKind::Round {
            return self.voice_toggle(id);
        }
        // Фото и видео — во встроенном просмотрщике (листание, зум).
        if matches!(m.media_kind, MediaKind::Photo | MediaKind::Video) {
            return self.open_viewer(id);
        }
        if !m.media_path.is_empty() && Path::new(&m.media_path).exists() {
            open_path(&m.media_path);
            return;
        }
        // У видео в кэше только превью — качаем сам файл.
        if m.media_kind == MediaKind::Video {
            self.download(id, true);
            return;
        }
        // Фото, стикер, GIF, уже показанные в ленте, лежат в кэше.
        let cached = tg::media_cache_path(chat, id, m.media_kind);
        if m.media_kind.is_inline_image() && cached.exists() {
            open_path(&cached.to_string_lossy());
            return;
        }
        self.download(id, true);
    }

    // ───────────── просмотрщик ─────────────

    /// Фото и видео открытого чата по порядку — что листает просмотрщик.
    fn viewer_items(&self) -> Vec<i32> {
        self.msgs
            .iter()
            .filter(|m| self.visible(m) && matches!(m.media_kind, MediaKind::Photo | MediaKind::Video))
            .map(|m| m.id)
            .collect()
    }

    fn open_viewer(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        self.viewer = Some(Viewer { chat, id, ..Default::default() });
        self.app().set_viewer_open(true);
        self.viewer_show(id);
    }

    fn viewer_close(&mut self) {
        self.viewer_stop_video();
        // Декодированные снимки освобождаются вместе с состоянием.
        self.viewer = None;
        let app = self.app();
        app.set_viewer_open(false);
        app.set_viewer_image(Image::default());
    }

    fn viewer_step(&mut self, d: i32) {
        let Some(cur) = self.viewer.as_ref().map(|v| v.id) else { return };
        let items = self.viewer_items();
        let Some(i) = items.iter().position(|&x| x == cur) else { return };
        if let Some(&next) = items.get((i as i64 + d as i64).max(-1) as usize) {
            let _span = crate::perf::Span::new("viewer.step", next as usize);
            self.viewer_show(next);
        }
    }

    /// Показать `id`: из кэша просмотрщика — сразу чётко; иначе картинку ленты
    /// (растянутую), пока не придёт чёткая. Соседние снимки декодируются заранее.
    fn viewer_show(&mut self, id: i32) {
        let Some(m) = self.find(id).cloned() else { return };
        self.viewer_stop_video();
        let items = self.viewer_items();
        let i = items.iter().position(|&x| x == id).unwrap_or(0);
        let near = (i.checked_sub(1).map(|j| items[j]), items.get(i + 1).copied());
        let Some(v) = self.viewer.as_mut() else { return };
        v.id = id;
        v.near = near;
        let keep = |k: i32| k == id || Some(k) == near.0 || Some(k) == near.1;
        v.cache.retain(|k, _| keep(*k));
        v.pending.retain(|(k, _)| keep(*k));
        let sharp = v.cache.get(&id).map(|(img, _)| img.clone());
        v.shows += 1;
        v.sharp += sharp.is_some() as u32;
        let image = sharp.or_else(|| self.images.get(&(m.chat_id, id))).or_else(|| self.thumb_image(&m));
        let app = self.app();
        app.set_viewer_title(ss(format!(
            "{} · {}",
            if m.out { "Вы".to_string() } else { m.sender_name.clone() },
            fmt_full(m.date)
        )));
        app.set_viewer_counter(ss(if items.len() > 1 { format!("{} из {}", i + 1, items.len()) } else { String::new() }));
        app.set_viewer_caption(ss(&m.text));
        app.set_viewer_w(m.media_w.max(1));
        app.set_viewer_h(m.media_h.max(1));
        app.set_viewer_has_prev(near.0.is_some());
        app.set_viewer_has_next(near.1.is_some());
        app.set_viewer_video(m.media_kind == MediaKind::Video);
        app.set_viewer_id(id);
        app.set_viewer_duration(ss(video_dur(&m)));
        app.set_viewer_zoom(1.0);
        app.set_viewer_pan_x(0.0);
        app.set_viewer_pan_y(0.0);
        let has_image = image.is_some();
        app.set_viewer_loaded(has_image);
        app.set_viewer_image(image.unwrap_or_default());
        // Превью видео ещё не загружено лентой — просим его.
        if !has_image && m.media_kind == MediaKind::Video {
            self.request_image(id);
        }
        for k in [Some(id), near.1, near.0].into_iter().flatten() {
            self.viewer_request(k, 1.0);
        }
    }

    /// Сколько пикселей по длинной стороне нужно снимку при зуме `zoom`
    /// (1 — вписан в окно): не больше исходного размера.
    fn viewer_need(&self, m: &MsgRow, zoom: f32) -> u32 {
        let w = self.window.window();
        let (scale, size) = (w.scale_factor(), w.size());
        // Окно ещё не показано (размер не известен) — считаем по обычному окну.
        let (win_w, win_h) = if size.width < 200 || size.height < 200 {
            (1280.0, 800.0)
        } else {
            (size.width as f32 / scale, size.height as f32 / scale)
        };
        let caption = if m.text.is_empty() { VIEWER_BOTTOM } else { VIEWER_BOTTOM_CAPTION };
        let area_w = (win_w - 2.0 * VIEWER_SIDE).max(100.0);
        let area_h = (win_h - VIEWER_TOP - caption).max(100.0);
        let (iw, ih) = (m.media_w.max(1) as f32, m.media_h.max(1) as f32);
        // Как в Slint: пиксель снимка — логический пиксель, больше 1:1 не растягиваем.
        let fit = (area_w / iw).min(area_h / ih).min(1.0);
        let need = iw.max(ih) * fit * zoom * scale;
        (need.ceil() as u32).min(iw.max(ih) as u32).clamp(64, 4096)
    }

    /// Запросить снимок в нужном размере, если такого (или чётче) ещё нет.
    fn viewer_request(&mut self, id: i32, zoom: f32) {
        let Some(m) = self.find(id).cloned() else { return };
        // У видео пока — превью из ленты.
        if m.media_kind != MediaKind::Photo {
            return;
        }
        let need = self.viewer_need(&m, zoom);
        let demo = self.demo;
        let Some(v) = self.viewer.as_mut() else { return };
        if v.cache.get(&id).is_some_and(|(_, px)| *px as f32 >= need as f32 * 0.9)
            || v.pending.iter().any(|&(k, px)| k == id && px as f32 >= need as f32 * 0.9)
        {
            return;
        }
        v.pending.insert((id, need));
        let chat = v.chat;
        if demo {
            // В демо нет сети: «полный размер» — сам файл ленты.
            let sink = self.sink.clone();
            std::thread::spawn(move || {
                let _span = crate::perf::Span::new("viewer.decode", need as usize);
                let path = tg::media_cache_path(chat, id, MediaKind::Photo);
                if let Some(buf) = tg::decode_image(&path, need, false) {
                    sink.send(Event::ViewerImage { chat, id, buf, max: need });
                }
            });
        } else {
            self.tg.send(Cmd::LoadFull { chat, id, max: need });
        }
    }

    fn on_viewer_image(&mut self, chat: i64, id: i32, buf: SharedPixelBuffer<Rgba8Pixel>, max: u32) {
        let Some(v) = self.viewer.as_mut().filter(|v| v.chat == chat) else { return };
        v.pending.remove(&(id, max));
        // Пока декодировали, могли пролистать дальше — чужие не держим.
        if id != v.id && Some(id) != v.near.0 && Some(id) != v.near.1 {
            return;
        }
        if v.cache.get(&id).is_some_and(|(_, px)| *px >= max) {
            return;
        }
        let img = Image::from_rgba8(buf);
        v.cache.insert(id, (img.clone(), max));
        if v.id == id {
            let app = self.app();
            app.set_viewer_image(img);
            app.set_viewer_loaded(true);
        }
    }

    /// Зум изменился: чёткость — под новый размер (полное разрешение — только при зуме).
    fn viewer_zoomed(&mut self, zoom: f32) {
        if let Some(id) = self.viewer.as_ref().map(|v| v.id) {
            self.viewer_request(id, zoom);
        }
    }

    /// ▶ / пробел в просмотрщике: играет — пауза и обратно; иначе начать.
    fn viewer_play(&mut self) {
        let Some((chat, id)) = self.viewer.as_ref().map(|v| (v.chat, v.id)) else { return };
        if self.voice == Some((chat, id)) {
            return self.voice_toggle(id);
        }
        self.viewer_play_at(0.0);
    }

    /// Начать видео с доли `at`: файл есть — сразу, иначе — после скачивания.
    fn viewer_play_at(&mut self, at: f32) {
        let Some((chat, id)) = self.viewer.as_ref().map(|v| (v.chat, v.id)) else { return };
        let Some(m) = self.find(id).cloned() else { return };
        if m.media_kind != MediaKind::Video {
            return;
        }
        let cached = tg::video_file_path(chat, id);
        let path = if !m.media_path.is_empty() && Path::new(&m.media_path).exists() {
            Some(PathBuf::from(&m.media_path))
        } else {
            cached.exists().then_some(cached)
        };
        match path {
            Some(path) => self.viewer_start_video(id, path, at),
            None => {
                if let Some(v) = self.viewer.as_mut() {
                    v.waiting = Some((id, at));
                }
                self.app().set_viewer_progress(ss("Загрузка…"));
                self.tg.send(Cmd::LoadVideo { chat, id });
            }
        }
    }

    fn viewer_start_video(&mut self, id: i32, path: PathBuf, at: f32) {
        let Some(chat) = self.viewer.as_ref().map(|v| v.chat) else { return };
        let Some(m) = self.find(id).cloned() else { return };
        self.voice_stop();
        if let Some(v) = self.viewer.as_mut() {
            v.waiting = None;
        }
        // Кадры — в размер показа (вписаны в окно), не больше исходного.
        let need = self.viewer_need(&m, 1.0) as f32;
        let (iw, ih) = (m.media_w.max(1) as f32, m.media_h.max(1) as f32);
        let k = need / iw.max(ih);
        let (w, h) = (((iw * k) as u32).max(2), ((ih * k) as u32).max(2));
        self.voice = Some((chat, id));
        self.voice_playing = true;
        let dur = voice_secs_video(&m);
        let app = self.app();
        app.set_viewer_progress(ss(""));
        app.set_voice_id(id);
        app.set_voice_playing(true);
        app.set_voice_progress(at);
        app.set_voice_time(ss(format!("{} / {}", fmt_dur((dur as f32 * at) as u32), fmt_dur(dur))));
        let tempo = self.voice_tempo;
        self.player().send(crate::audio::Cmd::Tempo(tempo));
        let mode = crate::player::Mode::Viewer { w, h };
        let cmd = crate::player::Cmd::Play { key: (chat, id), path, at, dur_ms: dur * 1000, mode };
        self.video_player().send(cmd);
    }

    /// Перемотка видео в просмотрщике (щелчок по полосе).
    fn viewer_seek(&mut self, frac: f32) {
        let Some((chat, id)) = self.viewer.as_ref().map(|v| (v.chat, v.id)) else { return };
        if self.voice == Some((chat, id)) {
            self.app().set_voice_progress(frac);
            self.player().send(crate::audio::Cmd::Seek(frac));
        } else {
            self.viewer_play_at(frac);
        }
    }

    /// Кадр видео в просмотрщике.
    fn on_viewer_frame(&mut self, chat: i64, id: i32, buf: SharedPixelBuffer<Rgb8Pixel>, pos_ms: u32, dur_ms: u32) {
        let current = self.viewer.as_ref().is_some_and(|v| v.chat == chat && v.id == id);
        if !current || self.voice != Some((chat, id)) {
            return;
        }
        let app = self.app();
        app.set_viewer_frame(Image::from_rgb8(buf));
        app.set_viewer_live(true);
        app.set_voice_progress((pos_ms as f32 / dur_ms.max(1) as f32).min(1.0));
    }

    /// Ход скачивания видео — в просмотрщике.
    fn on_media_progress(&mut self, chat: i64, id: i32, done: u64, total: u64) {
        if self.viewer.as_ref().is_some_and(|v| v.chat == chat && v.waiting.is_some_and(|w| w.0 == id)) {
            let text = format!("{} из {}", tg::format_size(done as i64), tg::format_size(total as i64));
            self.app().set_viewer_progress(ss(text));
        }
    }

    fn on_video_file(&mut self, chat: i64, id: i32, path: Option<PathBuf>) {
        let waiting = self.viewer.as_ref().filter(|v| v.chat == chat && v.id == id).and_then(|v| v.waiting);
        let Some((_, at)) = waiting.filter(|w| w.0 == id) else { return };
        match path {
            Some(path) => self.viewer_start_video(id, path, at),
            None => {
                if let Some(v) = self.viewer.as_mut() {
                    v.waiting = None;
                }
                self.app().set_viewer_progress(ss(""));
                self.apply(Event::Error("Не удалось скачать видео".into()));
            }
        }
    }

    /// Уходим со снимка или закрываем просмотрщик — его видео останавливается.
    fn viewer_stop_video(&mut self) {
        let playing = self.viewer.as_ref().is_some_and(|v| self.voice == Some((v.chat, v.id)));
        if playing {
            self.voice_stop();
        }
        if let Some(v) = self.viewer.as_mut() {
            v.waiting = None;
        }
        let app = self.app();
        app.set_viewer_live(false);
        app.set_viewer_progress(ss(""));
    }

    /// Открыть текущий снимок во внешней программе: полный размер, если скачан.
    fn viewer_external(&mut self) {
        let Some((chat, id)) = self.viewer.as_ref().map(|v| (v.chat, v.id)) else { return };
        let Some(m) = self.find(id).cloned() else { return };
        if m.media_kind == MediaKind::Video {
            return self.viewer_play();
        }
        let full = tg::full_photo_path(chat, id);
        let path = if full.exists() { full } else { tg::media_cache_path(chat, id, MediaKind::Photo) };
        if path.exists() {
            open_path(&path.to_string_lossy());
        } else {
            self.download(id, true);
        }
    }

    // ───────────── правые панели ─────────────

    fn close_right_panels(&self) {
        let app = self.app();
        app.set_picker_open(false);
        app.set_profile_open(false);
        app.set_search_open(false);
    }

    fn toggle_picker(&mut self) {
        let open = !self.app().get_picker_open();
        self.close_right_panels();
        self.app().set_picker_open(open);
        if open {
            if self.app().get_emoji_rows().row_count() == 0 {
                self.rebuild_emoji_rows();
            }
            if !self.picker_requested && !self.demo {
                self.picker_requested = true;
                self.app().set_picker_loading(true);
                self.tg.send(Cmd::LoadPicker);
            }
        }
    }

    fn rebuild_emoji_rows(&mut self) {
        let mut sections: Vec<(String, Vec<String>)> = Vec::new();
        if !self.settings.recent_emoji.is_empty() {
            sections.push(("Недавние".into(), self.settings.recent_emoji.clone()));
        }
        for (title, list) in EMOJI {
            sections.push((title.to_string(), list.split_whitespace().map(str::to_string).collect()));
        }
        let mut rows = Vec::new();
        self.emoji_cells.clear();
        self.emoji_pos.clear();
        for (title, items) in sections {
            for (i, chunk) in items.chunks(8).enumerate() {
                let row = self.emoji_cells.len();
                let cells: Vec<EmojiCell> = chunk
                    .iter()
                    .enumerate()
                    .map(|(col, e)| {
                        self.emoji_pos.entry(e.clone()).or_default().push((row, col));
                        let img = self.emoji_imgs.get(&(e.clone(), emoji::SMALL)).cloned();
                        if img.is_none() {
                            self.emoji.request(e, emoji::SMALL);
                        }
                        EmojiCell { e: ss(e), loaded: img.is_some(), img: img.unwrap_or_default() }
                    })
                    .collect();
                let model = Rc::new(VecModel::from(cells));
                self.emoji_cells.push(model.clone());
                rows.push(EmojiRow {
                    title: ss(if i == 0 { title.as_str() } else { "" }),
                    items: ModelRc::from(model),
                });
            }
        }
        self.app().set_emoji_rows(ModelRc::new(VecModel::from(rows)));
    }

    /// Картинка эмодзи загрузилась (или её нет — `None`).
    fn on_emoji(&mut self, e: String, size: u32, buf: Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>) {
        if let Some(buf) = buf {
            let img = Image::from_rgba8(buf);
            self.emoji_imgs.insert((e.clone(), size), img.clone());
            if size == emoji::SMALL
                && let Some(pos) = self.emoji_pos.get(&e)
            {
                for &(row, col) in pos {
                    if let Some(model) = self.emoji_cells.get(row) {
                        model.set_row_data(
                            col,
                            EmojiCell { e: ss(&e), img: img.clone(), loaded: true },
                        );
                    }
                }
            }
        }
        let waiting = self.emoji_wait.borrow_mut().remove(&(e, size)).unwrap_or_default();
        for (chat, id) in waiting {
            if (chat, id) == QUICK_KEY {
                self.refresh_quick_reactions();
            } else if self.open == Some(chat) {
                self.refresh_row(id);
            }
        }
    }

    /// Картинка эмодзи из кэша; если её ещё нет — запрос загрузки.
    fn emoji_image(&self, e: &str, size: u32, msg: (i64, i32)) -> Option<Image> {
        let key = (e.to_string(), size);
        if let Some(img) = self.emoji_imgs.get(&key) {
            return Some(img.clone());
        }
        self.emoji.request(e, size);
        self.emoji_wait.borrow_mut().entry(key).or_default().insert(msg);
        None
    }

    /// Разбивает текст на слова и эмодзи-картинки. `None` — эмодзи нет.
    /// Блоки текста: обычный текст, цитаты, код. Абзацы — `StyledText` (стили,
    /// ссылки, спойлеры), строки с эмодзи-картинками — сегментами по словам.
    /// Второе значение — есть закрытые спойлеры (щелчок по сообщению их откроет).
    fn text_blocks(&self, m: &MsgRow) -> (Vec<TextBlock>, bool) {
        use crate::format::{self, BlockKind};
        let _span = crate::perf::Span::new("feed.format", m.text.len());
        let revealed = self.revealed.contains(&(m.chat_id, m.id));
        let hide = if m.out { "#ffffffb0" } else { "#ffffff80" };
        // Длинный текст — без эмодзи-картинок (по слову на элемент это дорого).
        let images = m.text.len() <= 2000;
        let parsed = format::blocks(&m.text, &m.entities);
        let spoiler = !revealed && format::has_spoiler(&parsed);
        let blocks = parsed
            .into_iter()
            .map(|b| {
                let pieces = if b.kind == BlockKind::Pre {
                    vec![TextPiece { text: format::styled(&b.text, &[], true, hide), ..Default::default() }]
                } else {
                    self.text_pieces(m, &b, revealed, hide, images)
                };
                TextBlock {
                    kind: match b.kind {
                        BlockKind::Text => 0,
                        BlockKind::Quote => 1,
                        BlockKind::Pre => 2,
                    },
                    lang: ss(&b.lang),
                    pieces: ModelRc::new(VecModel::from(pieces)),
                }
            })
            .collect();
        (blocks, spoiler)
    }

    /// Куски блока: подряд идущие строки без эмодзи — один `StyledText`,
    /// строка с эмодзи — сегменты (слова и картинки).
    fn text_pieces(
        &self,
        m: &MsgRow,
        b: &crate::format::Block,
        revealed: bool,
        hide: &str,
        images: bool,
    ) -> Vec<TextPiece> {
        use crate::format::{clip, styled};
        use unicode_segmentation::UnicodeSegmentation;
        let mut out = Vec::new();
        let mut run: Option<usize> = None;
        let mut start: usize = 0;
        let flush_run = |out: &mut Vec<TextPiece>, from: usize, to: usize| {
            let spans = clip(&b.spans, from, to);
            out.push(TextPiece { text: styled(&b.text[from..to], &spans, revealed, hide), ..Default::default() });
        };
        for line in b.text.split('\n') {
            let end = start + line.len();
            if images && line.graphemes(true).any(emoji::is_emoji) {
                if let Some(from) = run.take() {
                    flush_run(&mut out, from, start.saturating_sub(1).max(from));
                }
                out.push(self.emoji_piece(m, b, start, end, revealed, hide));
            } else if run.is_none() {
                run = Some(start);
            }
            start = end + 1;
        }
        if let Some(from) = run {
            flush_run(&mut out, from, b.text.len());
        }
        out
    }

    /// Строка с эмодзи-картинками: слова (со своими стилями) и картинки.
    fn emoji_piece(
        &self,
        m: &MsgRow,
        b: &crate::format::Block,
        from: usize,
        to: usize,
        revealed: bool,
        hide: &str,
    ) -> TextPiece {
        use crate::format::{Style, clip, styled};
        use unicode_segmentation::UnicodeSegmentation;
        let key = (m.chat_id, m.id);
        let mut segs: Vec<Seg> = Vec::new();
        let mut word: Option<usize> = None;
        let push_word = |segs: &mut Vec<Seg>, ws: usize, we: usize| {
            if ws >= we {
                return;
            }
            let text = &b.text[ws..we];
            let spans = clip(&b.spans, ws, we);
            if spans.is_empty() {
                segs.push(Seg { text: ss(text), ..Default::default() });
            } else {
                // Пробел в конце StyledText не входит в его ширину — отдельным сегментом.
                let word = text.trim_end_matches(' ');
                let spans = clip(&spans, 0, word.len());
                segs.push(Seg { text: ss(word), styled: true, st: styled(word, &spans, revealed, hide), ..Default::default() });
                if word.len() < text.len() {
                    segs.push(Seg { text: ss(" "), ..Default::default() });
                }
            }
        };
        for (gi, g) in b.text[from..to].grapheme_indices(true) {
            let at = from + gi;
            if emoji::is_emoji(g) {
                if let Some(ws) = word.take() {
                    push_word(&mut segs, ws, at);
                }
                let hidden = !revealed
                    && b.spans.iter().any(|s| s.style == Style::Spoiler && s.start <= at && s.end > at);
                if hidden {
                    segs.push(Seg { text: ss("▒▒"), ..Default::default() });
                } else {
                    let img = self.emoji_image(g, emoji::SMALL, key);
                    segs.push(Seg { text: ss(g), emoji: true, loaded: img.is_some(), img: img.unwrap_or_default(), ..Default::default() });
                }
            } else if g == " " {
                let ws = word.take().unwrap_or(at);
                push_word(&mut segs, ws, at + 1);
            } else if word.is_none() {
                word = Some(at);
            }
        }
        if let Some(ws) = word {
            push_word(&mut segs, ws, to);
        }
        if segs.is_empty() {
            segs.push(Seg { text: ss(" "), ..Default::default() });
        }
        let w: f32 = segs.iter().map(|s| if s.emoji { 20.0 } else { text_width(&s.text) }).sum();
        TextPiece { emoji: true, segs: ModelRc::new(VecModel::from(segs)), w: w + 2.0, ..Default::default() }
    }

    /// Щелчок по ссылке в тексте: адрес — в браузере, хэштег — поиск по чату,
    /// команда бота — в поле ввода, упоминание — чат (если он есть в списке).
    fn text_link(&mut self, url: &str) {
        if let Some(tag) = url.strip_prefix("tg-hashtag:") {
            let app = self.app();
            app.set_search_all(false);
            app.set_search_query(ss(tag));
            app.set_search_open(true);
            self.search(tag.to_string());
        } else if let Some(cmd) = url.strip_prefix("tg-cmd:") {
            let app = self.app();
            app.set_draft(ss(format!("{cmd} ")));
            app.set_focus_request(app.get_focus_request() + 1);
        } else if let Some(name) = url.strip_prefix("tg-mention:") {
            if self.demo {
                self.toast(format!("@{name}: в демо нет сети"), false);
            } else {
                self.tg.send(Cmd::ResolveUsername(name.to_string()));
            }
        } else if let Some(id) = url.strip_prefix("tg-user:").and_then(|x| x.parse::<i64>().ok()) {
            self.open_peer(id, String::new());
        } else if ["https://", "http://", "mailto:", "tel:"].iter().any(|p| url.starts_with(p)) {
            open_path(url);
        }
    }

    /// Открыть чат по id из ссылки: если он есть в списке чатов.
    fn open_peer(&mut self, chat: i64, name: String) {
        if self.chats.contains_key(&chat) {
            self.open_chat(chat, None);
        } else {
            let who = if name.is_empty() { "Этот чат".to_string() } else { format!("@{name}") };
            self.toast(format!("{who} — не в списке ваших чатов"), false);
        }
    }

    /// Реакции сообщения для ленты.
    fn reaction_chips(&self, m: &MsgRow) -> Vec<ReactionChip> {
        crate::reactions::chips(&m.reactions)
            .into_iter()
            .map(|c| {
                let img = c.key.starts_with("e:").then(|| self.emoji_image(&c.emoji, emoji::SMALL, (m.chat_id, m.id))).flatten();
                ReactionChip {
                    key: ss(&c.key),
                    emoji: ss(&c.emoji),
                    loaded: img.is_some(),
                    img: img.unwrap_or_default(),
                    count: ss(crate::reactions::short_count(c.count)),
                    chosen: c.chosen,
                }
            })
            .collect()
    }

    /// Поставить или снять свою реакцию: в ленте — сразу, сервер потом уточнит счётчики.
    fn react(&mut self, id: i32, key: String) {
        let Some(chat) = self.open else { return };
        if key == "paid" {
            // Платные реакции — это звёзды, то есть деньги: только в официальном приложении.
            return self.toast("Платные реакции ставятся в официальном приложении", false);
        }
        let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) else { return };
        let Some((blob, send)) = crate::reactions::toggle(&self.msgs[i].reactions, &key) else { return };
        self.msgs[i].reactions = blob;
        self.refresh_row(id);
        if !self.demo {
            self.tg.send(Cmd::React { chat, id, key: send.map(|_| key) });
        }
    }

    fn on_reactions(&mut self, chat: i64, id: i32, blob: Vec<u8>) {
        if self.open != Some(chat) {
            return;
        }
        if let Ok(i) = self.msgs.binary_search_by_key(&id, |m| m.id) {
            self.msgs[i].reactions = blob;
            self.refresh_row(id);
        }
    }

    fn set_quick_reactions(&mut self, list: Vec<String>) {
        self.quick_reactions = list;
        self.refresh_quick_reactions();
    }

    /// Панель быстрых реакций (картинки, которые ещё грузятся, — потом обновят её).
    fn refresh_quick_reactions(&self) {
        let chips: Vec<ReactionChip> = self
            .quick_reactions
            .iter()
            .take(QUICK_COUNT)
            .map(|e| {
                let img = self.emoji_image(e, emoji::BIG, QUICK_KEY);
                ReactionChip {
                    key: ss(format!("e:{e}")),
                    emoji: ss(e),
                    loaded: img.is_some(),
                    img: img.unwrap_or_default(),
                    ..Default::default()
                }
            })
            .collect();
        self.app().set_quick_reactions(ModelRc::new(VecModel::from(chips)));
    }

    /// Открыть спойлеры сообщения.
    fn reveal_spoiler(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        let target = self.caption_id(id);
        if self.revealed.insert((chat, target)) {
            self.refresh_row(id);
        }
    }

    fn rich_lines(&self, m: &MsgRow, jumbo: bool) -> Option<Vec<RichLine>> {
        use unicode_segmentation::UnicodeSegmentation;
        if m.text.is_empty() || m.text.len() > 2000 || !m.text.graphemes(true).any(emoji::is_emoji) {
            return None;
        }
        let size = if jumbo { emoji::BIG } else { emoji::SMALL };
        let key = (m.chat_id, m.id);
        let mut lines = Vec::new();
        for line in m.text.split('\n') {
            let mut segs: Vec<Seg> = Vec::new();
            let mut cur = String::new();
            let flush = |cur: &mut String, segs: &mut Vec<Seg>| {
                if !cur.is_empty() {
                    segs.push(Seg { text: ss(&*cur), ..Default::default() });
                    cur.clear();
                }
            };
            for g in line.graphemes(true) {
                if emoji::is_emoji(g) {
                    flush(&mut cur, &mut segs);
                    let img = self.emoji_image(g, size, key);
                    segs.push(Seg {
                        text: ss(g),
                        emoji: true,
                        loaded: img.is_some(),
                        img: img.unwrap_or_default(),
                        ..Default::default()
                    });
                } else if g == " " {
                    if !jumbo {
                        cur.push(' ');
                        flush(&mut cur, &mut segs);
                    }
                } else {
                    cur.push_str(g);
                }
            }
            flush(&mut cur, &mut segs);
            if segs.is_empty() {
                segs.push(Seg { text: ss(" "), ..Default::default() });
            }
            let w: f32 = segs
                .iter()
                .map(|s| if s.emoji { 20.0 } else { text_width(&s.text) })
                .sum();
            lines.push(RichLine { segs: ModelRc::new(VecModel::from(segs)), w: w + 2.0 });
        }
        Some(lines)
    }

    fn insert_emoji(&mut self, e: String) {
        let app = self.app();
        let mut draft = app.get_draft().to_string();
        draft.push_str(&e);
        app.set_draft(ss(draft));
        app.set_focus_request(app.get_focus_request() + 1);
        let recent = &mut self.settings.recent_emoji;
        recent.retain(|x| *x != e);
        recent.insert(0, e);
        recent.truncate(16);
        self.settings.save();
    }

    fn apply_picker_sections(&mut self, sections: Vec<(String, bool, Vec<usize>)>) {
        self.app().set_picker_loading(false);
        self.sticker_cells.clear();
        self.gif_cells.clear();
        self.pick_pos.clear();
        let mut sticker_rows = Vec::new();
        let mut gif_rows = Vec::new();
        for (title, gif, idxs) in sections {
            let per_row = if gif { 2 } else { 4 };
            for (i, chunk) in idxs.chunks(per_row).enumerate() {
                let cells = Rc::new(VecModel::from(
                    chunk
                        .iter()
                        .map(|&idx| PickCell { idx: idx as i32, img: Image::default(), loaded: false })
                        .collect::<Vec<_>>(),
                ));
                let store = if gif { &mut self.gif_cells } else { &mut self.sticker_cells };
                for (col, &idx) in chunk.iter().enumerate() {
                    self.pick_pos.insert(idx, (gif, store.len(), col));
                }
                store.push(cells.clone());
                let row = PickRow {
                    title: ss(if i == 0 && !gif { title.as_str() } else { "" }),
                    gif,
                    items: ModelRc::from(cells),
                };
                if gif { gif_rows.push(row) } else { sticker_rows.push(row) }
            }
        }
        let app = self.app();
        app.set_sticker_rows(ModelRc::new(VecModel::from(sticker_rows)));
        app.set_gif_rows(ModelRc::new(VecModel::from(gif_rows)));
    }

    fn open_profile(&mut self) {
        let Some(chat) = self.open else { return };
        let open = !self.app().get_profile_open();
        self.close_right_panels();
        let app = self.app();
        app.set_profile_open(open);
        if open {
            app.set_profile_phone(ss(""));
            app.set_profile_username(ss(""));
            app.set_profile_about(ss(""));
            app.set_profile_members(ss(""));
            app.set_profile_muted(self.chats.get(&chat).is_some_and(|c| c.muted));
            self.tg.send(Cmd::LoadProfile(chat));
        }
    }

    fn show_versions(&mut self, id: i32) {
        let Some(chat) = self.open else { return };
        let id = self.caption_id(id);
        let Some(m) = self.find(id).cloned() else { return };
        let mut items: Vec<VersionItem> = self
            .store
            .edits(chat, id)
            .into_iter()
            .enumerate()
            .map(|(i, e)| VersionItem {
                label: ss(format!("Версия {} · {}", i + 1, fmt_full(e.date))),
                text: ss(if e.text.is_empty() { e.media_desc } else { e.text }),
                current: false,
            })
            .collect();
        items.push(VersionItem {
            label: ss(format!(
                "Текущая · {}",
                fmt_full(if m.edit_date != 0 { m.edit_date } else { m.date })
            )),
            text: ss(&m.text),
            current: true,
        });
        let app = self.app();
        app.set_versions_title(ss(format!("История изменений ({})", items.len() - 1)));
        app.set_versions(ModelRc::new(VecModel::from(items)));
        app.set_versions_open(true);
    }

    fn typing(&mut self) {
        let Some(chat) = self.open else { return };
        if self.last_typing.elapsed() > Duration::from_secs(4) && self.editing.is_none() {
            self.last_typing = Instant::now();
            self.tg.send(Cmd::Typing(chat));
        }
    }

    fn attach(&mut self) {
        let Some(chat) = self.open else { return };
        let reply_to = self.reply_to.take();
        self.app().set_reply_id(0);
        let tg = self.tg.clone();
        std::thread::spawn(move || {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("Отправить файлы")
                .pick_files()
                && !paths.is_empty()
            {
                tg.send(Cmd::SendFiles {
                    chat,
                    paths,
                    caption: String::new(),
                    reply_to,
                });
            }
        });
    }

    // ───────────── поиск и журнал удалённых ─────────────

    fn search_item(&self, m: &MsgRow) -> SearchItem {
        let chat_name = self.chats.get(&m.chat_id).map(|c| c.name.clone()).unwrap_or_default();
        let who = if m.out { "Вы".to_string() } else { m.sender_name.clone() };
        let title = if chat_name.is_empty() || chat_name == who {
            who
        } else if who.is_empty() {
            chat_name
        } else {
            format!("{chat_name} · {who}")
        };
        SearchItem {
            chat_id: ss(m.chat_id.to_string()),
            msg_id: m.id,
            title: ss(title),
            text: ss(one_line(&if m.text.is_empty() { tg::preview_text(m, ChatKind::User) } else { m.text.clone() }, 300)),
            time: ss(if m.deleted_at != 0 {
                format!("удалено {}", fmt_short(m.deleted_at))
            } else {
                fmt_full(m.date)
            }),
            deleted: m.deleted_at != 0,
        }
    }

    fn show_search(&self, rows: &[MsgRow]) {
        let items: Vec<SearchItem> = rows.iter().map(|m| self.search_item(m)).collect();
        self.app().set_search_status(ss(format!("Найдено: {}", items.len())));
        self.search_model.set_vec(items);
    }

    fn search(&mut self, q: String) {
        let q = q.trim().to_string();
        if q.is_empty() {
            self.search_model.set_vec(Vec::new());
            self.app().set_search_status(ss(""));
            return;
        }
        let _span = crate::perf::Span::new("search.local", 0);
        if self.app().get_search_all() {
            let rows = self.store.search(None, &q, 300);
            self.show_search(&rows);
        } else if let Some(chat) = self.open {
            let rows = self.store.search(Some(chat), &q, 200);
            self.show_search(&rows);
            self.local_search = rows;
            self.app().set_search_status(ss("Ищем на сервере…"));
            self.tg.send(Cmd::SearchServer { chat, query: q });
        }
    }

    fn show_deleted_log(&self) {
        let rows = self.store.deleted_log(1000);
        let items: Vec<SearchItem> = rows.iter().map(|m| self.search_item(m)).collect();
        let app = self.app();
        app.set_deleted_items(ModelRc::new(VecModel::from(items)));
        app.set_deleted_open(true);
    }
}

/// Эмодзи для панели (по категориям, как в Telegram).
const EMOJI: &[(&str, &str)] = &[
    ("Смайлы и люди", "😀 😃 😄 😁 😆 😅 🤣 😂 🙂 🙃 🫠 😉 😊 😇 🥰 😍 🤩 😘 😗 😚 😙 🥲 😋 😛 😜 🤪 😝 🤑 🤗 🤭 🫢 🤫 🤔 🫡 🤐 🤨 😐 😑 😶 😏 😒 🙄 😬 😮‍💨 🤥 😌 😔 😪 🤤 😴 😷 🤒 🤕 🤢 🤮 🥵 🥶 🥴 😵 🤯 🤠 🥳 🥸 😎 🤓 🧐 😕 😟 🙁 😮 😯 😲 😳 🥺 🥹 😦 😧 😨 😰 😥 😢 😭 😱 😖 😣 😞 😓 😩 😫 🥱 😤 😡 😠 🤬 😈 👿 💀 ☠️ 💩 🤡 👹 👻 👽 🤖 😺 😸 😹 😻 😼 😽 🙀 😿 😾"),
    ("Жесты", "👋 🤚 🖐️ ✋ 🖖 👌 🤌 🤏 ✌️ 🤞 🫰 🤟 🤘 🤙 👈 👉 👆 🖕 👇 ☝️ 🫵 👍 👎 ✊ 👊 🤛 🤜 👏 🙌 🫶 👐 🤲 🤝 🙏 ✍️ 💅 🤳 💪 🦾 🧠 👀 👁️ 👅 👄 🫦"),
    ("Сердца", "❤️ 🧡 💛 💚 💙 💜 🖤 🤍 🤎 💔 ❤️‍🔥 ❤️‍🩹 ❣️ 💕 💞 💓 💗 💖 💘 💝 💟 💯 💢 💥 💫 💦 💨 🕳️ 💬 💭 💤"),
    ("Животные и природа", "🐶 🐱 🐭 🐹 🐰 🦊 🐻 🐼 🐨 🐯 🦁 🐮 🐷 🐸 🐵 🙈 🙉 🙊 🐔 🐧 🐦 🐤 🦆 🦅 🦉 🦇 🐺 🐗 🐴 🦄 🐝 🐛 🦋 🐌 🐞 🐢 🐍 🦖 🐙 🦑 🦀 🐠 🐬 🐳 🦈 🐊 🐘 🦒 🐈 🐕 🌵 🎄 🌲 🌴 🌱 🍀 🍁 🍄 🌷 🌹 🥀 🌺 🌸 🌼 🌻 🌞 🌝 🌚 🌙 ⭐ 🌟 ✨ ⚡ 🔥 🌈 ☀️ ⛅ ☁️ 🌧️ ⛈️ ❄️ ☃️ 💧 🌊"),
    ("Еда", "🍏 🍎 🍐 🍊 🍋 🍌 🍉 🍇 🍓 🫐 🍒 🍑 🥭 🍍 🥥 🥝 🍅 🥑 🍆 🥔 🥕 🌽 🌶️ 🥒 🥦 🧄 🧅 🍞 🥐 🥖 🧀 🥚 🍳 🥞 🥓 🍗 🍖 🌭 🍔 🍟 🍕 🥪 🌮 🌯 🥗 🍝 🍜 🍣 🍱 🍤 🍙 🍚 🍰 🎂 🍩 🍪 🍫 🍬 🍭 🍯 🍿 ☕ 🍵 🧃 🥤 🧋 🍺 🍻 🥂 🍷 🥃 🍸 🍹 🍾"),
    ("Активности", "⚽ 🏀 🏈 ⚾ 🎾 🏐 🏉 🎱 🏓 🏸 🥊 🥋 ⛳ 🎣 🎽 🛹 ⛸️ 🎿 🏆 🥇 🥈 🥉 🏅 🎖️ 🎮 🕹️ 🎲 ♟️ 🎯 🎳 🎰 🧩 🎨 🎬 🎤 🎧 🎼 🎹 🥁 🎷 🎺 🎸 🎻"),
    ("Путешествия и предметы", "🚗 🚕 🚙 🚌 🏎️ 🚓 🚑 🚒 🚚 🚜 🛵 🏍️ 🚲 ✈️ 🚀 🛸 🚁 ⛵ 🚢 🗺️ 🏠 🏡 🏢 🏰 🗽 🗼 ⛺ 🌋 🏖️ 🏝️ ⌚ 📱 💻 ⌨️ 🖥️ 🖨️ 🖱️ 💾 📷 📸 🎥 📺 📻 ⏰ 🔋 🔌 💡 🔦 🕯️ 💸 💵 💰 💳 💎 ⚖️ 🔧 🔨 ⚙️ 🔫 💣 🔪 🛡️ 🔮 💊 💉 🧬 🦠 🧹 🛒 🎁 🎈 🎉 🎊 ✉️ 📦 📝 📌 📎 ✂️ 🔒 🔑"),
    ("Символы", "✅ ☑️ ✔️ ❌ ❎ ➕ ➖ ➗ ✖️ ♾️ ‼️ ⁉️ ❓ ❔ ❗ ❕ 〰️ ⚠️ 🚫 ⛔ 📛 🔞 💯 🆗 🆕 🆒 🆓 🔝 🔙 🔜 ▶️ ⏸️ ⏹️ ⏺️ ⏭️ ⏮️ 🔀 🔁 🔂 🔼 🔽 ➡️ ⬅️ ⬆️ ⬇️ ↗️ ↘️ ↙️ ↖️ 🔄 🎵 🎶 💲 ©️ ®️ ™️ 🔴 🟠 🟡 🟢 🔵 🟣 ⚫ ⚪ 🟥 🟧 🟨 🟩 🟦 🟪 ⬛ ⬜"),
];
