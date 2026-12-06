//! Rustgram — быстрый Telegram-клиент для ПК на Rust + Slint.
//!
//! * режим призрака (без «прочитано», «в сети», «печатает…»);
//! * сохранение удалённых сообщений и истории правок;
//! * «прочитать всё» одним нажатием.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod album;
mod anim;
mod audio;
mod background;
mod cache;
mod config;
mod demo;
mod emoji;
mod format;
mod loader;
mod perf;
mod player;
mod reactions;
mod session;
mod store;
mod thumb;
mod tg;
mod ui;
mod video;
mod webm;

use std::io::Write;
use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

slint::include_modules!();

/// Простой логгер в файл `data/rustgram.log` (и в консоль в отладочной сборке).
struct FileLogger {
    file: Mutex<Option<std::fs::File>>,
}

impl log::Log for FileLogger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        if meta.target().starts_with("rustgram") {
            meta.level() <= log::Level::Info
        } else {
            meta.level() <= log::Level::Warn
        }
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} [{}] {}: {}\n",
            ui::fmt_time(store::now_ts()),
            record.level(),
            record.target(),
            record.args()
        );
        if cfg!(debug_assertions) {
            eprint!("{line}");
        }
        if let Ok(mut f) = self.file.lock()
            && let Some(f) = f.as_mut()
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {}
}

/// Переход со старого имени (Ferrogram → Rustgram): переносим базу, её WAL и журнал,
/// чтобы не потерять сессию и сохранённую историю.
fn migrate_legacy_names() {
    let dir = config::data_dir();
    if dir.join("rustgram.db").exists() || !dir.join("ferrogram.db").exists() {
        return;
    }
    for (old, new) in [
        ("ferrogram.db", "rustgram.db"),
        ("ferrogram.db-wal", "rustgram.db-wal"),
        ("ferrogram.db-shm", "rustgram.db-shm"),
        ("ferrogram.log", "rustgram.log"),
    ] {
        let from = dir.join(old);
        if from.exists() {
            let _ = std::fs::rename(&from, dir.join(new));
        }
    }
}

fn init_logging() {
    let path = config::data_dir().join("rustgram.log");
    // Лог не должен расти бесконечно.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok();
    let logger = Box::leak(Box::new(FileLogger {
        file: Mutex::new(file),
    }));
    let _ = log::set_logger(logger);
    log::set_max_level(log::LevelFilter::Info);
}

/// Рендер интерфейса: по умолчанию программный (быстрее старт, меньше памяти),
/// по настройке — OpenGL. Переменная `SLINT_BACKEND` имеет приоритет.
fn select_renderer(gpu: bool) {
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return;
    }
    let pick = |name: &str| {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name(name.into())
            .select()
    };
    let res = if gpu { pick("femtovg").or_else(|_| pick("software")) } else { pick("software") };
    if let Err(e) = res {
        log::warn!("renderer selection failed: {e}");
    }
}

fn schedule_snapshot(window: &AppWindow, out: std::path::PathBuf) {
    window.window().set_size(slint::LogicalSize::new(1260.0, 820.0));
    let weak = window.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_secs(3), move || {
        if let Some(w) = weak.upgrade()
            && let Ok(buf) = w.window().take_snapshot()
        {
            let saved = image::save_buffer(
                &out,
                buf.as_bytes(),
                buf.width(),
                buf.height(),
                image::ExtendedColorType::Rgba8,
            );
            if let Err(e) = saved {
                log::warn!("snapshot: {e}");
            }
        }
        let _ = slint::quit_event_loop();
    });
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let bench = has("--bench");
    perf::init(bench || has("--perf"));
    migrate_legacy_names();
    init_logging();
    log::info!("Rustgram {} starting", env!("CARGO_PKG_VERSION"));

    // `--bench` всегда работает на большой демо-базе.
    let demo = has("--demo") || bench;
    let big = has("--big") || bench;
    let opts = demo.then(|| ui::DemoOpts {
        panel: args
            .iter()
            .find_map(|a| a.strip_prefix("--panel="))
            .unwrap_or_default()
            .to_string(),
        big,
        bench,
    });

    let settings = config::Settings::load();
    let db = match (demo, big) {
        (false, _) => "rustgram.db",
        (true, false) => "demo.db",
        (true, true) => "demo-big.db",
    };
    perf::mark("settings loaded");
    let store = Arc::new(store::Store::open(&config::data_dir().join(db))?);
    let cache_db = match (demo, big) {
        (false, _) => "cache.db",
        (true, false) => "demo-cache.db",
        (true, true) => "demo-big-cache.db",
    };
    if let Err(e) = cache::init(&config::data_dir().join(cache_db)) {
        log::warn!("cache.db: {e}");
    }
    perf::mark("database open");
    // Подключение к Telegram идёт параллельно с инициализацией интерфейса:
    // запуск бэкенда Slint (winit + поиск системных шрифтов) занимает ~170 мс.
    let link = ui::start_worker(store.clone(), &settings, demo);
    perf::mark("worker started");
    select_renderer(settings.gpu || has("--gpu"));
    perf::mark("ui backend ready");

    let window = AppWindow::new()?;
    perf::mark("window created");
    perf::watch_frames(window.window());
    ui::setup(&window, store, settings, opts, link)?;
    perf::mark("ui ready");
    window.show()?;
    perf::mark("window shown");
    // `--demo --snapshot=out.png`: снимок окна для README и проверки интерфейса.
    if demo && let Some(out) = args.iter().find_map(|a| a.strip_prefix("--snapshot=")) {
        schedule_snapshot(&window, out.into());
    }
    // Окно может прятаться в трей, поэтому цикл живёт до явного выхода.
    slint::run_event_loop_until_quit()?;
    ui::shutdown();
    Ok(())
}
