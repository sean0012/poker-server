use std::{collections::HashMap, sync::Arc};

use sqlx::PgPool;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

use crate::models::Game;

pub type Games = Arc<Mutex<HashMap<String, Game>>>;
pub type GameUpdates = Arc<Mutex<HashMap<String, broadcast::Sender<()>>>>;

#[derive(Clone, Copy)]
pub enum LobbyUpdate {
    Rooms,
    Spectators,
}

#[derive(Clone)]
pub struct GuestProfile {
    pub user_id: Uuid,
    pub display_name: String,
    pub avatar: String,
}

#[derive(Clone)]
pub struct AppState {
    pub games: Games,
    pub game_updates: GameUpdates,
    pub lobby_updates: broadcast::Sender<LobbyUpdate>,
    pub database: PgPool,
}

pub static NEXT_ACTIVITY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
