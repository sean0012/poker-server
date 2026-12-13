use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gaze {
    Opponent,
    Table,
    Deck,
}

#[derive(Clone, Serialize)]
pub struct Player {
    pub seat: usize,
    #[serde(skip_serializing)]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing)]
    pub connection_id: Option<u64>,
    #[serde(skip_serializing)]
    pub reconnect_deadline: Option<tokio::time::Instant>,
    pub display_name: Option<String>,
    pub avatar: String,
    pub connected: bool,
    pub disconnected: bool,
    pub left: bool,
    pub initial_chips: u32,
    pub current_chips: u32,
    pub held_chip_stack: Option<u32>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub chip_stack_rotations: HashMap<u32, Vec<f64>>,
    pub gaze: Gaze,
}

#[derive(Clone, Serialize)]
pub struct Bet {
    pub seat: usize,
    pub stack: u32,
    pub count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotations: Option<Vec<f64>>,
}

#[derive(Clone, Serialize)]
pub struct Game {
    #[serde(skip_serializing)]
    pub empty_generation: u64,
    #[serde(skip_serializing)]
    pub deck: Option<std::sync::Arc<[u32]>>,
    #[serde(serialize_with = "serialize_opening_started")]
    pub opening_started: Option<tokio::time::Instant>,
    pub opening_round: u64,
    #[serde(skip_serializing)]
    pub restart_opening: bool,
    #[serde(skip_serializing)]
    pub ante_at: Option<tokio::time::Instant>,
    #[serde(skip_serializing)]
    pub dealt_at: Option<tokio::time::Instant>,
    #[serde(skip_serializing)]
    pub opening_paused_at: Option<tokio::time::Instant>,
    pub id: String,
    pub name: String,
    pub creator_display_name: String,
    pub deck_size: u32,
    pub remaining_cards: u32,
    pub players: [Player; 2],
    pub spectators: usize,
    pub pot: u32,
    pub bets: Vec<Bet>,
    pub history: Vec<String>,
}

fn serialize_opening_started<S: serde::Serializer>(
    started: &Option<tokio::time::Instant>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(started.is_some())
}

impl Game {
    pub fn opponent_card(&self, seat: usize, now: tokio::time::Instant) -> Option<u32> {
        if now - self.dealt_at? < tokio::time::Duration::from_millis(1100) {
            return None;
        }
        let index = match seat {
            1 => 1,
            2 => 0,
            _ => return None,
        };
        self.deck.as_ref()?.get(index).copied()
    }
}

#[derive(Deserialize)]
pub struct CreateGame {
    pub name: String,
    pub deck_size: u32,
    pub initial_chips: [u32; 2],
}

#[derive(Serialize)]
pub struct SessionResponse {
    pub user_id: Uuid,
    pub display_name: String,
    pub avatar: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Player,
    Spectator,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    Joined {
        role: Role,
        seat: Option<usize>,
        game: Game,
        opening_elapsed_ms: Option<u64>,
        deal_elapsed_ms: Option<u64>,
        opponent_card: Option<u32>,
    },
    GameUpdated {
        game: Game,
    },
    OpponentCard {
        card: u32,
    },
    BetRejected {
        message: &'static str,
    },
    Error {
        message: &'static str,
    },
}
