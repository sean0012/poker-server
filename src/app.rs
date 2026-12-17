use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    extract::{
        Path, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware,
    response::Response,
    routing::get,
};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use tokio::sync::{Mutex, broadcast};

use crate::{
    log::{log_activity, log_request},
    models::{CreateGame, Game, Role, ServerEvent},
    service::{GameService, RECONNECT_GRACE},
    state::{AppState, GameUpdates, Games, GuestProfile, LobbyUpdate, NEXT_ACTIVITY_ID},
};
use uuid::Uuid;

const MAX_GAME_NAME_LENGTH: usize = 40;
const MAX_INITIAL_CHIPS: u32 = 50;
const SESSION_COOKIE_NAME: &str = "poker_session";
const EXIT_ROOM_CLOSE_CODE: u16 = 4000;

pub async fn run() {
    dotenvy::dotenv().ok();
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the Supabase PokerDev PostgreSQL database");
    let database = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&database_url)
        .await
        .expect("Failed to connect to the configured PostgreSQL database");
    sqlx::query("SELECT 1")
        .execute(&database)
        .await
        .expect("Could not verify the Supabase PokerDev PostgreSQL connection");

    let games: Games = Arc::new(Mutex::new(HashMap::new()));
    let updates: GameUpdates = Arc::new(Mutex::new(HashMap::new()));
    let state = AppState {
        games,
        game_updates: updates,
        lobby_updates: broadcast::channel(32).0,
        database,
    };

    let app = Router::new()
        .route("/session", axum::routing::post(create_or_restore_session))
        .route("/games", get(list_games))
        .route("/games/live", get(watch_games))
        .route("/games/create", get(create_game))
        .route("/games/{game}", get(get_game_info))
        .route("/games/{game}/player", get(join_as_player))
        .route("/games/{game}/spectator", get(join_as_spectator))
        .layer(middleware::from_fn(log_request))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000")
        .await
        .expect("포트 바인딩 실패");

    println!("Server listening on port 3000");

    axum::serve(listener, app).await.expect("서버 실행 실패");
}

async fn create_or_restore_session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<
    (
        [(axum::http::HeaderName, HeaderValue); 1],
        Json<crate::models::SessionResponse>,
    ),
    ApiError,
> {
    let existing_token = get_cookie(&headers, SESSION_COOKIE_NAME);
    let existing_profile = match existing_token.as_deref() {
        Some(token) => find_guest_session(&state, token).await?,
        None => None,
    };

    let (token, profile) = if let Some(profile) = existing_profile {
        (
            existing_token.expect("existing token must be present"),
            profile,
        )
    } else {
        let user_id = Uuid::new_v4();
        let profile = GuestProfile {
            user_id,
            display_name: format!("Guest-{}", &user_id.simple().to_string()[..6]),
            avatar: "puppy".to_string(),
        };
        let token = Uuid::new_v4().simple().to_string();
        let mut transaction = state.database.begin().await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database operation failed",
            )
        })?;

        sqlx::query("INSERT INTO users (id, display_name) VALUES ($1, $2)")
            .bind(profile.user_id)
            .bind(&profile.display_name)
            .execute(&mut *transaction)
            .await
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Database operation failed",
                )
            })?;

        sqlx::query(
            "INSERT INTO sessions (user_id, token_hash, auth_level, expires_at) \
                 VALUES ($1, digest($2, 'sha256'), 'guest', now() + interval '30 days')",
        )
        .bind(profile.user_id)
        .bind(&token)
        .execute(&mut *transaction)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database operation failed",
            )
        })?;

        transaction.commit().await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database operation failed",
            )
        })?;
        (token, profile)
    };
    let secure = std::env::var("COOKIE_SECURE")
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let secure_attribute = if secure { "; Secure" } else { "" };
    let cookie = HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax{secure_attribute}"
    ))
    .expect("session cookie header must be valid");

    Ok((
        [(axum::http::header::SET_COOKIE, cookie)],
        Json(crate::models::SessionResponse {
            user_id: profile.user_id,
            display_name: profile.display_name,
            avatar: profile.avatar,
        }),
    ))
}

