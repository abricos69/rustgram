//! Эмодзи в стиле Telegram (Apple): картинки подгружаются с web.telegram.org —
//! тем же способом, что и в Telegram Web, — и кешируются в `data/emoji`.
//! Пока картинки нет, интерфейс показывает системный глиф.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Размер для панели и текста сообщений.
pub const SMALL: u32 = 64;
/// Размер для «больших» эмодзи (сообщение только из эмодзи).
pub const BIG: u32 = 160;

/// Код эмодзи в имени файла: кодовые точки в hex через «-».
pub fn code_of(e: &str) -> String {
    e.chars()
        .map(|c| format!("{:x}", c as u32))
        .collect::<Vec<_>>()
        .join("-")
}

/// Варианты имени: в наборах эмодзи FE0F то есть, то нет.
fn candidates(code: &str) -> Vec<String> {
    let mut v = vec![code.to_string()];
    let no_fe0f = code
        .split('-')
        .filter(|p| *p != "fe0f")
        .collect::<Vec<_>>()
        .join("-");
    if no_fe0f != code && !no_fe0f.is_empty() {
        v.push(no_fe0f);
    }
    if !code.contains('-') {
        v.push(format!("{code}-fe0f"));
    }
    v
}

fn dir(size: u32) -> PathBuf {
    let d = crate::config::data_dir().join("emoji").join(size.to_string());
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Это эмодзи (одна графема)?
pub fn is_emoji(g: &str) -> bool {
    emojis::get(g).is_some()
}

type Done = dyn Fn(String, u32, Option<SharedPixelBuffer<Rgba8Pixel>>) + Send + Sync;

pub struct EmojiLoader {
    tx: mpsc::Sender<(String, u32)>,
    requested: Mutex<HashSet<(String, u32)>>,
}

impl EmojiLoader {
    /// `done` вызывается из фонового потока для каждого запроса
    /// (`None` — у эмодзи нет картинки).
    pub fn new(done: Arc<Done>) -> Self {
        let (tx, rx) = mpsc::channel::<(String, u32)>();
        let rx = Arc::new(Mutex::new(rx));
        let agent: ureq::Agent = ureq::config::Config::builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .build(),
            )
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        for i in 0..6 {
            let rx = rx.clone();
            let done = done.clone();
            let agent = agent.clone();
            let _ = std::thread::Builder::new()
                .name(format!("emoji-{i}"))
                .spawn(move || {
                    loop {
                        let job = { rx.lock().ok().and_then(|r| r.recv().ok()) };
                        let Some((emoji, size)) = job else { break };
                        let buf = load(&agent, &emoji, size);
                        done(emoji, size, buf);
                    }
                });
        }
        Self { tx, requested: Mutex::new(HashSet::new()) }
    }

    /// Запросить картинку (повторные запросы игнорируются).
    pub fn request(&self, emoji: &str, size: u32) {
        let key = (emoji.to_string(), size);
        if self.requested.lock().is_ok_and(|mut r| r.insert(key.clone())) {
            let _ = self.tx.send(key);
        }
    }
}

fn load(agent: &ureq::Agent, emoji: &str, size: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let code = code_of(emoji);
    let d = dir(size);
    let file = d.join(format!("{code}.png"));
    let missing = d.join(format!("{code}.none"));
    if !file.exists() {
        if missing.exists() {
            return None;
        }
        let folder = if size >= BIG { "img-apple-160" } else { "img-apple-64" };
        let mut bytes = None;
        for c in candidates(&code) {
            let url = format!("https://web.telegram.org/a/{folder}/{c}.png");
            match agent.get(&url).call() {
                Ok(mut resp) => {
                    if let Ok(b) = resp.body_mut().read_to_vec() {
                        bytes = Some(b);
                        break;
                    }
                }
                // Сеть недоступна — не запоминаем, попробуем при следующем запуске.
                Err(
                    e @ (ureq::Error::Io(_)
                    | ureq::Error::Timeout(_)
                    | ureq::Error::HostNotFound
                    | ureq::Error::ConnectionFailed),
                ) => {
                    log::warn!("emoji {code}: {e}");
                    return None;
                }
                // 404, редирект и т.п. — такой картинки нет, пробуем следующий вариант.
                Err(_) => continue,
            }
        }
        match bytes {
            Some(b) => {
                let tmp = file.with_extension("part");
                if std::fs::write(&tmp, &b).is_ok() {
                    let _ = std::fs::rename(&tmp, &file);
                }
            }
            None => {
                let _ = std::fs::write(&missing, b"");
                return None;
            }
        }
    }
    let img = image::open(&file).ok()?.to_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}
