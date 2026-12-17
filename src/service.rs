use crate::{
    models::{Bet, CreateGame, Game, Gaze, Player},
    state::{Games, GuestProfile},
};
use rand::{Rng, seq::SliceRandom};
use std::{collections::HashMap, f64::consts::TAU};
use tokio::time::{Duration, Instant};
use uuid::Uuid;

pub const RECONNECT_GRACE: Duration = Duration::from_secs(10);
const CHIPS_PER_STACK: u32 = 10;
const OPENING_BREAK_MS: u64 = 3000;
const PREVIEW_FADE_MS: u64 = 350;
const SHUFFLE_MS: u64 = 800;
// The Pixi betting zone fits four rows of four stacks per player, including the ante.
const BETTING_ZONE_CAPACITY: u32 = 16 * CHIPS_PER_STACK;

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
            opening_round: 0,
            restart_opening: false,
            ante_at: None,
            dealt_at: None,
            opening_paused_at: None,
            id: id.clone(),
            name: name.clone(),
            creator_display_name: creator.display_name.clone(),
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
                left: false,
                initial_chips: input.initial_chips[index],
                current_chips: input.initial_chips[index],
                held_chip_stack: None,
                chip_stack_rotations: Self::initial_chip_stack_rotations(
                    input.initial_chips[index],
                ),
                gaze: Gaze::Opponent,
            }),
            spectators: 0,
            pot: 0,
            bets: Vec::new(),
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

        let seats_reserved = game.opening_started.is_some() || game.restart_opening;
        let player = if let Some(player) = game
            .players
            .iter_mut()
            .find(|player| player.user_id == Some(user_id))
        {
            if (seats_reserved && player.disconnected)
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
                .find(|player| !player.connected && !seats_reserved)
                .ok_or("Game is full")?
        };

        if player.user_id != Some(user_id) {
            player.gaze = Gaze::Opponent;
        }
        if player.connection_id != Some(connection_id) {
            player.held_chip_stack = None;
        }
        player.user_id = Some(user_id);
        player.display_name = Some(display_name.to_string());
        player.avatar = avatar.to_string();
        player.connected = true;
        player.disconnected = false;
        player.left = false;
        player.connection_id = Some(connection_id);
        player.reconnect_deadline = None;
        let seat = player.seat;
        game.empty_generation += 1;
        if game.players.iter().all(|player| player.connected) {
            if game.restart_opening {
                game.restart_opening = false;
                if game.opening_started.is_some() {
                    Self::reset_opening(game);
                }
            } else if let Some(paused_at) = game.opening_paused_at.take() {
                let pause_duration = now - paused_at;
                game.opening_started = game.opening_started.map(|started| started + pause_duration);
                game.ante_at = game.ante_at.map(|ante| ante + pause_duration);
                game.dealt_at = game.dealt_at.map(|dealt| dealt + pause_duration);
            }
            game.opening_started.get_or_insert(now);
        }
        Ok((Some(seat), game.clone()))
    }

    fn initial_chip_stack_rotations(chips: u32) -> HashMap<u32, Vec<f64>> {
        let mut rng = rand::rng();
        (0..chips.div_ceil(CHIPS_PER_STACK))
            .map(|stack| {
                let count = (chips - stack * CHIPS_PER_STACK).min(CHIPS_PER_STACK);
                let rotations = (0..count).map(|_| rng.random_range(0.0..TAU)).collect();
                (stack, rotations)
            })
            .collect()
    }

    fn reset_opening(game: &mut Game) {
        game.opening_round += 1;
        game.opening_started = None;
        game.opening_paused_at = None;
        game.ante_at = None;
        game.dealt_at = None;
        game.deck = None;
        game.remaining_cards = game.deck_size;
        game.pot = 0;
        game.bets.clear();
        game.history.clear();
        for player in &mut game.players {
            player.current_chips = player.initial_chips;
            player.held_chip_stack = None;
            player.chip_stack_rotations = Self::initial_chip_stack_rotations(player.initial_chips);
            player.gaze = Gaze::Opponent;
        }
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
        if game.dealt_at.is_some()
            || game.players[seat - 1].connection_id != Some(connection_id)
            || !game.players.iter().all(|player| player.connected)
            || started.elapsed()
                < Duration::from_millis(
                    preview_ms + PREVIEW_FADE_MS + SHUFFLE_MS + 2 * OPENING_BREAK_MS,
                )
        {
            return false;
        }

        if let Some(ante_at) = game.ante_at {
            if ante_at.elapsed() < Duration::from_millis(OPENING_BREAK_MS) {
                return false;
            }
            let mut deck: Vec<_> = (0..game.deck_size).collect();
            deck.shuffle(&mut rand::rng());
            game.deck = Some(deck.into());
            game.remaining_cards -= 2;
            game.dealt_at = Some(Instant::now());
            return true;
        }

        for player in &mut game.players {
            player.current_chips -= 1;
            // The ante removes one chip from the last reserve stack.
            let last_stack = (player.initial_chips - 1) / CHIPS_PER_STACK;
            if player.current_chips.is_multiple_of(CHIPS_PER_STACK)
                && player.held_chip_stack == Some(last_stack)
            {
                player.held_chip_stack = None;
            }
            if let Some(rotations) = player.chip_stack_rotations.get_mut(&last_stack) {
                rotations.pop();
                if rotations.is_empty() {
                    player.chip_stack_rotations.remove(&last_stack);
                }
            }
        }
        game.pot += 2;
        game.ante_at = Some(Instant::now());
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

    pub async fn place_bet(
        &self,
        id: &str,
        seat: usize,
        connection_id: u64,
        stack: u32,
        count: u32,
    ) -> Result<(), &'static str> {
        let mut games = self.games.lock().await;
        let game = games.get_mut(id).ok_or("Game not found")?;
        let player = game
            .players
            .iter()
            .find(|player| player.seat == seat && player.connection_id == Some(connection_id))
            .ok_or("Player connection replaced")?;
        if !game.players.iter().all(|player| player.connected)
            || game.opponent_card(seat, Instant::now()).is_none()
        {
            return Err(
                "Betting is unavailable until both players are connected and the cards are dealt.",
            );
        }
        let stack_chips = Self::stack_chip_count(game, player, stack);
        if count == 0 || count > player.current_chips || count > stack_chips {
            return Err("The selected stack does not have enough chips.");
        }
        if player.initial_chips - player.current_chips + count > BETTING_ZONE_CAPACITY {
            return Err("The betting zone is full.");
        }

        let player = &mut game.players[seat - 1];
        if count == stack_chips && player.held_chip_stack == Some(stack) {
            player.held_chip_stack = None;
        }
        let rotations = player
            .chip_stack_rotations
            .get_mut(&stack)
            .map(|rotations| rotations.split_off(rotations.len() - count as usize));
        if player
            .chip_stack_rotations
            .get(&stack)
            .is_some_and(Vec::is_empty)
        {
            player.chip_stack_rotations.remove(&stack);
        }
        player.current_chips -= count;
        game.pot += count;
        game.bets.push(Bet {
            seat,
            stack,
            count,
            rotations,
        });
        Ok(())
    }

    pub async fn set_held_chip_stack(
        &self,
        id: &str,
        seat: usize,
        connection_id: u64,
        stack: Option<u32>,
    ) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let Some(player) = game.players.iter().find(|player| {
            player.seat == seat && player.connection_id == Some(connection_id) && player.connected
        }) else {
            return false;
        };
        if player.held_chip_stack == stack
            || stack.is_some_and(|stack| {
                game.opening_started.is_none() || Self::stack_chip_count(game, player, stack) == 0
            })
        {
            return false;
        }
        game.players[seat - 1].held_chip_stack = stack;
        true
    }

    pub async fn set_chip_stack_rotations(
        &self,
        id: &str,
        seat: usize,
        connection_id: u64,
        stack: u32,
        mut rotations: Vec<f64>,
    ) -> bool {
        let mut games = self.games.lock().await;
        let Some(game) = games.get_mut(id) else {
            return false;
        };
        let Some(player) = game.players.iter().find(|player| {
            player.seat == seat && player.connection_id == Some(connection_id) && player.connected
        }) else {
            return false;
        };
        if game.opening_started.is_none()
            || rotations.is_empty()
            || rotations.len() != Self::stack_chip_count(game, player, stack) as usize
            || !rotations.iter().all(|angle| angle.is_finite())
        {
            return false;
        }
        for angle in &mut rotations {
            *angle = angle.rem_euclid(TAU);
        }
        if player.chip_stack_rotations.get(&stack) == Some(&rotations) {
            return false;
        }
        game.players[seat - 1]
            .chip_stack_rotations
            .insert(stack, rotations);
        true
    }

    fn stack_chip_count(game: &Game, player: &Player, stack: u32) -> u32 {
        let Some(offset) = stack.checked_mul(CHIPS_PER_STACK) else {
            return 0;
        };
        let available = player.initial_chips - u32::from(game.ante_at.is_some());
        let spent: u32 = game
            .bets
            .iter()
            .filter(|bet| bet.seat == player.seat && bet.stack == stack)
            .map(|bet| bet.count)
            .sum();
        available.saturating_sub(offset).min(CHIPS_PER_STACK) - spent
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
        explicit: bool,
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
                    player.held_chip_stack = None;
                    player.left = explicit;
                    player.reconnect_deadline = None;
                    let now = Instant::now();
                    if game.opening_started.is_some() {
                        game.restart_opening |= explicit;
                        let paused_at = *game.opening_paused_at.get_or_insert(now);
                        if explicit && game.opponent_card(seat, paused_at).is_none() {
                            Self::reset_opening(game);
                        }
                    }
                    if !explicit && (game.opening_started.is_some() || game.restart_opening) {
                        game.players[seat - 1].reconnect_deadline = Some(now + RECONNECT_GRACE);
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
                    initial_chips: [50, 42],
                },
                creator,
                1,
            )
            .await
            .unwrap()
    }

    async fn finish_ante_wait(service: &GameService, id: &str) {
        service.games.lock().await.get_mut(id).unwrap().ante_at =
            Some(Instant::now() - Duration::from_millis(OPENING_BREAK_MS));
        assert!(service.start_initial_deal(id, 1, 1).await);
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
            .opening_started = Some(Instant::now() - Duration::from_secs(20));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        let ante = service.get_game(&game.id).await.unwrap();
        assert_eq!(ante.pot, 2);
        assert_eq!(ante.remaining_cards, 20);
        assert!(!service.start_initial_deal(&game.id, 1, 1).await);
        finish_ante_wait(&service, &game.id).await;
        assert!(!service.start_initial_deal(&game.id, 1, 1).await);
        let game = service.get_game(&game.id).await.unwrap();
        assert_eq!(game.pot, 2);
        assert_eq!(game.players.map(|player| player.current_chips), [49, 41]);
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
    async fn accepted_bets_update_the_pot_and_both_players_without_overspending_a_stack() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        assert!(service.place_bet(&game.id, 1, 1, 0, 1).await.is_err());
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(20));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        finish_ante_wait(&service, &game.id).await;
        assert!(service.place_bet(&game.id, 1, 1, 0, 1).await.is_err());
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .dealt_at = Some(Instant::now() - Duration::from_secs(2));

        assert!(service.place_bet(&game.id, 1, 2, 0, 1).await.is_err());
        assert!(service.place_bet(&game.id, 1, 1, 0, 0).await.is_err());
        assert!(service.place_bet(&game.id, 1, 1, 4, 10).await.is_err());
        let (first, second) = tokio::join!(
            service.place_bet(&game.id, 1, 1, 0, 6),
            service.place_bet(&game.id, 1, 1, 0, 6)
        );
        assert_ne!(first.is_ok(), second.is_ok());
        assert!(service.place_bet(&game.id, 2, 2, 1, 4).await.is_ok());
        service
            .leave_connection(&game.id, Some(2), 2, false)
            .await
            .unwrap();
        assert!(service.place_bet(&game.id, 1, 1, 0, 4).await.is_err());

        let snapshot = service.get_game(&game.id).await.unwrap();
        assert_eq!(snapshot.pot, 12);
        assert_eq!(
            snapshot
                .players
                .each_ref()
                .map(|player| player.current_chips),
            [43, 37]
        );
        assert_eq!(snapshot.remaining_cards, 18);
        assert_eq!(
            serde_json::to_value(snapshot).unwrap()["bets"],
            serde_json::json!([
                {"seat": 1, "stack": 0, "count": 6, "rotations": game.players[0].chip_stack_rotations[&0][4..]},
                {"seat": 2, "stack": 1, "count": 4, "rotations": game.players[1].chip_stack_rotations[&1][6..]}
            ])
        );
    }

    #[tokio::test]
    async fn held_stack_is_shared_and_cleared_on_release_or_connection_change() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        assert!(!service.set_held_chip_stack(&game.id, 1, 1, Some(0)).await);
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        assert!(!service.set_held_chip_stack(&game.id, 1, 2, Some(0)).await);
        assert!(!service.set_held_chip_stack(&game.id, 1, 1, Some(10)).await);
        assert!(service.set_held_chip_stack(&game.id, 1, 1, Some(1)).await);
        assert!(!service.set_held_chip_stack(&game.id, 1, 1, Some(1)).await);
        let snapshot = serde_json::to_value(service.get_game(&game.id).await.unwrap()).unwrap();
        assert_eq!(snapshot["players"][0]["held_chip_stack"], 1);
        assert!(snapshot["players"][1]["held_chip_stack"].is_null());
        assert!(service.set_held_chip_stack(&game.id, 1, 1, None).await);
        assert!(
            service.get_game(&game.id).await.unwrap().players[0]
                .held_chip_stack
                .is_none()
        );

        assert!(service.set_held_chip_stack(&game.id, 1, 1, Some(1)).await);
        let (_, replacement) = service
            .join_player(
                &game.id,
                creator.user_id,
                &creator.display_name,
                &creator.avatar,
                3,
            )
            .await
            .unwrap();
        assert!(replacement.players[0].held_chip_stack.is_none());
        assert!(!service.set_held_chip_stack(&game.id, 1, 1, Some(1)).await);
        assert!(service.set_held_chip_stack(&game.id, 1, 3, Some(1)).await);
        let disconnected = service
            .leave_connection(&game.id, Some(1), 3, false)
            .await
            .unwrap();
        assert!(disconnected.players[0].held_chip_stack.is_none());
    }

    #[tokio::test]
    async fn rotated_stacks_are_shared_and_keep_their_angles_through_the_ante_and_bets() {
        let service = service();
        let game = create(&service, &guest()).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        let angles = (0..10)
            .map(|chip| f64::from(chip) / 10.0)
            .collect::<Vec<_>>();
        assert!(
            !service
                .set_chip_stack_rotations(&game.id, 1, 2, 4, angles.clone())
                .await
        );
        assert!(
            !service
                .set_chip_stack_rotations(&game.id, 1, 1, 4, vec![0.0; 9])
                .await
        );
        assert!(
            service
                .set_chip_stack_rotations(&game.id, 1, 1, 4, angles.clone())
                .await
        );
        assert!(
            !service
                .set_chip_stack_rotations(&game.id, 1, 1, 4, angles.clone())
                .await
        );
        let shared = serde_json::to_value(service.get_game(&game.id).await.unwrap()).unwrap();
        assert_eq!(
            shared["players"][0]["chip_stack_rotations"]["4"],
            serde_json::json!(angles)
        );
        assert_eq!(
            shared["players"][1]["chip_stack_rotations"]["4"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(20));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        finish_ante_wait(&service, &game.id).await;
        assert_eq!(
            service.get_game(&game.id).await.unwrap().players[0].chip_stack_rotations[&4],
            angles[..9]
        );
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .dealt_at = Some(Instant::now() - Duration::from_secs(2));
        assert!(service.place_bet(&game.id, 1, 1, 4, 3).await.is_ok());
        let snapshot = service.get_game(&game.id).await.unwrap();
        assert_eq!(snapshot.players[0].chip_stack_rotations[&4], angles[..6]);
        assert_eq!(snapshot.bets[0].rotations.as_deref(), Some(&angles[6..9]));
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
        assert_eq!(game.players[1].current_chips, 42);
        for player in &game.players {
            assert_eq!(player.chip_stack_rotations.len(), 5);
            for stack in 0..5 {
                let rotations = &player.chip_stack_rotations[&stack];
                assert_eq!(
                    rotations.len(),
                    (player.initial_chips - stack * 10).min(10) as usize
                );
                assert!(rotations.iter().all(|angle| (0.0..TAU).contains(angle)));
            }
        }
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
            .leave_connection(&game.id, Some(1), 1, false)
            .await
            .unwrap();
        assert!(
            !service
                .remove_if_empty(&game.id, remaining.empty_generation)
                .await
        );
        let empty = service
            .leave_connection(&game.id, Some(2), 2, false)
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
            .leave_connection(&game.id, Some(1), 1, false)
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
            .leave_connection(&game.id, Some(1), 2, false)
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
            .leave_connection(&game.id, Some(1), 1, false)
            .await
            .unwrap();
        service.join_spectator(&game.id).await.unwrap();
        service
            .leave_connection(&game.id, None, 3, false)
            .await
            .unwrap();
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
            .opening_started = Some(Instant::now() - Duration::from_secs(20));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        finish_ante_wait(&service, &game.id).await;

        let paused = service
            .leave_connection(&game.id, Some(1), 1, false)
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
        assert_eq!(resumed.players.map(|player| player.current_chips), [49, 41]);

        let (seat, _) = service
            .join_player(&game.id, creator.user_id, "Guest-one", "puppy", 5)
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(
            service
                .leave_connection(&game.id, Some(1), 4, false)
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
    async fn explicit_exit_resets_unfinished_opening_immediately() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        let opponent_id = Uuid::new_v4();
        service
            .join_player(&game.id, opponent_id, "Opponent", "puppy", 2)
            .await
            .unwrap();
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .opening_started = Some(Instant::now() - Duration::from_secs(20));
        assert!(service.start_initial_deal(&game.id, 1, 1).await);

        let waiting = service
            .leave_connection(&game.id, Some(2), 2, true)
            .await
            .unwrap();
        assert!(waiting.players[1].left);
        assert!(waiting.opening_started.is_none());
        assert!(waiting.opening_paused_at.is_none());
        assert!(waiting.ante_at.is_none());
        assert!(waiting.dealt_at.is_none());
        assert!(waiting.deck.is_none());
        assert_eq!(waiting.opening_round, game.opening_round + 1);
        assert_eq!(waiting.remaining_cards, waiting.deck_size);
        assert_eq!(waiting.pot, 0);
        assert!(
            waiting
                .players
                .iter()
                .all(|p| p.current_chips == p.initial_chips)
        );
        assert!(
            service
                .join_player(&game.id, Uuid::new_v4(), "Other", "puppy", 3)
                .await
                .is_err()
        );

        let (seat, restarted) = service
            .join_player(&game.id, opponent_id, "Opponent", "puppy", 4)
            .await
            .unwrap();
        assert_eq!(seat, Some(2));
        assert!(restarted.opening_started.is_some());
        assert_eq!(restarted.opening_round, waiting.opening_round);
    }

    #[tokio::test]
    async fn explicit_exit_restarts_the_opening_when_the_same_player_returns() {
        let service = service();
        let creator = guest();
        let game = create(&service, &creator).await;
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        {
            let mut games = service.games.lock().await;
            games.get_mut(&game.id).unwrap().opening_started =
                Some(Instant::now() - Duration::from_secs(20));
        }
        assert!(service.start_initial_deal(&game.id, 1, 1).await);
        finish_ante_wait(&service, &game.id).await;
        service
            .games
            .lock()
            .await
            .get_mut(&game.id)
            .unwrap()
            .dealt_at = Some(Instant::now() - Duration::from_secs(2));
        assert!(service.place_bet(&game.id, 1, 1, 0, 3).await.is_ok());
        let snapshot = service
            .leave_connection(&game.id, Some(1), 1, true)
            .await
            .unwrap();
        assert!(snapshot.players[0].left);
        assert!(!snapshot.players[0].disconnected);
        assert!(!snapshot.players[0].connected);
        assert!(snapshot.players[0].reconnect_deadline.is_none());
        assert_eq!(snapshot.pot, 5);
        let (seat, rejoined) = service
            .join_player(
                &game.id,
                creator.user_id,
                &creator.display_name,
                &creator.avatar,
                3,
            )
            .await
            .unwrap();
        assert_eq!(seat, Some(1));
        assert!(rejoined.players[0].connected);
        assert!(!rejoined.players[0].left);
        assert_eq!(rejoined.opening_round, snapshot.opening_round + 1);
        assert!(rejoined.opening_started.is_some());
        assert!(rejoined.opening_paused_at.is_none());
        assert!(rejoined.ante_at.is_none());
        assert!(rejoined.dealt_at.is_none());
        assert!(rejoined.deck.is_none());
        assert_eq!(rejoined.remaining_cards, rejoined.deck_size);
        assert_eq!(rejoined.pot, 0);
        assert!(rejoined.bets.is_empty());
        assert!(
            rejoined
                .players
                .iter()
                .all(|player| player.current_chips == player.initial_chips)
        );
        assert_eq!(rejoined.spectators, 0);
        assert!(!service.start_initial_deal(&game.id, 1, 3).await);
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
            .leave_connection(&game.id, Some(1), 1, false)
            .await
            .unwrap();
        service
            .leave_connection(&game.id, Some(2), 2, false)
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
            .leave_connection(&game.id, Some(1), 1, false)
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
        let listed = service.list_games().await.pop().unwrap();
        assert_eq!(listed.creator_display_name, game.creator_display_name);
        assert_eq!(
            listed.players[0].display_name.as_deref(),
            Some("Replacement")
        );
    }
}
