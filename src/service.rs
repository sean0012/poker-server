use crate::{
    models::{CreateGame, Game, Gaze, Player},
    state::{Games, GuestProfile},
};
use rand::seq::SliceRandom;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Clone)]
pub struct GameService {
    games: Games,
}

impl GameService {
    pub fn new(games: Games) -> Self {
        Self { games }
    }

    pub async fn game_exists(&self, id: &str) -> bool {
        self.games.lock().await.contains_key(id)
    }

    pub async fn create_game(
        &self,
        input: CreateGame,
        creator: &GuestProfile,
    ) -> Result<Game, &'static str> {
        let name = input.name.trim().to_string();
        let mut games = self.games.lock().await;
        let id = Uuid::new_v4().to_string();

        let mut game = Game {
            empty_generation: 0,
            deck: None,
            opening_started: None,
            dealt_at: None,
            id: id.clone(),
            name: name.clone(),
            deck_size: input.deck_size,
            remaining_cards: input.deck_size,
            players: std::array::from_fn(|index| Player {
                seat: index + 1,
                user_id: None,
                display_name: None,
                avatar: "puppy".to_string(),
                connected: false,
                initial_chips: input.initial_chips[index],
                current_chips: input.initial_chips[index],
                gaze: Gaze::Opponent,
            }),
            spectators: 0,
            pot: 0,
            history: Vec::new(),
        };

