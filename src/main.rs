mod bots;
mod dictionary;
mod game;
mod models;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, Request, State,
    },
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use game::Room;
use models::{ClientMessage, GamePhase, GameSettings, ServerMessage};
use rand::prelude::*;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tower_http::services::ServeDir;

type RoomMap = Arc<RwLock<HashMap<String, Arc<RwLock<Room>>>>>;

const VERSIONED_ASSETS: &[(&str, &str)] = &[
    ("href=\"/style.css\"", "style.css"),
    ("src=\"/qrcode.min.js\"", "qrcode.min.js"),
    ("src=\"/audio.js\"", "audio.js"),
    ("src=\"/dictionary.js\"", "dictionary.js"),
    ("src=\"/app.js\"", "app.js"),
    ("src=\"/feria-bridge.js\"", "feria-bridge.js"),
];

fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[derive(Clone, Default)]
struct AssetManifest {
    versions: Arc<HashMap<String, String>>,
    index_html: Option<Arc<String>>,
}

impl AssetManifest {
    fn load(public_dir: &Path) -> Self {
        let mut versions = HashMap::new();
        let mut index_html = std::fs::read_to_string(public_dir.join("index.html")).ok();

        for &(attr_ref, filename) in VERSIONED_ASSETS {
            let Ok(bytes) = std::fs::read(public_dir.join(filename)) else {
                continue;
            };
            let hash = fnv1a_64_hex(&bytes);
            versions.insert(format!("/{filename}"), hash.clone());

            if let (Some(html), Some(prefix)) = (index_html.as_mut(), attr_ref.strip_suffix('"')) {
                let versioned_ref = format!("{prefix}?v={hash}\"");
                *html = html.replace(attr_ref, &versioned_ref);
            }
        }

        Self {
            versions: Arc::new(versions),
            index_html: index_html.map(Arc::new),
        }
    }
}

#[derive(Clone)]
struct AppState {
    rooms: RoomMap,
    assets: AssetManifest,
}

#[derive(Debug, Deserialize)]
struct WsQuery {
    room: Option<String>,
    player_id: Option<String>,
    name: Option<String>,
    avatar: Option<String>,
    rounds_count: Option<u32>,
    countdown_seconds: Option<u32>,
    language_mode: Option<crate::models::LanguageMode>,
}

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(3000);

    let public_dir = Path::new("public");
    let state = AppState {
        rooms: Arc::new(RwLock::new(HashMap::new())),
        assets: AssetManifest::load(public_dir),
    };

    // Start background ticker for countdowns and bot behavior
    let ticker_state = state.clone();
    tokio::spawn(async move {
        run_game_ticker(ticker_state).await;
    });

    let app = build_app(state, public_dir);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    println!("🚀 Basta Mexicano Server running on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to bind port");

    axum::serve(listener, app).await.expect("Server failed");
}

fn build_app(state: AppState, public_dir: &Path) -> Router {
    let fallback_index = get(index_handler).with_state(state.clone());
    Router::new()
        .route("/", get(index_handler))
        .route("/index.html", get(index_handler))
        .route("/healthz", get(healthz_handler))
        .route("/health", get(healthz_handler))
        .route("/api/rooms/new", post(create_room_handler))
        .route("/ws", get(ws_handler))
        .fallback_service(ServeDir::new(public_dir).fallback(fallback_index))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            static_cache_headers,
        ))
        .layer(middleware::from_fn(security_headers))
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(state)
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    res
}

async fn static_cache_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let mut res = next.run(req).await;

    if res.headers().contains_key(header::CACHE_CONTROL) {
        return res;
    }

    if let Some(expected_hash) = state.assets.versions.get(&path) {
        let is_current_version = query
            .as_deref()
            .map(|q| {
                q.split('&')
                    .any(|pair| pair.strip_prefix("v=") == Some(expected_hash.as_str()))
            })
            .unwrap_or(false);

        let cache_value = if is_current_version
            && (res.status().is_success() || res.status() == StatusCode::NOT_MODIFIED)
        {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache, must-revalidate"
        };

        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_value));
    }

    res
}

async fn healthz_handler() -> &'static str {
    "OK"
}

async fn index_handler(State(state): State<AppState>) -> Response {
    let html_content = match &state.assets.index_html {
        Some(cached) => Some((**cached).clone()),
        None => tokio::fs::read_to_string("public/index.html").await.ok(),
    };

    let mut response = match html_content {
        Some(content) => Html(content).into_response(),
        None => (StatusCode::NOT_FOUND, "index.html not found").into_response(),
    };

    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    response
}

