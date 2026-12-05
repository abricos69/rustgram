//! Настройки приложения: хранятся в JSON в папке данных пользователя.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Портативная папка с данными: `data` рядом с .exe
/// (сессия, база сообщений, настройки, кэш медиа).
pub fn data_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let base = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = base.join("data");
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

fn sub_dir(name: &str) -> PathBuf {
    let dir = data_dir().join(name);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Кэш фото и стикеров, показываемых прямо в чате.
pub fn media_dir() -> PathBuf {
    sub_dir("media")
}

/// Кэш аватарок.
pub fn avatar_dir() -> PathBuf {
    sub_dir("avatars")
}

/// Куда сохраняются скачанные файлы.
pub fn downloads_dir() -> PathBuf {
    sub_dir("downloads")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GhostSettings {
    /// Главный переключатель режима призрака.
    pub enabled: bool,
    /// Не отправлять отметки о прочтении.
    pub no_read: bool,
    /// Не показывать «в сети» (после любых действий отправляется статус «не в сети»).
    pub no_online: bool,
    /// Не отправлять статус «печатает…».
    pub no_typing: bool,
    /// Помечать чат прочитанным, когда сам отправляешь в него сообщение.
    pub read_on_send: bool,
}

impl Default for GhostSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            no_read: true,
            no_online: true,
            no_typing: true,
            read_on_send: false,
        }
    }
}

impl GhostSettings {
    pub fn block_read(&self) -> bool {
        self.enabled && self.no_read
    }
    pub fn block_online(&self) -> bool {
        self.enabled && self.no_online
    }
    pub fn block_typing(&self) -> bool {
        self.enabled && self.no_typing
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub api_id: i32,
    pub api_hash: String,
    pub ghost: GhostSettings,
    /// Сохранять сообщения, которые удалили собеседники.
    pub save_deleted: bool,
    /// Сохранять предыдущие версии отредактированных сообщений.
    pub save_edits: bool,
    /// Показывать удалённые сообщения в ленте чата.
    pub show_deleted: bool,
    /// Автоматически загружать фото в открытом чате.
    pub auto_photos: bool,
    /// Проигрывать GIF в ленте сразу (иначе — по клику).
    pub autoplay_gifs: bool,
    /// Рисовать интерфейс видеокартой (OpenGL). По умолчанию — процессором:
    /// так клиент запускается быстрее и занимает на ~70 МБ меньше памяти.
    pub gpu: bool,
    /// Базовый размер шрифта.
    pub font_size: f32,
    /// Недавно использованные эмодзи (для панели).
    pub recent_emoji: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            api_id: 0,
            api_hash: String::new(),
            ghost: GhostSettings::default(),
            save_deleted: true,
            save_edits: true,
            show_deleted: true,
            auto_photos: true,
            autoplay_gifs: true,
            gpu: false,
            font_size: 15.0,
            recent_emoji: Vec::new(),
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let tmp = Self::path().with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, Self::path());
            }
        }
    }

    pub fn has_api(&self) -> bool {
        self.api_id != 0 && !self.api_hash.trim().is_empty()
    }
}
