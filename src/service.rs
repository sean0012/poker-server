use crate::{
    models::{CreateGame, Game, Gaze, Player},
    state::{Games, GuestProfile},
};
use rand::seq::SliceRandom;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

pub const RECONNECT_GRACE: Duration = Duration::from_secs(10);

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
        connection_id: u64,
    ) -> Result<Game, &'static str> {
        let name = input.name.trim().to_string();
        let mut games = self.games.lock().await;
        let id = Uuid::new_v4().to_string();

        let mut game = Game {
            empty_generation: 0,
            deck: None,
            opening_started: None,
            dealt_at: None,
            opening_paused_at: None,
            id: id.clone(),
            name: name.clone(),
            deck_size: input.deck_size,
            remaining_cards: input.deck_size,
            players: std::array::from_fn(|index| Player {
                seat: index + 1,
                user_id: None,
                connection_id: None,
                reconnect_deadline: None,
                display_name: None,
                avatar: "puppy".to_string(),
                connected: false,
                disconnected: false,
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
        game.players[0].connection_id = Some(connection_id);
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
        connection_id: u64,
    ) -> Result<(Option<usize>, Game), &'static str> {
        let mut games = self.games.lock().await;
        let game = games.get_mut(id).ok_or("Game not found")?;
        let now = Instant::now();

        let player = if let Some(player) = game
            .players
            .iter_mut()
            .find(|player| player.user_id == Some(user_id))
        {
            if player.disconnected
                || player
                    .reconnect_deadline
                    .is_some_and(|deadline| now >= deadline)
            {
                player.disconnected = true;
                player.reconnect_deadline = None;
                game.spectators += 1;
                return Ok((None, game.clone()));
            }
            player
        } else {
            game.players
                .iter_mut()
                .find(|player| !player.connected && game.opening_started.is_none())
                .ok_or("Game is full")?
        };

        if player.user_id != Some(user_id) {
            player.gaze = Gaze::Opponent;
        }
        player.user_id = Some(user_id);
        player.display_name = Some(display_name.to_string());
        player.avatar = avatar.to_string();
        player.connected = true;
        player.connection_id = Some(connection_id);
        player.reconnect_deadline = None;
        let seat = player.seat;
        game.empty_generation += 1;
        if game.players.iter().all(|player| player.connected) {
            if let Some(paused_at) = game.opening_paused_at.take() {
                let pause_duration = now - paused_at;
                game.opening_started = game.opening_started.map(|started| started + pause_duration);
                game.dealt_at = game.dealt_at.map(|dealt| dealt + pause_duration);
            }
            game.opening_started.get_or_insert(now);
        }
        Ok((Some(seat), game.clone()))
    }

    pub async fn set_gaze(&self, id: &str, seat: usize, connection_id: u64, gaze: Gaze) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let Some(player) = game.players.iter_mut().find(|player| player.seat == seat) else {
            return false;
        };
        if player.connection_id != Some(connection_id) || player.gaze == gaze {
            return false;
        }
        player.gaze = gaze;
        true
    }

    pub async fn start_initial_deal(&self, id: &str, seat: usize, connection_id: u64) -> bool {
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
            || game.players[seat - 1].connection_id != Some(connection_id)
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

    pub async fn reveal_opponent_card(
        &self,
        id: &str,
        seat: usize,
        connection_id: u64,
    ) -> Option<u32> {
        let games = self.games.lock().await;
        let game = games.get(id)?;
        if game.players[seat - 1].connection_id != Some(connection_id)
            || !game.players.iter().all(|player| player.connected)
        {
            return None;
        }
        game.opponent_card(seat, Instant::now())
    }

    pub async fn join_spectator(&self, id: &str) -> Result<Game, &'static str> {
        let mut games = self.games.lock().await;
        let game = games.get_mut(id).ok_or("Game not found")?;
        game.spectators += 1;
        Ok(game.clone())
    }

    pub async fn leave_connection(
        &self,
        id: &str,
        seat: Option<usize>,
        connection_id: u64,
    ) -> Option<Game> {
        let mut games = self.games.lock().await;

        if let Some(game) = games.get_mut(id) {
            match seat {
                Some(seat) => {
                    let player = &mut game.players[seat - 1];
                    if player.connection_id != Some(connection_id) {
                        return None;
                    }
                    player.connected = false;
                    player.connection_id = None;
                    if game.opening_started.is_some() {
                        let now = Instant::now();
                        game.opening_paused_at.get_or_insert(now);
                        player.reconnect_deadline = Some(now + RECONNECT_GRACE);
                    }
                }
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

    pub async fn expire_reconnect(&self, id: &str, seat: usize, deadline: Instant) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let player = &mut game.players[seat - 1];
        if player.reconnect_deadline != Some(deadline) || Instant::now() < deadline {
            return false;
        }
        player.reconnect_deadline = None;
        player.disconnected = true;
        true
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
                1,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn opening_bets_once_and_only_reveals_after_deal() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        assert!(!service.start_initial_deal(&game.id, 1, 1).await);
        assert_eq!(service.reveal_opponent_card(&game.id, 1, 1).await, None);

        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(10));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        assert!(!service.start_initial_deal(&game.id, 1, 1).await);
        let game = service.get_game(&game.id).await.unwrap();
        assert_eq!(game.pot, 2);
        assert_eq!(game.players.map(|player| player.current_chips), [99, 199]);
        assert_eq!(game.remaining_cards, 18);
        let deck = game.deck.unwrap();
        let mut ordered = deck.to_vec();
        ordered.sort_unstable();
        assert_eq!(ordered, (0..20).collect::<Vec<_>>());
        assert_eq!(service.reveal_opponent_card(&game.id, 1, 1).await, None);

        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .dealt_at = Some(Instant::now() - Duration::from_secs(2));
        assert_eq!(
            service.reveal_opponent_card(&game.id, 1, 1).await,
            Some(deck[1])
        );
        assert_eq!(
            service.reveal_opponent_card(&game.id, 2, 2).await,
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
        let (seat, _) = service
            .join_player(&game.id, Uuid::new_v4(), "Guest-two", "puppy", 2)
            .await
            .unwrap();
        assert_eq!(seat, Some(2));
        assert!(
            service
                .join_player(&game.id, Uuid::new_v4(), "Guest-three", "puppy", 3)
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
    async fn started_room_can_be_removed_when_both_players_leave() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Guest-two", "puppy", 2)
            .await
            .unwrap();
        service.join_spectator(&game.id).await.unwrap();
        let remaining = service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        assert!(
            !service
                .remove_if_empty(&game.id, remaining.empty_generation)
                .await
        );
        let empty = service
            .leave_connection(&game.id, Some(2), 2)
            .await
            .unwrap();
        assert_eq!(empty.spectators, 1);
        assert!(
            service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
        assert!(service.join_spectator(&game.id).await.is_err());
    }

    #[tokio::test]
    async fn reconnect_cancels_old_expiry_and_new_departure_gets_full_grace() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        let first = service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        let (seat, _) = service
            .join_player(
                &game.id,
                creator.user_id,
                &creator.display_name,
                &creator.avatar,
                2,
            )
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(
            !service
                .remove_if_empty(&game.id, first.empty_generation)
                .await
        );
        let second = service
            .leave_connection(&game.id, Some(1), 2)
            .await
            .unwrap();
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
        let empty = service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        service.join_spectator(&game.id).await.unwrap();
        service.leave_connection(&game.id, None, 3).await.unwrap();
        assert!(
            service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
    }

    #[tokio::test]
    async fn opening_resumes_in_reserved_seat_and_ignores_replaced_socket() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(10));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);

        let paused = service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        let paused_at = paused.opening_paused_at.unwrap();
        let deadline = paused.players[0].reconnect_deadline.unwrap();
        assert_eq!(deadline - paused_at, Duration::from_secs(10));
        assert!(service.reveal_opponent_card(&game.id, 2, 2).await.is_none());
        assert!(
            service
                .join_player(&game.id, Uuid::new_v4(), "Replacement", "puppy", 3)
                .await
                .is_err()
        );

        let (seat, resumed) = service
            .join_player(&game.id, creator.user_id, "Guest-one", "puppy", 4)
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(resumed.opening_paused_at.is_none());
        assert!(!service.expire_reconnect(&game.id, 1, deadline).await);
        assert_eq!(
            resumed.opening_started.unwrap() - paused.opening_started.unwrap(),
            resumed.dealt_at.unwrap() - paused.dealt_at.unwrap()
        );
        assert!(resumed.dealt_at.unwrap() >= paused.dealt_at.unwrap());
        assert!(paused_at >= paused.dealt_at.unwrap());
        assert_eq!(resumed.pot, 2);
        assert_eq!(resumed.deck, paused.deck);
        assert_eq!(
            resumed.players.map(|player| player.current_chips),
            [99, 199]
        );

        let (seat, _) = service
            .join_player(&game.id, creator.user_id, "Guest-one", "puppy", 5)
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(
            service
                .leave_connection(&game.id, Some(1), 4)
                .await
                .is_none()
        );
        assert!(!service.set_gaze(&game.id, 1, 4, Gaze::Table).await);
        assert!(service.set_gaze(&game.id, 1, 5, Gaze::Table).await);
        assert!(service.set_gaze(&game.id, 1, 5, Gaze::Deck).await);
        assert_eq!(
            serde_json::to_value(service.get_game(&game.id).await.unwrap()).unwrap()["players"][0]
                ["gaze"],
            "deck"
        );
        assert!(!service.start_initial_deal(&game.id, 1, 5).await);
    }

    #[tokio::test]
    async fn expired_players_can_only_join_as_spectators() {
        let service = service();
        let creator = guest();
        let opponent = guest();
        let game = create(&service, &creator).await;
        service
            .join_player(&game.id, opponent.user_id, "Opponent", "puppy", 2)
            .await
            .unwrap();
        service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        service
            .leave_connection(&game.id, Some(2), 2)
            .await
            .unwrap();
        let deadline = Instant::now();
        for player in &mut service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .players
        {
            player.reconnect_deadline = Some(deadline);
        }
        assert!(service.expire_reconnect(&game.id, 1, deadline).await);
        assert!(!service.expire_reconnect(&game.id, 1, deadline).await);
        assert!(service.get_game(&game.id).await.unwrap().players[0].disconnected);

        // Admission must enforce the deadline even if the expiry task has not run.
        for (profile, connection_id) in [(&creator, 3), (&opponent, 4)] {
            let (seat, game) = service
                .join_player(
                    &game.id,
                    profile.user_id,
                    &profile.display_name,
                    &profile.avatar,
                    connection_id,
                )
                .await
                .unwrap();
            assert_eq!(seat, None);
            assert!(game.players.iter().all(|player| !player.connected));
        }
        let game = service.get_game(&game.id).await.unwrap();
        assert_eq!(game.spectators, 2);
        assert!(game.players.iter().all(|player| player.disconnected));
    }

    #[tokio::test]
    async fn replacement_player_cancels_expiry() {
        let service = service();
        let game = create(&service, &guest()).await;
        let empty = service
            .leave_connection(&game.id, Some(1), 1)
            .await
            .unwrap();
        let (seat, _) = service
            .join_player(&game.id, Uuid::new_v4(), "Replacement", "puppy", 2)
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(
            !service
                .remove_if_empty(&game.id, empty.empty_generation)
                .await
        );
    }
}
