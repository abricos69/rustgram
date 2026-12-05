//! Кэш мелких файлов (эмодзи, аватарки) в одной SQLite-базе вместо тысяч файлов:
//! маленькие блобы SQLite читает быстрее файловой системы, а Windows Defender
//! не проверяет каждый файл при открытии.
//!
//! Ключи: `emoji:{size}:{code}`, `avatar:{chat}:{photo_id}`. Пустое значение —
//! «такого нет» (например, у эмодзи нет картинки).

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rusqlite::{Connection, OptionalExtension, params};

static CACHE: OnceLock<Mutex<Connection>> = OnceLock::new();

/// Открыть кэш (один раз при запуске).
pub fn init(path: &Path) -> anyhow::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE IF NOT EXISTS blobs (key TEXT PRIMARY KEY, data BLOB NOT NULL);",
    )?;
    let _ = CACHE.set(Mutex::new(conn));
    Ok(())
}

fn db() -> Option<std::sync::MutexGuard<'static, Connection>> {
    Some(CACHE.get()?.lock().unwrap_or_else(|e| e.into_inner()))
}

pub fn get(key: &str) -> Option<Vec<u8>> {
    db()?
        .prepare_cached("SELECT data FROM blobs WHERE key = ?1")
        .ok()?
        .query_row([key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

pub fn put(key: &str, data: &[u8]) {
    if let Some(db) = db()
        && let Ok(mut st) = db.prepare_cached(
            "INSERT INTO blobs(key, data) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET data = excluded.data",
        )
    {
        let _ = st.execute(params![key, data]);
    }
}

/// Удалить все ключи с префиксом (например, прежние аватарки чата).
pub fn remove_prefix(prefix: &str) {
    if let Some(db) = db() {
        let _ = db.execute(
            "DELETE FROM blobs WHERE key >= ?1 AND key < ?1 || char(1114111)",
            [prefix],
        );
    }
}

/// Ключ аватарки чата.
pub fn avatar_key(chat: i64, photo_id: i64) -> String {
    format!("avatar:{chat}:{photo_id}")
}

/// Взять из кэша; если нет — перенести старый файл с диска (из версий,
/// где кэш лежал файлами) и удалить его.
pub fn get_or_import(key: &str, legacy: &Path) -> Option<Vec<u8>> {
    if let Some(v) = get(key) {
        return Some(v);
    }
    let data = std::fs::read(legacy).ok()?;
    put(key, &data);
    let _ = std::fs::remove_file(legacy);
    Some(data)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    /// Сравнение чтения 1 000 мелких картинок: файлы против SQLite.
    /// Запуск: `cargo test --release cache -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_small_files_vs_sqlite() {
        let dir = std::env::temp_dir().join(format!("rustgram-cache-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("files")).unwrap();
        let conn = rusqlite::Connection::open(dir.join("c.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; CREATE TABLE blobs (key TEXT PRIMARY KEY, data BLOB NOT NULL);",
        )
        .unwrap();
        let blob: Vec<u8> = (0..6_000u32).map(|i| (i * 31 % 251) as u8).collect();
        for i in 0..1_000 {
            std::fs::write(dir.join("files").join(format!("{i}.png")), &blob).unwrap();
            conn.execute("INSERT INTO blobs VALUES(?1, ?2)", rusqlite::params![format!("k{i}"), blob])
                .unwrap();
        }
        drop(conn);

        let t = Instant::now();
        let mut n = 0;
        for i in 0..1_000 {
            n += std::fs::read(dir.join("files").join(format!("{i}.png"))).unwrap().len();
        }
        let files = t.elapsed();

        let conn = rusqlite::Connection::open(dir.join("c.db")).unwrap();
        let t = Instant::now();
        let mut st = conn.prepare_cached("SELECT data FROM blobs WHERE key = ?1").unwrap();
        for i in 0..1_000 {
            let v: Vec<u8> = st.query_row([format!("k{i}")], |r| r.get(0)).unwrap();
            n += v.len();
        }
        let sqlite = t.elapsed();
        println!("1000 x 6 KB: files {files:?}, sqlite {sqlite:?} ({n} bytes)");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