        game.players[0].user_id = Some(creator.user_id);
        game.players[0].display_name = Some(creator.display_name.clone());
        game.players[0].avatar = creator.avatar.clone();
        game.players[0].connected = true;
        games.insert(id, game.clone());
        Ok(game)
    }

    pub async fn get_game(&self, id: &str) -> Result<Game, &'static str> {
        let games = self.games.lock().await;

        games.get(id).cloned().ok_or("Game not found")
    }

    pub async fn list_games(&self) -> Vec<Game> {
        let games = self.games.lock().await;

        games.values().cloned().collect()
    }

    pub async fn join_player(
        &self,
        id: &str,
        user_id: Uuid,
        display_name: &str,
        avatar: &str,
    ) -> Result<(usize, Game), &'static str> {
        let mut games = self.games.lock().await;
        let game = games.get_mut(id).ok_or("Game not found")?;

        let player = if let Some(player) = game
            .players
            .iter_mut()
            .find(|player| player.user_id == Some(user_id))
        {
            if player.connected {
                return Err("Player is already connected");
            }
            player
        } else {
            game.players
                .iter_mut()
                .find(|player| !player.connected)
                .ok_or("Game is full")?
        };

        player.user_id = Some(user_id);
        player.display_name = Some(display_name.to_string());
        player.avatar = avatar.to_string();
        player.connected = true;
        player.gaze = Gaze::Opponent;
        let seat = player.seat;
        game.empty_generation += 1;
        if game.opening_started.is_none() && game.players.iter().all(|player| player.connected) {
            game.opening_started = Some(Instant::now());
        }
        Ok((seat, game.clone()))
    }

    pub async fn set_gaze(&self, id: &str, seat: usize, gaze: Gaze) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let Some(player) = game.players.iter_mut().find(|player| player.seat == seat) else {
            return false;
        };
        if !player.connected || player.gaze == gaze {
            return false;
        }
        player.gaze = gaze;
        true
    }

    pub async fn start_initial_deal(&self, id: &str) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let Some(started) = game.opening_started else {
            return false;
        };
        let preview_ms = u64::from(game.deck_size.div_ceil(40)) * 3000;
        let stack_ms = 650 + u64::from(game.deck_size.min(40) - 1) * 18;
        if game.dealt_at.is_some()
            || !game.players.iter().all(|player| player.connected)
            || started.elapsed() < Duration::from_millis(preview_ms + stack_ms + 720)
        {
            return false;
        }

        let mut deck: Vec<_> = (0..game.deck_size).collect();
        deck.shuffle(&mut rand::rng());
        game.deck = Some(deck.into());
        for player in &mut game.players {
            player.current_chips -= 1;
        }
        game.pot += 2;
        game.remaining_cards -= 2;
        game.dealt_at = Some(Instant::now());
        true
    }

    pub async fn reveal_opponent_card(&self, id: &str, seat: usize) -> Option<u32> {
        let games = self.games.lock().await;
        let game = games.get(id)?;
        if game.dealt_at?.elapsed() < Duration::from_millis(1100) {
            return None;
        }
        let index = match seat {
            1 => 1,
            2 => 0,
            _ => return None,
        };
        game.deck.as_ref()?.get(index).copied()
    }

    pub async fn join_spectator(&self, id: &str) -> Result<Game, &'static str> {
        let mut games = self.games.lock().await;
        let game = games.get_mut(id).ok_or("Game not found")?;
        game.spectators += 1;
        Ok(game.clone())
    }

    pub async fn leave_connection(&self, id: &str, seat: Option<usize>) -> Option<Game> {
        let mut games = self.games.lock().await;

        if let Some(game) = games.get_mut(id) {
            match seat {
                Some(seat) => game.players[seat - 1].connected = false,
                None => game.spectators = game.spectators.saturating_sub(1),
            }
            if seat.is_some() && game.players.iter().all(|player| !player.connected) {
                game.empty_generation += 1;
            }
            Some(game.clone())
        } else {
            None
        }
    }

    pub async fn remove_if_empty(&self, id: &str, generation: u64) -> bool {
        let mut games = self.games.lock().await;
        let expired = games.get(id).is_some_and(|game| {
            game.empty_generation == generation
                && game.players.iter().all(|player| !player.connected)
        });
        if expired {
            games.remove(id);
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::Mutex;

    fn service() -> GameService {
        GameService::new(Arc::new(Mutex::new(HashMap::new())))
    }

    fn guest() -> GuestProfile {
        GuestProfile {
            user_id: Uuid::new_v4(),
            display_name: "Guest-one".into(),
            avatar: "puppy".into(),
        }
    }

    async fn create(service: &GameService, creator: &GuestProfile) -> Game {
        service
            .create_game(
                CreateGame {
                    name: " test / 東京 ".into(),
                    deck_size: 20,
                    initial_chips: [100, 200],
                },
                creator,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn opening_bets_once_and_only_reveals_after_deal() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy")
            .await
            .unwrap();
        assert!(!service.start_initial_deal(&game.id).await);
        assert_eq!(service.reveal_opponent_card(&game.id, 1).await, None);

        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(10));
        assert!(service.start_initial_deal(&game.id).await);
        assert!(!service.start_initial_deal(&game.id).await);
        let game = service.get_game(&game.id).await.unwrap();
        assert_eq!(game.pot, 2);
        assert_eq!(game.players.map(|player| player.current_chips), [99, 199]);
        assert_eq!(game.remaining_cards, 18);
        let deck = game.deck.unwrap();
        let mut ordered = deck.to_vec();
        ordered.sort_unstable();
        assert_eq!(ordered, (0..20).collect::<Vec<_>>());
        assert_eq!(service.reveal_opponent_card(&game.id, 1).await, None);

        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .dealt_at = Some(Instant::now() - Duration::from_secs(2));
        assert_eq!(
            service.reveal_opponent_card(&game.id, 1).await,
            Some(deck[1])
        );
        assert_eq!(
            service.reveal_opponent_card(&game.id, 2).await,
            Some(deck[0])
        );
    }

    #[tokio::test]
    async fn creation_seats_creator_and_keeps_rooms_in_memory() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        assert_eq!(game.name, "test / 東京");
        assert_eq!(game.players[0].user_id, Some(creator.user_id));
        assert_eq!(game.players[0].display_name.as_deref(), Some("Guest-one"));
        assert_eq!(game.players[0].avatar, "puppy");
        assert!(game.players[0].connected);
        assert!(!game.players[1].connected);
        assert_eq!(game.players[1].current_chips, 200);
        assert!(
            service
                .join_player(&game.id, creator.user_id, "Guest-one", "puppy")
                .await
                .is_err()
        );
        let (seat, _) = service
            .join_player(&game.id, Uuid::new_v4(), "Guest-two", "puppy")
            .await
            .unwrap();
        assert_eq!(seat, 2);
        assert!(
            service
                .join_player(&game.id, Uuid::new_v4(), "Guest-three", "puppy")
                .await
                .is_err()
        );
        let other = create(&service, &guest()).await;
        assert_ne!(game.id, other.id);
        assert_eq!(service.list_games().await.len(), 2);
        let serialized = serde_json::to_value(game).unwrap();
        assert!(serialized.get("empty_generation").is_none());
        assert!(serialized["players"][0].get("user_id").is_none());
    }

    #[tokio::test]
    async fn last_player_starts_expiry_even_with_spectators() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Guest-two", "puppy")
            .await
            .unwrap();
        service.join_spectator(&game.id).await.unwrap();
        let remaining = service.leave_connection(&game.id, Some(1)).await.unwrap();
        assert!(
            !service
                .remove_if_empty(&game.id, remaining.empty_generation)
                .await
        );
        let empty = service.leave_connection(&game.id, Some(2)).await.unwrap();
        assert_eq!(empty.spectators, 1);
        assert!(service.game_exists(&game.id).await);
        assert!(
            service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
        assert!(!service.game_exists(&game.id).await);
        assert!(service.list_games().await.is_empty());
        assert!(service.join_spectator(&game.id).await.is_err());
        assert!(service.leave_connection(&game.id, None).await.is_none());
    }

    #[tokio::test]
    async fn reconnect_cancels_old_expiry_and_new_departure_gets_full_grace() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        let first = service.leave_connection(&game.id, Some(1)).await.unwrap();
        let (seat, _) = service
            .join_player(
                &game.id,
                creator.user_id,
                &creator.display_name,
                &creator.avatar,
            )
            .await
            .unwrap();
        assert_eq!(seat, 1);
        assert!(
            !service
                .remove_if_empty(&game.id, first.empty_generation)
                .await
        );
        let second = service.leave_connection(&game.id, Some(1)).await.unwrap();
        assert!(
            !service
                .remove_if_empty(&game.id, first.empty_generation)
                .await
        );
        assert!(
            service
                .remove_if_empty(&game.id, second.empty_generation)
                .await
        );
    }

    #[tokio::test]
    async fn spectator_activity_does_not_cancel_expiry() {
        let service = service();
        let game = create(&service, &guest()).await;
        let empty = service.leave_connection(&game.id, Some(1)).await.unwrap();
        service.join_spectator(&game.id).await.unwrap();
        service.leave_connection(&game.id, None).await.unwrap();
        assert!(
            service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
    }

    #[tokio::test]
    async fn replacement_player_cancels_expiry() {
        let service = service();
        let game = create(&service, &guest()).await;
        let empty = service.leave_connection(&game.id, Some(1)).await.unwrap();
        let (seat, _) = service
            .join_player(&game.id, Uuid::new_v4(), "Replacement", "puppy")
            .await
            .unwrap();
        assert_eq!(seat, 1);
        assert!(
            !service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
    }
}