async fn find_guest_session(
    state: &AppState,
    token: &str,
) -> Result<Option<GuestProfile>, ApiError> {
    let profile = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT u.id, COALESCE(u.display_name, 'Guest-' || \
         left(replace(u.id::text, '-', ''), 6)) \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = digest($1, 'sha256') \
           AND s.auth_level = 'guest' AND s.revoked_at IS NULL \
           AND s.expires_at > now() AND u.status = 'active'",
    )
    .bind(token)
    .fetch_optional(&state.database)
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database operation failed",
        )
    })?;

    let Some((user_id, display_name)) = profile else {
        return Ok(None);
    };

    sqlx::query(
        "UPDATE sessions SET last_seen_at = now() \
         WHERE token_hash = digest($1, 'sha256')",
    )
    .bind(token)
    .execute(&state.database)
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database operation failed",
        )
    })?;
    sqlx::query("UPDATE users SET last_seen_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&state.database)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database operation failed",
            )
        })?;

    Ok(Some(GuestProfile {
        user_id,
        display_name,
        avatar: "puppy".to_string(),
    }))
}

fn get_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(axum::http::header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then(|| value.to_string()))
}

async fn session_profile_from_cookie(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<GuestProfile, (StatusCode, &'static str)> {
    let token = get_cookie(headers, SESSION_COOKIE_NAME)
        .ok_or((StatusCode::UNAUTHORIZED, "Guest session required"))?;
    find_guest_session(state, &token)
        .await?
        .ok_or((StatusCode::UNAUTHORIZED, "Guest session expired"))
}

async fn create_game(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let profile = session_profile_from_cookie(&state, &headers).await?;
    Ok(ws.on_upgrade(move |mut socket| async move {
        let connection_id = NEXT_ACTIVITY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let input = match tokio::time::timeout(Duration::from_secs(10), socket.recv()).await {
            Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<CreateGame>(&text).ok(),
            _ => None,
        };
        let result = match input {
            Some(input) => match validate_game(&input) {
                Ok(()) => {
                    GameService::new(state.games.clone())
                        .create_game(input, &profile, connection_id)
                        .await
                }
                Err(message) => Err(message),
            },
            None => Err("Invalid game creation request"),
        };
        match result {
            Ok(game) => {
                let _ = state.lobby_updates.send(LobbyUpdate::Rooms);
                log_activity(
                    "game_created",
                    serde_json::json!({
                        "game": game.id, "name": game.name, "deck_size": game.deck_size,
                        "initial_chips": game.players.iter().map(|player| player.initial_chips).collect::<Vec<_>>(),
                    }),
                );
                handle_connection(
                    socket,
                    game.id.clone(),
                    profile,
                    state,
                    Role::Player,
                    Some(game),
                    connection_id,
                )
                .await;
            }
            Err(message) => {
                let _ = send_event(&mut socket, &ServerEvent::Error { message }).await;
                let _ = socket.send(Message::Close(None)).await;
            }
        }
    }))
}

fn validate_game(input: &CreateGame) -> Result<(), &'static str> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > MAX_GAME_NAME_LENGTH {
        return Err("Invalid game name");
    }
    if input.deck_size == 0 || input.deck_size % 10 != 0 {
        return Err("Deck size must be a positive multiple of 10");
    }
    if input.initial_chips.contains(&0) {
        return Err("Initial chips must be greater than zero");
    }
    if input
        .initial_chips
        .iter()
        .any(|&chips| chips > MAX_INITIAL_CHIPS)
    {
        return Err("Initial chips must be at most 50 per player");
    }
    Ok(())
}

async fn list_games(State(state): State<AppState>) -> Json<Vec<Game>> {
    let service = GameService::new(state.games);
    Json(service.list_games().await)
}

async fn watch_games(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| stream_games(socket, state))
}

