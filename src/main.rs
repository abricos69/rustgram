//! Rustgram — быстрый Telegram-клиент для ПК на Rust + Slint.
//!
//! * режим призрака (без «прочитано», «в сети», «печатает…»);
//! * сохранение удалённых сообщений и истории правок;
//! * «прочитать всё» одним нажатием.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod demo;
mod emoji;
mod session;
mod store;
mod tg;
mod ui;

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
    migrate_legacy_names();
    init_logging();
    log::info!("Rustgram {} starting", env!("CARGO_PKG_VERSION"));

    let args: Vec<String> = std::env::args().collect();
    let demo = args.iter().any(|a| a == "--demo");
    let panel = args
        .iter()
        .find_map(|a| a.strip_prefix("--panel="))
        .unwrap_or_default()
        .to_string();

    let settings = config::Settings::load();
    let db = if demo { "demo.db" } else { "rustgram.db" };
    let store = Arc::new(store::Store::open(&config::data_dir().join(db))?);

    let window = AppWindow::new()?;
    ui::setup(&window, store, settings, demo.then_some(panel))?;
    window.show()?;
    // `--demo --snapshot=out.png`: снимок окна для README и проверки интерфейса.
    if demo && let Some(out) = args.iter().find_map(|a| a.strip_prefix("--snapshot=")) {
        schedule_snapshot(&window, out.into());
    }
    // Окно может прятаться в трей, поэтому цикл живёт до явного выхода.
    slint::run_event_loop_until_quit()?;
    ui::shutdown();
    Ok(())
}
