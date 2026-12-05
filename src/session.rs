//! Хранилище сессии grammers в нашей SQLite-базе.
//!
//! Данные держатся в памяти (как `MemorySession`), а каждое изменение
//! сразу записывается в базу — так не нужен отдельный libsql/SQLite.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use grammers_session::types::{ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState};
use grammers_session::{BoxFuture, Session, SessionData};

use crate::store::Store;

pub struct DbSession {
    data: Mutex<SessionData>,
    store: Arc<Store>,
}

#[derive(Debug)]
pub struct DbSessionError;

impl std::error::Error for DbSessionError {}

impl fmt::Display for DbSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("session lock is poisoned")
    }
}

fn peer_key(info: &PeerInfo) -> i64 {
    info.id().bot_api_dialog_id_unchecked()
}

impl DbSession {
    pub fn load(store: Arc<Store>) -> Self {
        let mut data = SessionData::default();
        if let Some(dc) = store.kv_get("home_dc").and_then(|s| s.parse().ok()) {
            data.home_dc = dc;
        }
        for dc in store.load_dc_options() {
            data.dc_options.insert(dc.id, dc);
        }
        for peer in store.load_peers() {
            data.peer_infos.insert(peer.id(), peer);
        }
        if let Some(state) = store.load_updates_state() {
            data.updates_state = state;
        }
        Self {
            data: Mutex::new(data),
            store,
        }
    }

    fn data(&self) -> Result<MutexGuard<'_, SessionData>, DbSessionError> {
        self.data.lock().map_err(|_| DbSessionError)
    }

    /// Есть ли ключ авторизации для домашнего DC (т.е. мы, скорее всего, вошли).
    pub fn has_auth_key(&self) -> bool {
        self.data()
            .map(|d| {
                d.dc_options
                    .get(&d.home_dc)
                    .is_some_and(|dc| dc.auth_key.is_some())
            })
            .unwrap_or(false)
    }

    /// Полный сброс (выход из аккаунта).
    pub fn reset(&self) {
        if let Ok(mut d) = self.data() {
            *d = SessionData::default();
        }
        self.store.clear_session();
    }

}

impl Session for DbSession {
    type Error = DbSessionError;

    fn home_dc_id(&self) -> Result<i32, DbSessionError> {
        Ok(self.data()?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), DbSessionError>> {
        Box::pin(async move {
            self.data()?.home_dc = dc_id;
            self.store.kv_set("home_dc", &dc_id.to_string());
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, DbSessionError> {
        Ok(self.data()?.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), DbSessionError>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            self.data()?.dc_options.insert(dc_option.id, dc_option.clone());
            self.store.save_dc_option(&dc_option);
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, DbSessionError>> {
        Box::pin(async move { Ok(self.data()?.peer_infos.get(&peer).cloned()) })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), DbSessionError>> {
        Box::pin(async move {
            let changed = {
                let mut data = self.data()?;
                match data.peer_infos.get_mut(&peer.id()) {
                    None => {
                        data.peer_infos.insert(peer.id(), peer.clone());
                        Some(peer.clone())
                    }
                    Some(entry) => {
                        let before = entry.clone();
                        entry.extend_info(&peer);
                        (*entry != before).then(|| entry.clone())
                    }
                }
            };
            // Пишем только новые/изменившиеся записи, чтобы не нагружать диск.
            if let Some(info) = changed {
                self.store.save_peer(peer_key(&info), &info);
            }
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, DbSessionError>> {
        Box::pin(async move { Ok(self.data()?.updates_state.clone()) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), DbSessionError>> {
        Box::pin(async move {
            let snapshot = {
                let mut data = self.data()?;
                match update {
                    UpdateState::All(updates_state) => {
                        data.updates_state = updates_state;
                    }
                    UpdateState::Primary { pts, date, seq } => {
                        data.updates_state.pts = pts;
                        data.updates_state.date = date;
                        data.updates_state.seq = seq;
                    }
                    UpdateState::Secondary { qts } => {
                        data.updates_state.qts = qts;
                    }
                    UpdateState::Channel { id, pts } => {
                        data.updates_state.channels.retain(|c| c.id != id);
                        data.updates_state.channels.push(ChannelState { id, pts });
                    }
                }
                data.updates_state.clone()
            };
            self.store.save_updates_state(&snapshot);
            Ok(())
        })
    }
}