async fn stream_games(mut socket: WebSocket, state: AppState) {
    let mut updates = state.lobby_updates.subscribe();
    let service = GameService::new(state.games.clone());
    let mut spectators = HashMap::new();
    let mut spectators_dirty = false;
    let period = Duration::from_secs(5);
    let mut batches = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    batches.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    if send_game_list(&mut socket, &service, &mut spectators, true)
        .await
        .is_err()
    {
        return;
    }

    loop {
        let include_spectators = tokio::select! {
            message = socket.recv() => match message {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                _ => continue,
            },
            update = updates.recv() => match update {
                Ok(LobbyUpdate::Rooms) => false,
                Ok(LobbyUpdate::Spectators) => {
                    spectators_dirty = true;
                    continue;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    spectators_dirty = true;
                    false
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = batches.tick() => {
                if !std::mem::take(&mut spectators_dirty) {
                    continue;
                }
                true
            }
        };
        if send_game_list(&mut socket, &service, &mut spectators, include_spectators)
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn send_game_list(
    socket: &mut WebSocket,
    service: &GameService,
    spectators: &mut HashMap<String, usize>,
    include_spectators: bool,
) -> Result<(), axum::Error> {
    let mut games = service.list_games().await;
    preserve_spectator_counts(&mut games, spectators, include_spectators);
    let text = serde_json::to_string(&games).expect("Game list serialization failed");
    socket.send(Message::Text(text.into())).await
}

fn preserve_spectator_counts(
    games: &mut [Game],
    spectators: &mut HashMap<String, usize>,
    include_spectators: bool,
) {
    for game in games.iter_mut() {
        if !include_spectators {
            game.spectators = spectators.get(&game.id).copied().unwrap_or(0);
        }
    }
    *spectators = games
        .iter()
        .map(|game| (game.id.clone(), game.spectators))
        .collect();
}

async fn get_game_info(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Game>, ApiError> {
    let service = GameService::new(state.games);
    let game = service
        .get_game(&id)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Game not found"))?;

    Ok(Json(game))
}

async fn join_as_player(
    Path(id): Path<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    join(id, state, headers, ws, Role::Player).await
}

async fn join_as_spectator(
    Path(id): Path<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    join(id, state, headers, ws, Role::Spectator).await
}

async fn join(
    id: String,
    state: AppState,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    role: Role,
) -> Result<Response, ApiError> {
    let profile = session_profile_from_cookie(&state, &headers).await?;
    let service = GameService::new(state.games.clone());
    if !service.game_exists(&id).await {
        return Err((StatusCode::NOT_FOUND, "Game not found"));
    }

    Ok(ws.on_upgrade(move |socket| {
        let connection_id = NEXT_ACTIVITY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        handle_connection(socket, id, profile, state, role, None, connection_id)
    }))
}

async fn handle_connection(
    mut socket: WebSocket,
    id: String,
    profile: GuestProfile,
    state: AppState,
    role: Role,
    created_game: Option<Game>,
    connection_id: u64,
) {
    let activity = |event: &str, seat: Option<usize>, details: serde_json::Value| {
        log_activity(
            event,
            serde_json::json!({
                "connection_id": connection_id, "game": id, "user_id": profile.user_id, "role": role,
                "seat": seat, "details": details,
            }),
        );
    };
    activity("websocket_connected", None, serde_json::json!({}));

    let mut update_channels = state.game_updates.lock().await;
    let mut update_receiver = {
        update_channels
            .entry(id.clone())
            .or_insert_with(|| broadcast::channel(32).0)
            .subscribe()
    };

    let joining_existing_game = created_game.is_none();
    let admission = if let Some(game) = created_game {
        Ok((Some(1), game))
    } else {
        let service = GameService::new(state.games.clone());
        match role {
            Role::Player => match service
                .join_player(
                    &id,
                    profile.user_id,
                    &profile.display_name,
                    &profile.avatar,
                    connection_id,
                )
                .await
            {
                Ok((seat, game)) => Ok((seat, game)),
                Err(message) => Err(message),
            },
            Role::Spectator => match service.join_spectator(&id).await {
                Ok(game) => Ok((None, game)),
                Err(message) => Err(message),
            },
        }
    };

    if admission.is_err() && !GameService::new(state.games.clone()).game_exists(&id).await {
        update_channels.remove(&id);
    }
    drop(update_channels);

    let (seat, snapshot) = match admission {
        Ok(value) => value,
        Err(message) => {
            activity(
                "join_rejected",
                None,
                serde_json::json!({"reason": message}),
            );
            let event = ServerEvent::Error { message };
            let _ = send_event(&mut socket, &event).await;
            let _ = socket.send(Message::Close(None)).await;
            activity(
                "websocket_disconnected",
                None,
                serde_json::json!({"reason": "join_rejected"}),
            );
            return;
        }
    };

    activity("game_joined", seat, serde_json::json!({}));
    if joining_existing_game {
        let _ = state.lobby_updates.send(if seat.is_some() {
            LobbyUpdate::Rooms
        } else {
            LobbyUpdate::Spectators
        });
    }
    let opening_now = snapshot
        .opening_paused_at
        .unwrap_or_else(tokio::time::Instant::now);
    let event = ServerEvent::Joined {
        role: if seat.is_some() {
            Role::Player
        } else {
            Role::Spectator
        },
        seat,
        opening_elapsed_ms: snapshot
            .opening_started
            .map(|started| (opening_now - started).as_millis() as u64),
        deal_elapsed_ms: snapshot
            .dealt_at
            .map(|dealt| (opening_now - dealt).as_millis() as u64),
        opponent_card: seat.and_then(|seat| snapshot.opponent_card(seat, opening_now)),
        game: snapshot,
    };

    let mut disconnect_reason = "stream_ended";
    match send_event(&mut socket, &event).await {
        Ok(()) => {
            activity(
                "websocket_sent",
                seat,
                serde_json::json!({"type": "joined"}),
            );
            if let Some(channel) = state.game_updates.lock().await.get(&id) {
                let _ = channel.send(());
            }

            loop {
                tokio::select! {
                    incoming = socket.recv() => {
                        match incoming {
                            Some(Ok(message)) => {
                        let (kind, bytes) = match &message {
                            Message::Text(value) => ("text", value.len()),
                            Message::Binary(value) => ("binary", value.len()),
                            Message::Ping(value) => ("ping", value.len()),
                            Message::Pong(value) => ("pong", value.len()),
                            Message::Close(_) => ("close", 0),
                        };
                        activity(
                            "websocket_received",
                            seat,
                            serde_json::json!({"type": kind, "bytes": bytes}),
                        );
                        if let (Some(seat), Message::Text(text)) = (seat, &message) {
                            let service = GameService::new(state.games.clone());
                            if let Ok(action) = serde_json::from_str::<PlayerAction>(text.as_str()) {
                                let changed = match action {
                                    PlayerAction::SetGaze { gaze } => {
                                        service.set_gaze(&id, seat, connection_id, gaze).await
                                    }
                                    PlayerAction::SetHeldChipStack { stack } => {
                                        service.set_held_chip_stack(&id, seat, connection_id, stack).await
                                    }
                                    PlayerAction::SetChipStackRotations { stack, rotations } => {
                                        service.set_chip_stack_rotations(&id, seat, connection_id, stack, rotations).await
                                    }
                                    PlayerAction::PlaceBet { stack, count } => {
                                        match service.place_bet(&id, seat, connection_id, stack, count).await {
                                            Ok(()) => true,
                                            Err(message) => {
                                                if send_event(&mut socket, &ServerEvent::BetRejected { message }).await.is_err() {
                                                    disconnect_reason = "send_error";
                                                    break;
                                                }
                                                false
                                            }
                                        }
                                    }
                                };
                                if changed {
                                    if let Some(channel) = state.game_updates.lock().await.get(&id) {
                                        let _ = channel.send(());
                                    }
                                }
                            }
                            match text.as_str() {
                                "start_initial_deal" if service.start_initial_deal(&id, seat, connection_id).await => {
                                    if let Some(channel) = state.game_updates.lock().await.get(&id) {
                                        let _ = channel.send(());
                                    }
                                }
                                "reveal_opponent_card" => {
                                    if let Some(card) = service.reveal_opponent_card(&id, seat, connection_id).await {
                                        if send_event(&mut socket, &ServerEvent::OpponentCard { card }).await.is_err() {
                                            disconnect_reason = "send_error";
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Message::Close(frame) = message {
                            disconnect_reason = if frame.is_some_and(|frame| frame.code == EXIT_ROOM_CLOSE_CODE) {
                                "explicit_leave"
                            } else {
                                "client_close"
                            };
                            break;
                        }
                            }
                            Some(Err(error)) => {
                                activity(
                                    "websocket_error",
                                    seat,
                                    serde_json::json!({"operation": "receive", "error": error.to_string()}),
                                );
                                disconnect_reason = "receive_error";
                                break;
                            }
                            None => break,
                        }
                    }
                    update = update_receiver.recv() => {
                        match update {
                            update @ (Ok(()) | Err(broadcast::error::RecvError::Lagged(_))) => {
                                if let Err(broadcast::error::RecvError::Lagged(skipped)) = update {
                                    activity(
                                        "websocket_update_lagged",
                                        seat,
                                        serde_json::json!({"skipped": skipped}),
                                    );
                                }
                                if let Ok(game) = GameService::new(state.games.clone()).get_game(&id).await {
                                    if seat.is_some_and(|seat| game.players[seat - 1].connection_id != Some(connection_id)) {
                                        let _ = send_event(&mut socket, &ServerEvent::Error { message: "Player connection replaced" }).await;
                                        disconnect_reason = "connection_replaced";
                                        break;
                                    }
                                    if let Err(error) = send_event(&mut socket, &ServerEvent::GameUpdated { game }).await {
                                        activity(
                                            "websocket_error",
                                            seat,
                                            serde_json::json!({"operation": "send_update", "error": error.to_string()}),
                                        );
                                        disconnect_reason = "send_error";
                                        break;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                let _ = send_event(&mut socket, &ServerEvent::Error { message: "Game closed because all players left" }).await;
                                let _ = socket.send(Message::Close(None)).await;
                                break;
                            },
                        }
                    }
                }
            }
        }
        Err(error) => {
            activity(
                "websocket_error",
                seat,
                serde_json::json!({"operation": "send", "error": error.to_string()}),
            );
            disconnect_reason = "send_error";
        }
    }

    if let Some(game) = GameService::new(state.games.clone())
        .leave_connection(
            &id,
            seat,
            connection_id,
            disconnect_reason == "explicit_leave",
        )
        .await
    {
        let _ = state.lobby_updates.send(if seat.is_some() {
            LobbyUpdate::Rooms
        } else {
            LobbyUpdate::Spectators
        });
        if let Some(channel) = state.game_updates.lock().await.get(&id) {
            let _ = channel.send(());
        }
        if let Some(seat) = seat {
            if let Some(deadline) = game.players[seat - 1].reconnect_deadline {
                tokio::spawn(expire_player_reconnect(
                    state.clone(),
                    id.clone(),
                    seat,
                    deadline,
                ));
            }
            if game.players.iter().all(|player| !player.connected) {
                tokio::spawn(expire_empty_game(
                    state.clone(),
                    id.clone(),
                    game.empty_generation,
                ));
            }
        }
    }
    activity("game_left", seat, serde_json::json!({}));
    activity(
        "websocket_disconnected",
        seat,
        serde_json::json!({"reason": disconnect_reason}),
    );
}

async fn expire_player_reconnect(
    state: AppState,
    id: String,
    seat: usize,
    deadline: tokio::time::Instant,
) {
    tokio::time::sleep_until(deadline).await;
    if GameService::new(state.games.clone())
        .expire_reconnect(&id, seat, deadline)
        .await
    {
        if let Some(channel) = state.game_updates.lock().await.get(&id) {
            let _ = channel.send(());
        }
    }
}

async fn expire_empty_game(state: AppState, id: String, generation: u64) {
    tokio::time::sleep(RECONNECT_GRACE).await;
    // Serialize admission and deletion so no receiver is attached to an orphan channel.
    let mut channels = state.game_updates.lock().await;
    if GameService::new(state.games.clone())
        .remove_if_empty(&id, generation)
        .await
    {
        channels.remove(&id);
        let _ = state.lobby_updates.send(LobbyUpdate::Rooms);
        log_activity("game_deleted", serde_json::json!({"game": id}));
    }
}

async fn send_event(socket: &mut WebSocket, event: &ServerEvent) -> Result<(), axum::Error> {
    let text = serde_json::to_string(event).expect("서버 이벤트 JSON 직렬화 실패");

    socket.send(Message::Text(text.into())).await
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PlayerAction {
    SetGaze { gaze: crate::models::Gaze },
    SetHeldChipStack { stack: Option<u32> },
    SetChipStackRotations { stack: u32, rotations: Vec<f64> },
    PlaceBet { stack: u32, count: u32 },
}

type ApiError = (StatusCode, &'static str);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_creation_input() {
        let mut input = CreateGame {
            name: " test ".into(),
            deck_size: 20,
            initial_chips: [10, 20],
        };
        assert!(validate_game(&input).is_ok());
        input.name = " ".into();
        assert!(validate_game(&input).is_err());
        input.name = "a".repeat(41);
        assert!(validate_game(&input).is_err());
        input.name = "test".into();
        input.deck_size = 15;
        assert!(validate_game(&input).is_err());
        input.deck_size = 0;
        assert!(validate_game(&input).is_err());
        input.deck_size = 20;
        input.initial_chips = [0, 20];
        assert!(validate_game(&input).is_err());
        input.initial_chips = [50, 50];
        assert!(validate_game(&input).is_ok());
        input.initial_chips = [50, 51];
        assert!(validate_game(&input).is_err());
    }

    #[tokio::test]
    async fn grace_expiry_removes_room_and_closes_update_channel() {
        let state = AppState {
            games: Arc::new(Mutex::new(HashMap::new())),
            game_updates: Arc::new(Mutex::new(HashMap::new())),
            lobby_updates: broadcast::channel(32).0,
            database: PgPoolOptions::new()
                .connect_lazy("postgres://localhost/unused")
                .unwrap(),
        };
        let service = GameService::new(state.games.clone());
        let creator = GuestProfile {
            user_id: Uuid::new_v4(),
            display_name: "Guest".into(),
            avatar: "puppy".into(),
        };
        let game = service
            .create_game(
                CreateGame {
                    name: "test".into(),
                    deck_size: 20,
                    initial_chips: [10, 10],
                },
                &creator,
                1,
            )
            .await
            .unwrap();
        let (sender, mut receiver) = broadcast::channel(32);
        let mut lobby = state.lobby_updates.subscribe();
        let mut published_spectators = HashMap::new();
        let mut snapshot = service.list_games().await;
        preserve_spectator_counts(&mut snapshot, &mut published_spectators, true);
        service
            .join_player(&game.id, Uuid::new_v4(), "Opponent", "puppy", 2)
            .await
            .unwrap();
        service.join_spectator(&game.id).await.unwrap();
        let mut snapshot = service.list_games().await;
        preserve_spectator_counts(&mut snapshot, &mut published_spectators, false);
        assert!(snapshot[0].players[1].connected);
        assert_eq!(snapshot[0].spectators, 0);
        let mut snapshot = service.list_games().await;
        preserve_spectator_counts(&mut snapshot, &mut published_spectators, true);
        assert_eq!(snapshot[0].spectators, 1);
        state
            .game_updates
            .lock()
            .await
            .insert(game.id.clone(), sender);
        service
            .leave_connection(&game.id, Some(1), 1, false)
            .await
            .unwrap();
        let empty = service
            .leave_connection(&game.id, Some(2), 2, false)
            .await
            .unwrap();
        let expiry = tokio::spawn(expire_empty_game(
            state.clone(),
            game.id.clone(),
            empty.empty_generation,
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(service.game_exists(&game.id).await);
        assert_eq!(RECONNECT_GRACE, Duration::from_secs(10));
        expiry.await.unwrap();
        assert!(matches!(lobby.try_recv(), Ok(LobbyUpdate::Rooms)));
        assert!(!service.game_exists(&game.id).await);
        assert!(!state.game_updates.lock().await.contains_key(&game.id));
        assert!(matches!(
            receiver.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
    }
}