async fn create_room_handler(
    State(state): State<AppState>,
    body: Option<Json<GameSettings>>,
) -> Json<serde_json::Value> {
    let room_code = generate_room_code();
    let game_settings = body.map(|b| b.0).unwrap_or_default();
    let room = Arc::new(RwLock::new(Room::new(room_code.clone(), game_settings)));

    let mut rooms = state.rooms.write().await;
    rooms.insert(room_code.clone(), room);

    Json(serde_json::json!({
        "success": true,
        "room_code": room_code,
    }))
}

fn generate_room_code() -> String {
    let chars: Vec<char> = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".chars().collect();
    let mut rng = rand::rng();
    (0..6)
        .map(|_| chars[rng.random_range(0..chars.len())])
        .collect()
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<WsQuery>,
    State(state): State<AppState>,
) -> Response {
    ws.max_message_size(64 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, query, state))
}

async fn handle_socket(socket: WebSocket, query: WsQuery, state: AppState) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();

    // Forward outbound messages from channel to WebSocket
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg) {
                if sender.send(Message::Text(json.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut current_room_code = query.room.clone();
    let mut current_player_id = query.player_id.clone();

    // Auto-join if params are present in query
    if let (Some(code_param), Some(name)) = (&current_room_code, &query.name) {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            let _ = tx.send(ServerMessage::Error {
                message: "Por favor ingresa tu nombre para jugar".to_string(),
            });
        } else {
            let code = if code_param.trim().is_empty() {
                generate_room_code()
            } else {
                code_param.trim().to_uppercase()
            };
            current_room_code = Some(code.clone());
            let avatar = query.avatar.clone().unwrap_or_else(|| "🤠".to_string());
            let room_opt = {
                let mut rooms = state.rooms.write().await;
                if !rooms.contains_key(&code) {
                    let mut initial_settings = GameSettings::default();
                    if let Some(r) = query.rounds_count {
                        if r > 0 {
                            initial_settings.rounds_count = r;
                        }
                    }
                    if let Some(c) = query.countdown_seconds {
                        if c > 0 {
                            initial_settings.countdown_seconds = c;
                        }
                    }
                    if let Some(ref l) = query.language_mode {
                        initial_settings.language_mode = l.clone();
                    }
                    let new_room = Arc::new(RwLock::new(Room::new(code.clone(), initial_settings)));
                    rooms.insert(code.clone(), new_room);
                }
                rooms.get(&code).cloned()
            };

            if let Some(room_arc) = room_opt {
                let mut room = room_arc.write().await;
                let pid = room.reconnect_or_add_player(
                    query.player_id.as_deref(),
                    trimmed_name.to_string(),
                    avatar,
                );
                room.subscribers.insert(pid.clone(), tx.clone());
                current_player_id = Some(pid);
                room.broadcast_state();
            }
        }
    }

    // Process incoming client messages
    while let Some(Ok(msg)) = receiver.next().await {
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            _ => continue,
        };

        let client_msg: ClientMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("Failed to parse client message: {} | raw: {}", e, text);
                continue;
            }
        };

        match client_msg {
            ClientMessage::Join {
                player_name,
                avatar,
                player_id,
            } => {
                let trimmed = player_name.trim();
                if trimmed.is_empty() {
                    let _ = tx.send(ServerMessage::Error {
                        message: "Por favor ingresa tu nombre para jugar".to_string(),
                    });
                    continue;
                }
                let code = current_room_code
                    .clone()
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or_else(generate_room_code)
                    .to_uppercase();
                current_room_code = Some(code.clone());

                let room_arc = {
                    let mut rooms = state.rooms.write().await;
                    rooms
                        .entry(code.clone())
                        .or_insert_with(|| {
                            let mut initial_settings = GameSettings::default();
                            if let Some(r) = query.rounds_count {
                                if r > 0 {
                                    initial_settings.rounds_count = r;
                                }
                            }
                            if let Some(c) = query.countdown_seconds {
                                if c > 0 {
                                    initial_settings.countdown_seconds = c;
                                }
                            }
                            if let Some(l) = query.language_mode.clone() {
                                initial_settings.language_mode = l;
                            }
                            Arc::new(RwLock::new(Room::new(code.clone(), initial_settings)))
                        })
                        .clone()
                };

                let mut room = room_arc.write().await;
                let pid =
                    room.reconnect_or_add_player(player_id.as_deref(), trimmed.to_string(), avatar);
                room.subscribers.insert(pid.clone(), tx.clone());
                current_player_id = Some(pid);
                room.broadcast_state();
            }
            ClientMessage::UpdateSettings { settings } => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.settings = settings;
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::AddBot { personality } => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.add_bot(personality);
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::LeaveRoom { player_id } | ClientMessage::RemovePlayer { player_id } => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.remove_player(&player_id);
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::StartGame => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        if let Err(err) = room.start_game() {
                            let _ = tx.send(ServerMessage::Error {
                                message: err.to_string(),
                            });
                        } else {
                            room.broadcast_state();
                        }
                    }
                }
            }
            ClientMessage::SubmitField { category_id, text } => {
                if let (Some(code), Some(pid)) = (&current_room_code, &current_player_id) {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.submit_field(pid, &category_id, &text);
                    }
                }
            }
            ClientMessage::SubmitAll { answers } => {
                if let (Some(code), Some(pid)) = (&current_room_code, &current_player_id) {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.submit_all(pid, answers);
                    }
                }
            }
            ClientMessage::CallBasta => {
                if let (Some(code), Some(pid)) = (&current_room_code, &current_player_id) {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        match room.call_basta(pid) {
                            Ok(caller_name) => {
                                let seconds = room.countdown_remaining.unwrap_or(10);
                                room.broadcast(ServerMessage::BastaTriggered {
                                    caller_id: pid.clone(),
                                    caller_name,
                                    seconds_remaining: seconds,
                                });
                                room.broadcast_state();
                            }
                            Err(err) => {
                                let _ = tx.send(ServerMessage::Error {
                                    message: err.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            ClientMessage::VoteAnswer {
                target_player_id,
                category_id,
                approve,
            } => {
                if let (Some(code), Some(pid)) = (&current_room_code, &current_player_id) {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.vote_answer(pid, &target_player_id, &category_id, approve);
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::NextRound => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.finish_round_and_next();
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::RestartGame => {
                if let Some(code) = &current_room_code {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let mut room = room_arc.write().await;
                        room.phase = GamePhase::Lobby;
                        room.current_round = 0;
                        room.current_letter = None;
                        room.history.clear();
                        room.latest_round_review = None;
                        for p in &mut room.players {
                            p.total_score = 0;
                            p.current_answers.clear();
                            p.basta_called = false;
                        }
                        room.broadcast_state();
                    }
                }
            }
            ClientMessage::SendQuip { message } => {
                if let (Some(code), Some(pid)) = (&current_room_code, &current_player_id) {
                    let rooms = state.rooms.read().await;
                    if let Some(room_arc) = rooms.get(code) {
                        let room = room_arc.read().await;
                        if let Some(player) = room.players.iter().find(|p| p.id == *pid) {
                            room.broadcast(ServerMessage::ChatQuip {
                                player_name: player.name.clone(),
                                avatar: player.avatar.clone(),
                                message,
                            });
                        }
                    }
                }
            }
            ClientMessage::Ping => {
                let _ = tx.send(ServerMessage::Pong);
            }
        }
    }

    // Cleanup on disconnect
    if let (Some(code), Some(pid)) = (current_room_code, current_player_id) {
        let rooms = state.rooms.read().await;
        if let Some(room_arc) = rooms.get(&code) {
            let mut room = room_arc.write().await;
            room.subscribers.remove(&pid);
            if let Some(p) = room.players.iter_mut().find(|p| p.id == pid) {
                p.connected = false;
            }
            room.broadcast_state();
        }
    }
}

async fn run_game_ticker(state: AppState) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        interval.tick().await;

        let room_arcs: Vec<Arc<RwLock<Room>>> = {
            let rooms = state.rooms.read().await;
            rooms.values().cloned().collect()
        };

        for room_arc in room_arcs {
            let mut room = room_arc.write().await;

            match room.phase {
                GamePhase::BastaCountdown => {
                    let remaining = room.countdown_remaining.unwrap_or(0);
                    if remaining <= 1 {
                        room.trigger_review();
                        room.broadcast_state();
                    } else {
                        let next = remaining - 1;
                        room.countdown_remaining = Some(next);
                        room.broadcast(ServerMessage::TimerTick {
                            phase: GamePhase::BastaCountdown,
                            seconds_remaining: next,
                        });
                    }
                }
                GamePhase::Reviewing => {
                    let remaining = room.review_remaining.unwrap_or(0);
                    if remaining <= 1 {
                        room.finish_round_and_next();
                        room.broadcast_state();
                    } else {
                        let next = remaining - 1;
                        room.review_remaining = Some(next);
                        room.broadcast(ServerMessage::TimerTick {
                            phase: GamePhase::Reviewing,
                            seconds_remaining: next,
                        });
                    }
                }
                GamePhase::Playing => {
                    room.round_elapsed_seconds += 1;
                    // Bots wait at least 45 seconds before considering calling basta,
                    // ensuring human players have ample time to write their answers without feeling rushed!
                    let has_bots = room.players.iter().any(|p| p.is_bot);
                    if has_bots && room.round_elapsed_seconds >= 45 {
                        let mut rng = rand::rng();
                        // 4% chance per second once 45 seconds have passed (typical round: 45-65 seconds)
                        if rng.random_bool(0.04) {
                            if let Some(bot) = room
                                .players
                                .iter()
                                .find(|p| p.is_bot && !p.current_answers.is_empty())
                            {
                                let bot_id = bot.id.clone();
                                if let Ok(caller_name) = room.call_basta(&bot_id) {
                                    let seconds = room.countdown_remaining.unwrap_or(10);
                                    room.broadcast(ServerMessage::BastaTriggered {
                                        caller_id: bot_id,
                                        caller_name,
                                        seconds_remaining: seconds,
                                    });
                                    room.broadcast_state();
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_app() -> (Router, AppState) {
        let public_dir = Path::new("public");
        let state = AppState {
            rooms: Arc::new(RwLock::new(HashMap::new())),
            assets: AssetManifest::load(public_dir),
        };
        let app = build_app(state.clone(), public_dir);
        (app, state)
    }

    #[test]
    fn fnv1a_64_hex_changes_with_content() {
        let h1 = fnv1a_64_hex(b"hello world");
        let h2 = fnv1a_64_hex(b"hello world!");
        assert_eq!(h1.len(), 16);
        assert_eq!(h2.len(), 16);
        assert_ne!(h1, h2);
    }

    #[tokio::test]
    async fn index_and_spa_fallback_set_no_store_and_rewrite_local_assets() {
        let (app, state) = test_app();

        for path in ["/", "/index.html", "/nonexistent-spa-route"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();

            assert_eq!(res.status(), StatusCode::OK, "path {path}");
            assert_eq!(
                res.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache, no-store, must-revalidate"),
                "path {path}"
            );
            assert_eq!(
                res.headers()
                    .get(header::PRAGMA)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache"),
                "path {path}"
            );
            assert_eq!(
                res.headers()
                    .get(header::EXPIRES)
                    .and_then(|v| v.to_str().ok()),
                Some("0"),
                "path {path}"
            );
            assert_eq!(
                res.headers()
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff"),
                "path {path}"
            );
            assert_eq!(
                res.headers()
                    .get(header::X_FRAME_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("SAMEORIGIN"),
                "path {path}"
            );
            assert_eq!(
                res.headers()
                    .get(header::REFERRER_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some("strict-origin-when-cross-origin"),
                "path {path}"
            );

            let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();

            for &(attr_ref, filename) in VERSIONED_ASSETS {
                let expected_hash = state
                    .assets
                    .versions
                    .get(&format!("/{filename}"))
                    .expect("asset hash missing");
                let prefix = attr_ref.strip_suffix('"').unwrap();
                let expected_ref = format!("{prefix}?v={expected_hash}\"");
                assert!(
                    html.contains(&expected_ref),
                    "path {path} missing {expected_ref}"
                );
            }

            assert!(
                html.contains("src=\"https://pinguxx.github.io/la-feria/feria-bridge.js\""),
                "path {path} modified external feria-bridge script"
            );
        }
    }

    #[tokio::test]
    async fn asset_cache_headers_match_version_query() {
        let (app, state) = test_app();
        let app_hash = state.assets.versions.get("/app.js").unwrap();

        let versioned = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/app.js?v={app_hash}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(versioned.status(), StatusCode::OK);
        assert_eq!(
            versioned
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );

        for uri in ["/app.js", "/app.js?v=stale"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "uri {uri}");
            assert_eq!(
                res.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache, must-revalidate"),
                "uri {uri}"
            );
        }
    }
}
