//! Фоновая загрузка аватарок из локального кэша (`cache.db`): чтение блоба и
//! декодирование вне UI-потока. Чего нет в кэше — отдаётся воркеру Telegram
//! (`Event::AvatarMissing`), он скачает и положит в кэш.
//!
//! Очередь LIFO: первыми обслуживаются строки, которые появились на экране последними.

use std::sync::{Arc, Condvar, Mutex};

use crate::tg::{self, Event, EventSink};

type Queue = Arc<(Mutex<Vec<(i64, i64)>>, Condvar)>;

pub struct AvatarLoader {
    queue: Queue,
}

impl AvatarLoader {
    pub fn new(sink: EventSink) -> Self {
        let queue: Queue = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        for i in 0..2 {
            let queue = queue.clone();
            let sink = sink.clone();
            let _ = std::thread::Builder::new().name(format!("avatars-{i}")).spawn(move || {
                loop {
                    let job = {
                        let (lock, cv) = &*queue;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = q.pop() {
                                break job;
                            }
                            q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let (chat, photo_id) = job;
                    let key = crate::cache::avatar_key(chat, photo_id);
                    let bytes = crate::cache::get_or_import(&key, &tg::avatar_path(chat, photo_id));
                    match bytes.as_deref().filter(|b| !b.is_empty()).and_then(tg::decode_avatar) {
                        Some(buf) => sink.send(Event::Avatar { chat, buf }),
                        None => sink.send(Event::AvatarMissing { chat, photo_id }),
                    }
                }
            });
        }
        Self { queue }
    }

    pub fn load(&self, chat: i64, photo_id: i64) {
        let (lock, cv) = &*self.queue;
        lock.lock().unwrap_or_else(|e| e.into_inner()).push((chat, photo_id));
        cv.notify_one();
    }
}
