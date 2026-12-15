use std::collections::{BTreeMap, BTreeSet, VecDeque};

use raikan::adapters::explain::PlanTable;
use raikan::adapters::notes::NoteLog;
use raikan::adapters::text::{self, Names};
use raikan::adapters::web::{self, Hub, LiveDecision, Session};
use raikan::agent::{Agent, BotAgent, Config};
use raikan::domain::{CardId, CardSet, Seat};
use raikan::engine::{self, Action, EndReason, Event, GameState};
use raikan::variants::{ClueValue, Variant, VariantRules};
use serde::{Deserialize, Serialize};
use std::net::TcpStream;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tungstenite::{
    ClientRequestBuilder, client::connect, http::Uri, protocol::Message, protocol::WebSocket,
    protocol::frame::coding::CloseCode, stream::MaybeTlsStream,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("raikan-web: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut session = match std::env::var("HANABI_SID") {
        Ok(cookie) if !cookie.trim().is_empty() => ServerSession {
            cookie,
            credentials: None,
        },
        Ok(_) => return Err("HANABI_SID must contain a session cookie".into()),
        Err(std::env::VarError::NotPresent) => {
            let credentials = Credentials {
                username: std::env::var("HANABI_USERNAME")
                    .map_err(|_| "HANABI_USERNAME environment variable is required")?,
                password: std::env::var("HANABI_PASSWORD")
                    .map_err(|_| "HANABI_PASSWORD environment variable is required")?,
                client: reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
            };
            ServerSession {
                cookie: credentials.login()?,
                credentials: Some(credentials),
            }
        }
        Err(_) => return Err("HANABI_SID must be valid UTF-8".into()),
    };
    let follow = std::env::var("HANABI_FOLLOW")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if let Some(name) = &follow {
        println!("Auto-joining pregame tables created by {name}");
    }
    let web = start_web();

    let mut client: HanabClient = HanabClient {
        client: session.connect()?,
        connect: Some(Box::new(move || session.connect())),
        restart_announced: false,
        user_id: 0,
        username: "".to_string(),
        table_id: 0,
        user_states: BTreeMap::new(),
        table_states: BTreeMap::new(),
        game: None,
        game_actions: Vec::with_capacity(256),
        replay_segment: None,
        next_request_id: 1,
        pending_requests: BTreeMap::new(),
        follow,
        auto_joined: BTreeSet::new(),
        web,
        games_started: 0,
        interrupted: None,
        notes: notes_enabled(std::env::var("RAIKAN_NOTES").ok().as_deref()),
    };
    Ok(client.run()?)
}

/// Card notes are on unless `RAIKAN_NOTES` is `0`, `off`, `false` or `no`.
fn notes_enabled(setting: Option<&str>) -> bool {
    !setting.is_some_and(|value| {
        ["0", "off", "false", "no"].contains(&value.trim().to_ascii_lowercase().as_str())
    })
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// Opens a new connection to the server, as after a restart.
type Connect = Box<dyn FnMut() -> Result<Socket, String>>;

/// The bot's hanab.live session: its cookie, and the account to log in
/// again with when the server no longer accepts that cookie.
struct ServerSession {
    cookie: String,
    credentials: Option<Credentials>,
}

struct Credentials {
    client: reqwest::blocking::Client,
    username: String,
    password: String,
}

impl Credentials {
    fn login(&self) -> Result<String, String> {
        login(
            &self.client,
            "https://hanab.live/login",
            &self.username,
            &self.password,
        )
        .map_err(|error| error.to_string())
    }
}

impl ServerSession {
    fn connect(&mut self) -> Result<Socket, String> {
        let failed = |error| format!("WebSocket connection failed: {error}");
        match connect(websocket_request(&self.cookie)) {
            Ok((socket, _)) => Ok(socket),
            // the session did not survive the restart: log in again
            Err(tungstenite::Error::Http(response))
                if response.status() == 401 && self.credentials.is_some() =>
            {
                self.cookie = self.credentials.as_ref().unwrap().login()?;
                Ok(connect(websocket_request(&self.cookie)).map_err(failed)?.0)
            }
            Err(error) => Err(failed(error)),
        }
    }
}

/// The web UI on `RAIKAN_HTTP` (default 127.0.0.1:7357, or the next free port; `off`
/// disables it): the table being played and its decisions, finished games for analysis and
/// bug reports.
fn start_web() -> Option<Arc<Hub>> {
    let addr = std::env::var("RAIKAN_HTTP").unwrap_or_else(|_| web::DEFAULT_ADDR.to_string());
    let addr = addr.trim();
    if addr.is_empty() || addr == "off" {
        return None;
    }
    let hub = Hub::new(bot_config());
    match web::serve(Arc::clone(&hub), addr) {
        Ok((bound, _)) => {
            println!("Web UI at http://{bound}/");
            Some(hub)
        }
        Err(error) => {
            eprintln!("Web UI disabled: cannot listen on {addr}: {error}");
            None
        }
    }
}

fn websocket_request(cookie: &str) -> ClientRequestBuilder {
    // The current server uses client=bot on BOTH /login and /ws. version is
    // reserved for browser releases; the old version=bot is rejected with 401.
    let uri: Uri = "wss://hanab.live/ws?client=bot"
        .parse()
        .expect("valid WebSocket URL");
    ClientRequestBuilder::new(uri).with_header("cookie", cookie)
}

fn login(
    client: &reqwest::blocking::Client,
    url: &str,
    username: &str,
    password: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    if username.is_empty() || password.is_empty() {
        return Err("HANABI_USERNAME and HANABI_PASSWORD must not be empty".into());
    }
    let response = client
        .post(url)
        .form(&[
            ("username", username),
            ("password", password),
            ("client", "bot"),
            ("createAccount", "false"),
        ])
        .send()
        .map_err(|error| format!("Login request failed: {error}"))?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        let body = response.text()?;
        let detail = serde_json::from_str::<ServerNotice>(&body)
            .map(|notice| notice.message)
            .unwrap_or(body);
        // A server diagnostic should not repeat a submitted password.
        let detail = detail.replace(password, "[redacted]");
        let detail = if detail.trim().is_empty() {
            "The server returned no explanation."
        } else {
            detail.trim()
        };
        return Err(format!("Login failed (HTTP {status}): {detail}").into());
    }
    // Set-Cookie attributes (Path, HttpOnly, SameSite, etc.) do not belong in
    // a Cookie request header. Only the session pair is needed for /ws.
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::trim)
        .find(|pair| {
            pair.strip_prefix("hanabi.sid=")
                .is_some_and(|value| !value.is_empty())
        })
        .map(str::to_owned)
        .ok_or_else(|| "Login succeeded but no hanabi.sid session cookie was returned".into())
}

#[derive(Deserialize)]
struct ServerNotice {
    message: String,
}

#[derive(Deserialize)]
struct ServerRestartMessage {
    /// HTML explaining the downtime, when an administrator gave a reason.
    message: Option<String>,
}

// Each WebSocket frame is a JSON object. Replies identify the request, not
// its command or table; retain that context until the reply arrives.
#[derive(Deserialize)]
#[serde(untagged)]
enum ServerFrame {
    Event {
        event: String,
        data: serde_json::Value,
    },
    Reply {
        reply: u64,
        data: Option<serde_json::Value>,
        error: Option<ServerNotice>,
    },
}

struct PendingRequest {
    command: String,
    table_id: Option<usize>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct WelcomeMessage {
    #[serde(alias = "userID")]
    user_id: usize,
    username: String,
    /// Ongoing games we are a player in (current protocol).
    #[serde(default)]
    playing_at_tables: Vec<usize>,
    /// The current protocol folds the lobby's user and table lists into
    /// `welcome` instead of sending `userList` and `tableList` events.
    #[serde(default)]
    users: Option<Vec<UserState>>,
    #[serde(default)]
    tables: Option<Vec<TableState>>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct UserState {
    user_id: usize,
    username: String,
    activity: UserActivity,
    inactive: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum UserActivity {
    Lobby,
    Pregame {
        table_id: usize,
    },
    Playing {
        table_id: usize,
    },
    Spectating {
        table_id: usize,
    },
    SharedReplay {
        table_id: usize,
    },
    #[serde(alias = "replay")]
    SoloReplay,
}

#[derive(Deserialize)]
struct UserListMessage {
    users: Vec<UserState>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct UserInactiveMessage {
    user_id: usize,
    inactive: bool,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct UserLeftMessage {
    user_id: usize,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TableIdMessage {
    table_id: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableJoinedMessage {
    table_id: usize,
    // Older notifications did not include a stage.
    stage: Option<TableStage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum TableStage {
    Pregame,
    JustStarted,
    Playing,
    Replay,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct SpectateMessage {
    table_id: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    shadowing_player_index: Option<u8>,
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TableJoinMessage {
    table_id: usize,
    password: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(from = "TableStateWire")]
struct TableState {
    table_id: usize,
    phase: TablePhase,
    /// The finished game a shared replay shows (its hanab.live database id).
    game_id: Option<u64>,
    player_names: Vec<String>,
    owner: Option<TableOwner>,
    settings: Option<TableSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableStateWire {
    table_id: usize,
    phase: PhasePayload,
    player_names: Vec<String>,
    #[serde(default)]
    owner: Option<TableOwner>,
    #[serde(default)]
    settings: Option<TableSettings>,
}

impl From<TableStateWire> for TableState {
    fn from(wire: TableStateWire) -> Self {
        let (phase, game_id) = match wire.phase {
            PhasePayload::Current { phase, game_id } => (phase, game_id),
            PhasePayload::Legacy(phase) => (phase, None),
        };
        Self {
            table_id: wire.table_id,
            phase,
            game_id,
            player_names: wire.player_names,
            owner: wire.owner,
            settings: wire.settings,
        }
    }
}

impl TableState {
    fn name(&self) -> Option<String> {
        self.settings
            .as_ref()
            .and_then(|settings| settings.name.clone())
            .filter(|name| !name.trim().is_empty())
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
enum TableOwner {
    Current { username: String },
    Legacy(String),
}

impl TableOwner {
    fn username(&self) -> &str {
        match self {
            TableOwner::Current { username } | TableOwner::Legacy(username) => username,
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct TableSettings {
    #[serde(default)]
    max_players: Option<usize>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableOwnerMessage {
    table_id: usize,
    owner: TableOwner,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum TablePhase {
    Pregame,
    Playing,
    SharedReplay,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PhasePayload {
    /// Shared replays carry the game's id.
    Current {
        #[serde(rename = "type")]
        phase: TablePhase,
        #[serde(default, rename = "gameId")]
        game_id: Option<u64>,
    },
    Legacy(TablePhase),
}

impl TableState {
    fn has_active_player(&self, username: &str) -> bool {
        matches!(self.phase, TablePhase::Pregame | TablePhase::Playing)
            && self.player_names.iter().any(|name| name == username)
    }

    /// A pregame table created by `owner` that still has a free seat.
    fn awaits_players_of(&self, owner: &str) -> bool {
        self.phase == TablePhase::Pregame
            && self
                .owner
                .as_ref()
                .is_some_and(|o| o.username().eq_ignore_ascii_case(owner))
            && self
                .settings
                .as_ref()
                .and_then(|settings| settings.max_players)
                .is_none_or(|max| self.player_names.len() < max)
    }
}

#[derive(Deserialize)]
struct TableListMessage {
    tables: Vec<TableState>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ChatAuthor {
    User {
        username: String,
    },
    /// The Discord server, whose messages the lobby mirrors.
    Discord,
    Server,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ChatKind {
    /// A message to everyone in the lobby or at the table.
    Public { author: ChatAuthor },
    /// A message to one user.
    Private {
        author: ChatAuthor,
        recipient: String,
    },
    /// Server-provided table settings; the bot ignores the payload.
    Suggestion,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatMessage {
    text: String,
    table_id: Option<usize>,
    kind: ChatKind,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct InitMessage {
    // Legacy gameInit events included the table; current replies get it from
    // the matching gameInitLoad request instead.
    #[serde(default)]
    table_id: u64,
    player_names: Vec<String>,
    mode: ViewMode,
    options: GameOptions,
    /// The rules of the variant that `options.variantRecipe` names. hanab.live makes
    /// variants from recipes, custom ones too, so these are its only complete description.
    #[serde(default)]
    variant: Option<VariantRules>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ViewMode {
    #[serde(rename = "type")]
    kind: String,
    our_player_index: Option<u8>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
struct GameOptions {
    /// The variant's recipe, such as `r-y-g-b-p-ra`; absent means No Variant.
    variant_recipe: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GameStateMessage {
    table_id: u64,
    events: Vec<GameAction>,
    phase: Option<GamePhase>,
    /// The notes we may see: a player of a running game sees only their own.
    #[serde(default)]
    notes: Vec<AuthorNotes>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct AuthorNotes {
    username: String,
    /// One note per card order.
    notes: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct NoteMessage {
    table_id: u64,
    order: u8,
    text: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GameActionMessage {
    table_id: u64,
    #[serde(flatten)]
    batch: GameEventBatch,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(untagged)]
enum GameEventBatch {
    Current { events: Vec<GameAction> },
    Legacy { event: GameAction },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum GamePhase {
    Playing {
        pause: PauseState,
    },
    Replay {
        shared_replay: Option<SharedReplayState>,
    },
}

#[derive(Serialize, Deserialize, Debug)]
struct SharedReplayState {
    turn: u8,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PauseState {
    pausing_player_index: Option<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PauseMessage {
    table_id: u64,
    #[serde(flatten)]
    pause: PauseState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GameFinishedMessage {
    table_id: u64,
    // The current server sends the entire unhidden history on completion.
    // Older servers sent only replay metadata.
    events: Option<Vec<GameAction>>,
    #[serde(default)]
    shared_replay: Option<SharedReplayState>,
    /// The game's id in the hanab.live database (its replay URL): at the top level in
    /// older messages, in `view` in current ones.
    #[serde(default)]
    game_id: Option<u64>,
    #[serde(default)]
    view: Option<FinishedView>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FinishedView {
    #[serde(default)]
    game_id: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ClueMessage {
    // The server uses variant-specific fields; accept `value` in older histories.
    Color {
        #[serde(alias = "value")]
        color: u8,
    },
    Rank {
        #[serde(alias = "value")]
        rank: u8,
    },
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone)]
#[serde(rename_all = "camelCase")]
struct CardIdentity {
    suit_index: u8,
    rank: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum GameAction {
    Draw {
        player_index: u8,
        order: u8,
        identity: Option<CardIdentity>,
    },
    Clue {
        player_index: u8,
        #[serde(rename = "receiverIndex", alias = "target")]
        target: u8,
        orders: Vec<u8>,
        clue: ClueMessage,
    },
    Turn {
        turn: u8,
        current_player_index: Option<u8>,
    },
    Play {
        order: u8,
        player_index: u8,
        identity: CardIdentity,
    },
    Discard {
        #[serde(default)]
        failed: bool,
        order: u8,
        player_index: u8,
        identity: CardIdentity,
    },
    Misplay {
        order: u8,
        player_index: u8,
        identity: CardIdentity,
    },
    GameOver {
        #[serde(deserialize_with = "deserialize_end_condition")]
        end_condition: String,
    },
    CardIdentity,
    PlayerTimes,
    /// An event the bot does not know: ignored rather than losing its whole batch (and a
    /// game end in it).
    #[serde(other)]
    Other,
}

/// hanab.live's end condition, by name or by its number (`ENDING_*` of the server).
fn deserialize_end_condition<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Payload {
        Name(String),
        Number(u64),
    }
    const NAMES: [&str; 11] = [
        "inProgress",
        "normal",
        "strikeout",
        "timeout",
        "terminated",
        "speedrunFail",
        "idleTimeout",
        "characterSoftlock",
        "allOrNothingFail",
        "allOrNothingSoftlock",
        "terminatedByVote",
    ];
    Ok(match Payload::deserialize(deserializer)? {
        Payload::Name(name) => name,
        Payload::Number(n) => NAMES
            .get(n as usize)
            .map_or_else(|| format!("ending {n}"), |name| name.to_string()),
    })
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ActionMessage {
    table_id: u64,
    action: PlayerAction,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
enum PlayerAction {
    Play {
        order: u8,
    },
    Discard {
        order: u8,
    },
    Clue {
        #[serde(rename = "receiverIndex", alias = "target")]
        target: u8,
        clue: ClueMessage,
    },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ReplaySegmentMessage {
    table_id: u64,
    action: ReplayAction,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ReplayAction {
    Turn {
        turn: u8,
    },
    #[serde(other)]
    Other,
}

struct HanabClient {
    client: Socket,
    /// Reopens the connection after a server restart; `None` never reconnects.
    connect: Option<Connect>,
    /// The server announced a restart (`serverRestart`, `serverShutdown`, or a close
    /// with code 1012 Service Restart): its close is followed by a reconnect.
    restart_announced: bool,
    user_id: usize,
    username: String,
    user_states: std::collections::BTreeMap<usize, UserState>,
    table_states: std::collections::BTreeMap<usize, TableState>,
    table_id: usize,
    game: Option<HanabGame>,
    game_actions: Vec<GameAction>,
    replay_segment: Option<u8>,
    next_request_id: u64,
    pending_requests: BTreeMap<u64, PendingRequest>,
    /// Auto-join pregame tables created by this user (`HANABI_FOLLOW`).
    follow: Option<String>,
    /// Tables already auto-joined: never retried, so a boot or a refused
    /// join does not loop.
    auto_joined: BTreeSet<usize>,
    /// The web UI's games, when it runs (`RAIKAN_HTTP`).
    web: Option<Arc<Hub>>,
    /// Games loaded so far: each gets its own web UI session.
    games_started: u32,
    /// The last game left before it ended: reloading it (a reconnect) continues its web
    /// UI session.
    interrupted: Option<Interrupted>,
    /// Write the bot's knowledge as card notes (`RAIKAN_NOTES`, default on).
    notes: bool,
}

struct Interrupted {
    table_id: usize,
    player_names: Vec<String>,
    serial: u32,
    decisions: Vec<LiveDecision>,
}

/// How long to keep trying to reconnect after a server restart: the protocol does not say
/// how long the server stays down.
const RECONNECT_WINDOW: Duration = Duration::from_secs(5 * 60);
const RECONNECT_FIRST_PAUSE: Duration = Duration::from_secs(1);
const RECONNECT_MAX_PAUSE: Duration = Duration::from_secs(15);

impl HanabClient {
    /// Serve the connection until it closes. A close the server announced as a
    /// restart reconnects; any other close ends the bot.
    fn run(&mut self) -> Result<(), String> {
        loop {
            self.receive();
            if !self.restart_announced {
                return Ok(());
            }
            self.disconnected();
            self.client = self.reconnect(RECONNECT_WINDOW, RECONNECT_FIRST_PAUSE)?;
            println!("Reconnected to the server");
        }
    }

    /// Forget the closed connection's state. The server's `welcome` on the new
    /// connection brings us back to our table, and a running game we left
    /// continues its web UI session.
    fn disconnected(&mut self) {
        self.restart_announced = false;
        self.clear_game();
        self.table_id = 0;
        self.pending_requests.clear();
        self.user_states.clear();
        self.table_states.clear();
    }

    /// Open a new connection, retrying with growing pauses until `window` has passed.
    fn reconnect(&mut self, window: Duration, first_pause: Duration) -> Result<Socket, String> {
        let Some(connect) = &mut self.connect else {
            return Err("The server restarted and reconnecting is not possible".into());
        };
        let deadline = std::time::Instant::now() + window;
        let mut pause = first_pause;
        loop {
            std::thread::sleep(pause);
            let error = match connect() {
                Ok(socket) => return Ok(socket),
                Err(error) => error,
            };
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "Could not reconnect within {}s after the server restart: {error}",
                    window.as_secs()
                ));
            }
            pause = (pause * 2).min(RECONNECT_MAX_PAUSE).min(left);
            eprintln!(
                "Reconnect failed, retrying in {}s: {error}",
                pause.as_secs_f32()
            );
        }
    }

    /// Process the server's messages until the connection closes.
    fn receive(&mut self) {
        loop {
            let message = self.client.read();
            match message {
                Ok(message) => match message {
                    Message::Ping(id) => match self.client.send(Message::Pong(id.clone())) {
                        Ok(_) => {}
                        Err(error) => {
                            println!("Failed to send pong websocket message: {}", error)
                        }
                    },
                    Message::Text(text) => {
                        if let Err(error) = self.process_frame(&text) {
                            eprintln!("Failed to process WebSocket frame: {error}");
                        }
                    }
                    Message::Close(frame) => {
                        println!("Server closed the connection: {frame:?}");
                        // 1012 Service Restart / 1013 Try Again Later: back soon
                        if frame.is_some_and(|frame| {
                            matches!(frame.code, CloseCode::Restart | CloseCode::Again)
                        }) {
                            self.restart_announced = true;
                        }
                    }
                    _ => {
                        println!(
                            "Received unknown websocket message (implemented are text and ping): {message:?}"
                        );
                    }
                },
                Err(error) => {
                    println!("Error recving message {}", error);
                    return;
                }
            }
        }
    }

    fn process_frame(&mut self, text: &str) -> Result<(), serde_json::Error> {
        match serde_json::from_str::<ServerFrame>(text)? {
            ServerFrame::Event { event, data } => self.process_message(&event, &data.to_string()),
            ServerFrame::Reply { reply, data, error } => {
                let Some(request) = self.pending_requests.remove(&reply) else {
                    // A reply can outlive the table it initialized.
                    return Ok(());
                };
                if let Some(error) = error {
                    eprintln!("Request {} failed: {}", request.command, error.message);
                    if request.table_id == Some(self.table_id)
                        && self.game.is_none()
                        && matches!(
                            request.command.as_str(),
                            "tableJoin" | "tableReattend" | "tableSpectate"
                        )
                    {
                        self.table_id = 0;
                    }
                    return Ok(());
                }
                if request.command == "gameInitLoad" && request.table_id == Some(self.table_id) {
                    let mut init: InitMessage =
                        serde_json::from_value(data.unwrap_or(serde_json::Value::Null))?;
                    init.table_id = self.table_id as u64;
                    self.initialize_game(init)?;
                }
                Ok(())
            }
        }
    }

    fn process_message(&mut self, command: &str, json: &str) -> Result<(), serde_json::Error> {
        match command {
            "welcome" => self.on_welcome(json),
            "error" => self.on_error(json),
            "warning" => self.on_warning(json),
            // the deployed server still sends serverShutdown (`{}`)
            "serverRestart" | "serverShutdown" => self.on_server_restart(json),

            "chat" => self.on_chat(json),
            "chatList" => Ok(()),
            "chatTyping" => Ok(()),
            "lobbyStatus" | "synced" | "pregame" => Ok(()),

            "userList" => self.on_user_list(json),
            "user" => self.on_user(json),
            "userInactive" => self.on_user_inactive(json),
            "userRemoved" | "userLeft" => self.on_user_left(json),

            "tableList" => self.on_table_list(json),
            "table" => self.on_table(json),
            "tableRemoved" | "tableGone" => self.on_table_gone(json),
            "tableOwner" => self.on_table_owner(json),

            "tableJoined" => self.on_joined(json),
            "tableLeft" | "tableBooted" | "tableBoot" => self.on_left(json),
            "tableStarted" => self.on_table_start(json),
            "gameInit" | "init" => self.on_init(json),
            "gameState" | "gameEventList" => self.on_game_state(json),
            "gameEvent" => self.on_action(json),
            "gameFinished" => self.on_game_finished(json),
            "pause" => self.on_pause(json),

            "replayAction" => self.on_replay_segment(json),
            "clock"
            | "connections"
            | "connected"
            | "noteList"
            | "noteListPlayer"
            | "spectators"
            | "cardIdentities"
            | "hypothetical"
            | "note"
            | "voteChanged"
            | "voteChange"
            | "votes"
            | "tableRestartDecliners"
            | "tableRestartDeclined"
            | "tableSuggestion"
            | "tableSettingsSuggestion"
            | "chatDeleted"
            | "gameHistoryAdded"
            | "friends"
            | "blocked"
            | "idleWarning"
            | "idleReset"
            | "achievementUnlocked" => Ok(()),

            _ => {
                println!("Received unhandled message: {command} / {json}");
                Ok(())
            }
        }
    }

    fn on_welcome(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let welcome: WelcomeMessage = serde_json::from_str(json)?;
        println!("Welcome {:?}", welcome);
        self.user_id = welcome.user_id;
        self.username = welcome.username;
        if let Some(hub) = &self.web {
            hub.set_bot_name(&self.username);
        }
        if let Some(users) = welcome.users {
            self.user_states = users.into_iter().map(|user| (user.user_id, user)).collect();
        }
        if let Some(tables) = welcome.tables {
            self.adopt_tables(tables, &welcome.playing_at_tables)?;
        } else if self.table_id == 0 {
            if let Some(&table_id) = welcome.playing_at_tables.first() {
                self.table_id = table_id;
                self.send(
                    "tableReattend",
                    &serde_json::to_string(&TableIdMessage { table_id })?,
                );
            }
        }
        Ok(())
    }

    fn on_error(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let notice: ServerNotice = serde_json::from_str(json)?;
        eprintln!("Server error: {}", notice.message);
        Ok(())
    }

    fn on_warning(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let notice: ServerNotice = serde_json::from_str(json)?;
        eprintln!("Server warning: {}", notice.message);
        Ok(())
    }

    /// The server closes the connection next, for a restart or stop.
    fn on_server_restart(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let restart: ServerRestartMessage = serde_json::from_str(json)?;
        match restart.message {
            Some(message) => println!("Server restarting: {message}"),
            None => println!("Server restarting"),
        }
        self.restart_announced = true;
        Ok(())
    }

    fn on_user_list(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let users: UserListMessage = serde_json::from_str(json)?;
        self.user_states = users
            .users
            .into_iter()
            .map(|user| (user.user_id, user))
            .collect();
        Ok(())
    }

    fn on_user(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let user: UserState = serde_json::from_str(json)?;
        self.user_states.insert(user.user_id, user);
        Ok(())
    }

    fn on_user_inactive(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let user: UserInactiveMessage = serde_json::from_str(json)?;
        self.user_states
            .entry(user.user_id)
            .and_modify(|e| e.inactive = user.inactive);
        Ok(())
    }

    fn on_user_left(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let user: UserLeftMessage = serde_json::from_str(json)?;
        self.user_states.remove(&user.user_id);
        Ok(())
    }

    fn on_table_list(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let tables: TableListMessage = serde_json::from_str(json)?;
        self.adopt_tables(tables.tables, &[])
    }

    /// Replace the known tables and, when not seated anywhere yet, return to
    /// the table we belong to: a game the server says we are playing, then
    /// any table listing us as an active player, then an old shared replay.
    fn adopt_tables(
        &mut self,
        tables: Vec<TableState>,
        playing_at_tables: &[usize],
    ) -> Result<(), serde_json::Error> {
        let selected = playing_at_tables
            .iter()
            .find_map(|id| tables.iter().find(|table| table.table_id == *id))
            .or_else(|| {
                tables
                    .iter()
                    .find(|table| table.has_active_player(&self.username))
            })
            .or_else(|| {
                tables.iter().find(|table| {
                    table.phase == TablePhase::SharedReplay
                        && table.player_names.contains(&self.username)
                })
            });
        if self.table_id == 0 {
            if let Some(table) = selected {
                self.table_id = table.table_id;
                let command = if playing_at_tables.contains(&table.table_id)
                    || table.has_active_player(&self.username)
                {
                    "tableReattend"
                } else {
                    "tableSpectate"
                };
                self.send(
                    command,
                    &serde_json::to_string(&TableIdMessage {
                        table_id: table.table_id,
                    })?,
                );
            }
        }
        self.table_states.clear();
        for table in tables {
            self.table_states.insert(table.table_id, table);
        }
        self.follow_owner()
    }

    fn on_table(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let table: TableState = serde_json::from_str(json)?;
        if table.table_id == self.table_id {
            self.adopt_table_details(&table);
        }
        self.table_states.insert(table.table_id, table);
        self.follow_owner()
    }

    /// The name of our table and, once its game is a shared replay, the game's id.
    fn adopt_table_details(&mut self, table: &TableState) {
        let Some(game) = &mut self.game else { return };
        let over = game.finished || game.state.is_over();
        let mut changed = false;
        // hanab.live renames the table for its next round (`name (#6)`) once a game ends:
        // a finished game keeps the name it was played under
        if let Some(name) = table.name()
            && (!over || game.table_name.is_none())
            && game.table_name.as_ref() != Some(&name)
        {
            game.table_name = Some(name);
            changed = true;
        }
        // a restarted table plays a new game: only a finished game takes the replay's id
        if table.phase == TablePhase::SharedReplay
            && over
            && let Some(id) = table.game_id
            && game.game_id != Some(id)
        {
            game.game_id = Some(id);
            changed = true;
        }
        if changed {
            self.publish();
        }
    }

    fn on_table_gone(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let table: TableIdMessage = serde_json::from_str(json)?;
        if table.table_id == self.table_id {
            self.retire_game();
        }
        self.table_states.remove(&table.table_id);
        self.auto_joined.remove(&table.table_id);
        Ok(())
    }

    fn on_table_owner(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let message: TableOwnerMessage = serde_json::from_str(json)?;
        if let Some(table) = self.table_states.get_mut(&message.table_id) {
            table.owner = Some(message.owner);
        }
        self.follow_owner()
    }

    /// Join a pregame table created by the followed user, unless we are
    /// seated at or watching a live table. A finished game's shared replay
    /// is left for the followed user's next table.
    fn follow_owner(&mut self) -> Result<(), serde_json::Error> {
        let Some(owner) = &self.follow else {
            return Ok(());
        };
        let busy = self.table_id != 0
            && self
                .table_states
                .get(&self.table_id)
                .is_none_or(|table| table.phase != TablePhase::SharedReplay);
        if busy {
            return Ok(());
        }
        let Some(table_id) = self
            .table_states
            .values()
            .find(|table| {
                table.table_id != self.table_id
                    && !self.auto_joined.contains(&table.table_id)
                    && !table.player_names.contains(&self.username)
                    && table.awaits_players_of(owner)
            })
            .map(|table| table.table_id)
        else {
            return Ok(());
        };
        println!("Auto-joining table {table_id} created by {owner}");
        self.auto_joined.insert(table_id);
        self.clear_game();
        self.join_table(table_id)
    }

    fn join_table(&mut self, table_id: usize) -> Result<(), serde_json::Error> {
        self.table_id = table_id;
        let table_ref = TableJoinMessage {
            table_id,
            password: "secret".to_string(),
        };
        self.send("tableJoin", &serde_json::to_string(&table_ref)?);
        Ok(())
    }

    fn on_chat(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let chat: ChatMessage = serde_json::from_str(json)?;
        match chat.kind {
            ChatKind::Private {
                author: ChatAuthor::User { username },
                recipient,
            } if recipient == self.username => {
                if chat.text != "/join" {
                    eprintln!("Unknown message content {}", chat.text);
                    return Ok(());
                }

                let Some(user) = self
                    .user_states
                    .values()
                    .find(|user| user.username == username)
                else {
                    return Ok(());
                };
                println!("Join request by {}", user.username);
                match user.activity {
                    UserActivity::Pregame { table_id } => self.join_table(table_id)?,
                    UserActivity::Playing { table_id }
                        if self
                            .table_states
                            .get(&table_id)
                            .is_some_and(|table| table.has_active_player(&self.username)) =>
                    {
                        self.table_id = table_id;
                        self.send(
                            "tableReattend",
                            &serde_json::to_string(&TableIdMessage { table_id })?,
                        );
                    }
                    UserActivity::Playing { table_id }
                    | UserActivity::Spectating { table_id }
                    | UserActivity::SharedReplay { table_id } => {
                        self.table_id = table_id;
                        let table_ref = SpectateMessage {
                            table_id,
                            shadowing_player_index: None,
                        };
                        self.send("tableSpectate", &serde_json::to_string(&table_ref)?);
                    }
                    UserActivity::Lobby | UserActivity::SoloReplay => {}
                }
            }
            ChatKind::Public {
                author: ChatAuthor::User { .. },
            } if chat.table_id == Some(self.table_id) && chat.text == "dump" => {
                if let (Some(game), Some(segment)) = (&mut self.game, self.replay_segment) {
                    game.reset();
                    for action in &self.game_actions {
                        game.process_action(action);
                        if game.status.turn >= segment {
                            break;
                        }
                    }
                    println!("bot: {}", game.agent.describe());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_joined(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let table: TableJoinedMessage = serde_json::from_str(json)?;
        self.clear_game();
        self.table_id = table.table_id;
        if matches!(
            table.stage,
            Some(TableStage::JustStarted | TableStage::Playing | TableStage::Replay)
        ) {
            self.send(
                "gameInitLoad",
                &serde_json::to_string(&TableIdMessage {
                    table_id: table.table_id,
                })?,
            );
        }
        Ok(())
    }

    /// Mark the current game as stopped in the web UI when it never ended.
    fn retire_game(&mut self) {
        if let Some(game) = &mut self.game
            && game.is_live()
        {
            game.abandoned = true;
            game.can_act = false;
            self.interrupted = Some(Interrupted {
                table_id: self.table_id,
                player_names: game.player_names.clone(),
                serial: game.serial,
                decisions: game.decisions.clone(),
            });
            self.publish();
        }
    }

    fn clear_game(&mut self) {
        self.retire_game();
        self.game = None;
        self.game_actions.clear();
        self.replay_segment = None;
        self.pending_requests
            .retain(|_, request| request.command != "gameInitLoad");
    }

    fn on_left(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let table: TableIdMessage = serde_json::from_str(json)?;
        if table.table_id == self.table_id {
            self.clear_game();
            self.table_id = 0;
        }
        self.follow_owner()
    }

    fn on_table_start(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let table: TableIdMessage = serde_json::from_str(json)?;
        self.table_id = table.table_id;
        self.send("gameInitLoad", &serde_json::to_string(&table)?);
        Ok(())
    }

    fn on_init(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let init: InitMessage = serde_json::from_str(json)?;
        self.initialize_game(init)
    }

    fn initialize_game(&mut self, init: InitMessage) -> Result<(), serde_json::Error> {
        self.retire_game();
        self.table_id = init.table_id as usize;
        let table_id = TableIdMessage {
            table_id: init.table_id as usize,
        };
        let mut game = match HanabGame::from_message(&init) {
            Ok(game) => game,
            Err(reason) => {
                self.clear_game();
                eprintln!("Unsupported game variant: {reason}");
                return Ok(());
            }
        };
        match self.interrupted.take() {
            // the game we left, again: the same session
            Some(left)
                if left.table_id == self.table_id && left.player_names == game.player_names =>
            {
                game.serial = left.serial;
                game.decisions = left.decisions;
            }
            _ => {
                self.games_started += 1;
                game.serial = self.games_started;
            }
        }
        if let Some(table) = self.table_states.get(&self.table_id) {
            game.table_name = table.name();
            if table.phase == TablePhase::SharedReplay {
                // watching a finished game: the table names it
                game.game_id = table.game_id;
            }
        }
        self.game = Some(game);
        self.game_actions = Vec::with_capacity(256);
        self.replay_segment = None;
        self.send("gameStateLoad", &serde_json::to_string(&table_id)?);
        Ok(())
    }

    fn on_game_state(&mut self, json: &str) -> Result<(), serde_json::Error> {
        // gameState bundles the event history with notes, votes, clocks, and
        // presence. Public events provide all the state our strategy needs.
        let state: GameStateMessage = serde_json::from_str(json)?;
        if state.table_id != self.table_id as u64 {
            return Ok(());
        }
        if let Some(game) = &mut self.game {
            game.reset();
            self.game_actions.clear();
            for action in state.events.iter() {
                game.process_action(action);
                self.game_actions.push(action.clone());
            }
            // a reload: the server kept the notes we sent before
            if let Some(ours) = state.notes.iter().find(|n| n.username == self.username) {
                game.unsent_notes
                    .retain(|order, text| ours.notes.get(*order as usize) != Some(text));
            }
            match state.phase {
                Some(GamePhase::Playing { pause }) => {
                    game.paused = pause.pausing_player_index.is_some();
                }
                Some(GamePhase::Replay { shared_replay }) => {
                    game.can_act = false;
                    game.finished = true;
                    self.replay_segment = shared_replay.map(|replay| replay.turn);
                }
                None => {}
            }
            let table_id = TableIdMessage {
                table_id: state.table_id as usize,
            };
            // The server sends live events after this snapshot. gameLoaded
            // marks us connected and must still precede our opening move.
            self.send("gameLoaded", &serde_json::to_string(&table_id)?);
            self.send_notes()?;
            self.publish();
            self.act()?;
        } else {
            eprintln!("Received game state before game initialization");
        }
        Ok(())
    }

    fn on_action(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let action: GameActionMessage = serde_json::from_str(json)?;
        if action.table_id != self.table_id as u64 {
            return Ok(());
        }
        if let Some(game) = &mut self.game {
            let events = match action.batch {
                GameEventBatch::Current { events } => events,
                GameEventBatch::Legacy { event } => vec![event],
            };
            // A move includes its draw and turn change. Never act on a partial
            // batch, especially one that ends the game.
            for event in events {
                game.process_action(&event);
                self.game_actions.push(event);
            }
            self.send_notes()?;
            self.publish();
            self.act()?;
        } else {
            println!("Retrieved game action but I aren't in a game");
        }
        Ok(())
    }

    fn on_game_finished(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let finished: GameFinishedMessage = serde_json::from_str(json)?;
        if finished.table_id != self.table_id as u64 {
            return Ok(());
        }
        if let Some(game) = &mut self.game {
            game.can_act = false;
            game.finished = true;
            game.game_id = finished
                .game_id
                .or(finished.view.and_then(|view| view.game_id))
                .or(game.game_id);
            if let Some(events) = finished.events {
                game.reset();
                for event in &events {
                    game.process_action(event);
                }
                self.game_actions = events;
            }
            game.current_player_index = None;
        }
        if let Some(shared_replay) = finished.shared_replay {
            self.replay_segment = Some(shared_replay.turn);
        }
        self.publish();
        if let Some(table) = self.table_states.get_mut(&self.table_id) {
            table.phase = TablePhase::SharedReplay;
        }
        self.follow_owner()
    }

    fn on_pause(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let pause: PauseMessage = serde_json::from_str(json)?;
        if pause.table_id == self.table_id as u64 {
            if let Some(game) = &mut self.game {
                game.paused = pause.pause.pausing_player_index.is_some();
                self.act()?;
            }
        }
        Ok(())
    }

    fn on_replay_segment(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let segment: ReplaySegmentMessage = serde_json::from_str(json)?;
        if segment.table_id == self.table_id as u64 {
            if let ReplayAction::Turn { turn } = segment.action {
                self.replay_segment = Some(turn);
            }
        }
        Ok(())
    }

    fn act(&mut self) -> Result<(), serde_json::Error> {
        if let Some(game) = &mut self.game {
            if let Some(action) = game.act(self.table_id as u64) {
                self.publish();
                // wait a bit to simulate thinking ...
                let duration = std::time::Duration::from_secs(1);
                std::thread::sleep(duration);
                self.send("playerAction", &serde_json::to_string(&action)?);
            }
        }
        Ok(())
    }

    /// Send the card notes that changed since the last call, while we play a running game.
    /// Otherwise they are dropped: the server takes notes only during the game.
    fn send_notes(&mut self) -> Result<(), serde_json::Error> {
        let Some(game) = &mut self.game else {
            return Ok(());
        };
        let notes = std::mem::take(&mut game.unsent_notes);
        if !self.notes || !game.is_live() || game.seat.is_none() {
            return Ok(());
        }
        for (order, text) in notes {
            let note = NoteMessage {
                table_id: self.table_id as u64,
                order,
                text,
            };
            self.send("note", &serde_json::to_string(&note)?);
        }
        Ok(())
    }

    /// Show the current game in the web UI.
    fn publish(&self) {
        let (Some(hub), Some(game)) = (&self.web, &self.game) else {
            return;
        };
        // `#2 · Alice's game · hanab.live 1234 · No Variant · Alice, Bob, raikan`
        let mut parts = vec![format!("#{}", game.serial)];
        parts.push(
            game.table_name
                .clone()
                .unwrap_or_else(|| format!("table {}", self.table_id)),
        );
        if let Some(id) = game.game_id {
            parts.push(format!("hanab.live {id}"));
        }
        parts.push(game.variant.name.clone());
        parts.push(game.player_names.join(", "));
        let session = Session::observed(
            format!("live-{}", game.serial),
            parts.join(" · "),
            &game.variant,
            &game.player_names,
            game.seat.map(Seat),
            &game.history,
            game.is_live(),
        )
        .with_decisions(game.decisions.clone())
        .with_game_id(game.game_id)
        .with_table(game.table_name.clone())
        .with_outcome(game.outcome());
        hub.publish(session);
    }

    fn send(&mut self, command: &str, body: &str) {
        let data: serde_json::Value = serde_json::from_str(body).expect("request data is JSON");
        let id = self.next_request_id;
        self.next_request_id += 1;
        let request = PendingRequest {
            command: command.to_owned(),
            table_id: data
                .get("tableId")
                .and_then(serde_json::Value::as_u64)
                .map(|id| id as usize),
        };
        let frame = serde_json::json!({"id":id,"request":command,"data":data});
        println!("==> {frame}");
        let message = Message::Text(frame.to_string().into());
        match self.client.send(message) {
            Ok(()) => {
                self.pending_requests.insert(id, request);
            }
            Err(error) => {
                eprintln!("Could not send message to server: {error}");
            }
        }
    }
}

#[derive(Debug)]
struct Slot {
    index: u8,
}

/// The bot: H-Group conventions capped at `RAIKAN_LEVEL=<n>` (default 11), with the root
/// planner when `RAIKAN_SEARCH=fast|full` (default off; all cores, at most
/// `RAIKAN_TIME_LIMIT_MS`, default 3000, per decision).
fn new_agent() -> BotAgent {
    BotAgent::new(bot_config())
}

fn bot_config() -> Config {
    let mut config = Config::default();
    if let Some(level) = std::env::var("RAIKAN_LEVEL")
        .ok()
        .and_then(|l| l.parse().ok())
    {
        config.max_level = level;
    }
    if let Ok(mode) = std::env::var("RAIKAN_SEARCH") {
        match mode.parse() {
            Ok(mode) => config.search = raikan::search::SearchConfig::new(mode),
            Err(err) => eprintln!("ignoring RAIKAN_SEARCH: {err}"),
        }
        // A live table has one decision at a time: use the cores, and keep a turn short.
        config.search.threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        config.search.time_limit = Some(std::time::Duration::from_millis(
            std::env::var("RAIKAN_TIME_LIMIT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3000),
        ));
    }
    config
}

/// Public counters derived from the events (the server sends no status events).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Status {
    turn: u8,
    score: u8,
    max_score: u8,
    num_strikes: u8,
    clues: u8,
}

struct HanabGame {
    player_names: Vec<String>,
    own_player: u8,
    /// Hands newest first, as hanab.live shows them.
    hands: Vec<VecDeque<Slot>>,
    agent: BotAgent,
    /// Our seat, unless we only watch.
    seat: Option<u8>,
    /// Every event, with the identities the server sent (our own draws only once the game
    /// is over); the agent gets them redacted for its seat.
    history: Vec<Event>,
    /// Our decisions, for the web UI.
    decisions: Vec<LiveDecision>,
    /// Number of this game in the client (its web UI session).
    serial: u32,
    /// The hanab.live database id, once the game is finished.
    game_id: Option<u64>,
    /// The table's name in the lobby.
    table_name: Option<String>,
    /// hanab.live's end condition (`normal`, `strikeout`, `terminatedByVote`, ...).
    end_condition: Option<String>,
    /// The server reported the game finished (or it is a replay).
    finished: bool,
    /// We left the table, or another game replaced it, before it ended.
    abandoned: bool,
    variant: Variant,
    /// Public state derived from the events (the server sends no status events).
    state: GameState,
    current_player_index: Option<u8>,
    can_act: bool,
    paused: bool,
    status: Status,
    /// The bot's knowledge per card, as hanab.live notes.
    notes: NoteLog,
    /// Notes changed since they were last sent, by card order.
    unsent_notes: BTreeMap<u8, String>,
}

impl HanabGame {
    fn from_message(init: &InitMessage) -> Result<Self, String> {
        let variant = match (&init.variant, &init.options.variant_recipe) {
            (Some(rules), _) => Variant::from_rules(rules),
            (None, Some(recipe)) => Variant::by_recipe(recipe),
            (None, None) => Ok(Variant::no_variant()),
        }
        .map_err(|e| e.to_string())?;
        // Only variants whose suits the conventions cover (plain, rainbow, black, white, gray,
        // dark rainbow) unless opted in.
        if let Err(missing) = variant.convention_support()
            && std::env::var_os("RAIKAN_EXPERIMENTAL_VARIANTS").is_none()
        {
            return Err(format!(
                "{} needs conventions for {missing} (set RAIKAN_EXPERIMENTAL_VARIANTS=1 to play anyway)",
                variant.name
            ));
        }
        let own_player = init.mode.our_player_index.unwrap_or(0);
        let notes = NoteLog::new(&variant);
        let mut game = Self {
            player_names: init.player_names.clone(),
            hands: Vec::new(),
            own_player,
            agent: new_agent(),
            seat: init.mode.our_player_index,
            history: Vec::new(),
            decisions: Vec::new(),
            serial: 0,
            game_id: None,
            table_name: None,
            end_condition: None,
            finished: false,
            abandoned: false,
            state: GameState::new(&variant, init.player_names.len() as u8),
            variant,
            current_player_index: Some(0),
            can_act: init.mode.kind == "playing" && init.mode.our_player_index.is_some(),
            paused: false,
            status: Status::default(),
            notes,
            unsent_notes: BTreeMap::new(),
        };
        game.reset();
        Ok(game)
    }

    fn reset(&mut self) {
        let seats = self.player_names.len() as u8;
        self.hands = (0..seats).map(|_| VecDeque::new()).collect();
        self.agent = new_agent();
        self.agent
            .start(&self.variant, seats, Seat(self.own_player));
        // decisions stay: a reset reloads the same game
        self.history.clear();
        self.notes = NoteLog::new(&self.variant);
        self.unsent_notes.clear();
        self.state = GameState::new(&self.variant, seats);
        // New games contain only draw events: player zero must act before the server emits
        // its first turn event. Later history events override this opening turn, and the
        // client waits for the full history before acting.
        self.current_player_index = Some(0);
        self.paused = false;
        self.status.turn = 0;
        self.update_status();
    }

    /// Whether the game is still being played.
    fn is_live(&self) -> bool {
        !self.finished && !self.abandoned && !self.state.is_over()
    }

    /// How the game ended or stopped, for the web UI.
    fn outcome(&self) -> Option<String> {
        if self.abandoned && !self.finished && !self.state.is_over() {
            return Some("abandoned".to_string());
        }
        self.end_condition.clone()
    }

    fn update_status(&mut self) {
        self.status.score = self.state.score(&self.variant);
        self.status.num_strikes = self.state.strikes;
        self.status.clues = self.state.clue_tokens();
        self.status.max_score = self.variant.max_reachable_score(&self.state.discarded);
    }

    fn act(&mut self, table_id: u64) -> Option<ActionMessage> {
        if !self.can_act || self.paused || self.current_player_index != Some(self.own_player) {
            return None;
        }
        self.current_player_index = None;
        self.state.current = Seat(self.own_player);
        let action = self.agent.choose_action(&self.state);
        println!("Decision: {:?}", action);
        let summary = self.agent.summary(&self.player_names);
        if !summary.is_empty() {
            eprintln!("turn {}: {summary}", self.state.turn);
        }
        let turn = self.history.iter().filter(|e| e.is_action()).count() + 1;
        let names = Names::new(&self.player_names);
        let fmt = |a: Action| text::action(&self.variant, &names, &self.state, None, a);
        self.decisions.retain(|d| d.turn != turn);
        self.decisions.push(LiveDecision {
            turn,
            action: fmt(action),
            summary,
            plan: self.agent.last_plan().map(|p| PlanTable::new(p, &fmt)),
        });
        Some(self.action_message(table_id, action))
    }

    fn action_message(&self, table_id: u64, action: Action) -> ActionMessage {
        let action = match action {
            Action::Play(card) => PlayerAction::Play { order: card.0 },
            Action::Discard(card) => PlayerAction::Discard { order: card.0 },
            Action::Clue { target, clue } => PlayerAction::Clue {
                target: target.0,
                clue: match self.variant.clue_value(clue) {
                    ClueValue::Color(color) => ClueMessage::Color { color },
                    ClueValue::Rank(rank) => ClueMessage::Rank { rank },
                },
            },
        };
        ActionMessage { table_id, action }
    }

    fn identity(&self, identity: &CardIdentity) -> Option<raikan::domain::Identity> {
        ((identity.suit_index as usize) < self.variant.num_suits()
            && self.variant.ranks().any(|r| r == identity.rank))
        .then(|| {
            self.variant
                .identity(identity.suit_index as usize, identity.rank)
        })
    }

    fn observe(&mut self, event: Event) {
        engine::apply_event(&self.variant, &mut self.state, &event);
        self.agent
            .observe(&event.observed_by(Seat(self.own_player)));
        self.history.push(event);
        self.update_status();
    }

    fn update_notes(&mut self) {
        for (card, text) in self.notes.update(self.agent.view()) {
            self.unsent_notes.insert(card.0, text);
        }
    }

    fn remove_from_hand(&mut self, player_index: u8, order: u8) -> bool {
        let hand = &mut self.hands[player_index as usize];
        match hand.iter().position(|slot| slot.index == order) {
            Some(pos) => {
                hand.remove(pos);
                true
            }
            None => false,
        }
    }

    fn process_action(&mut self, action: &GameAction) {
        println!("Action: {:?}", action);
        match action {
            GameAction::Draw {
                player_index,
                order,
                identity,
            } => {
                // Our own cards arrive only in a finished game's history; the agent never
                // sees them (`observe` redacts).
                let identity = identity.as_ref().and_then(|i| self.identity(i));
                if identity.is_none() && *player_index != self.own_player {
                    eprintln!("Missing identity for another player's drawn card");
                    return;
                }
                self.hands[*player_index as usize].push_front(Slot { index: *order });
                self.observe(Event::Draw {
                    seat: Seat(*player_index),
                    card: CardId(*order),
                    identity,
                });
            }
            GameAction::Play {
                order,
                player_index,
                identity,
            } => {
                if !self.remove_from_hand(*player_index, *order) {
                    eprintln!("Did not find card that should be played");
                    return;
                }
                let identity = self.identity(identity);
                self.observe(Event::Play {
                    seat: Seat(*player_index),
                    card: CardId(*order),
                    identity,
                    success: true,
                });
            }
            GameAction::Discard {
                order,
                player_index,
                identity,
                ..
            }
            | GameAction::Misplay {
                order,
                player_index,
                identity,
            } => {
                let failed = matches!(
                    action,
                    GameAction::Misplay { .. } | GameAction::Discard { failed: true, .. }
                );
                if !self.remove_from_hand(*player_index, *order) {
                    eprintln!("Did not find card that should be discarded");
                    return;
                }
                let (seat, card, identity) =
                    (Seat(*player_index), CardId(*order), self.identity(identity));
                self.observe(if failed {
                    Event::Play {
                        seat,
                        card,
                        identity,
                        success: false,
                    }
                } else {
                    Event::Discard {
                        seat,
                        card,
                        identity,
                    }
                });
            }
            GameAction::Clue {
                clue: clue_message,
                player_index: giver,
                orders,
                target,
            } => {
                let value = match clue_message {
                    ClueMessage::Rank { rank } => ClueValue::Rank(*rank),
                    ClueMessage::Color { color } => ClueValue::Color(*color),
                };
                let Some(clue) = self.variant.clue_id(value) else {
                    eprintln!("Clue {value:?} does not exist in {}", self.variant.name);
                    return;
                };
                let touched: CardSet = orders.iter().map(|&o| CardId(o)).collect();
                self.observe(Event::Clue {
                    giver: Seat(*giver),
                    target: Seat(*target),
                    clue,
                    touched,
                });
            }
            GameAction::Turn {
                current_player_index,
                turn,
            } => {
                self.status.turn = *turn;
                self.current_player_index = *current_player_index;
                if let Some(seat) = current_player_index {
                    self.state.current = Seat(*seat);
                }
                // the move and its draw are in: what the move taught
                self.update_notes();
            }
            GameAction::GameOver { end_condition } => {
                self.current_player_index = None;
                self.can_act = false;
                self.end_condition = Some(end_condition.clone());
                let reason = if end_condition.contains("strike") {
                    EndReason::Strikeout
                } else {
                    EndReason::Normal
                };
                self.observe(Event::GameOver { reason });
                println!("Game finished: {end_condition}");
            }
            GameAction::CardIdentity | GameAction::PlayerTimes | GameAction::Other => {}
        }
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use tungstenite::client::IntoClientRequest;

    fn http_response(
        status: &str,
        headers: &str,
        body: &str,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/login", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = length.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            request.push_str(std::str::from_utf8(&body).unwrap());
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        (url, server)
    }

    fn client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[test]
    fn bot_login_uses_current_protocol_and_passes_only_the_session_cookie_to_websocket() {
        let (url, server) = http_response(
            "200 OK",
            concat!(
                "Set-Cookie: theme=dark; Path=/\r\n",
                "Set-Cookie: hanabi.sid=123.fake.signature; Path=/; Max-Age=31536000; HttpOnly; Secure; SameSite=Strict\r\n",
                "Set-Cookie: hanabi.sid.123=123.fake.signature; Path=/; HttpOnly\r\n",
            ),
            r#"{"userId":123}"#,
        );
        let cookie = login(&client(), &url, "test bot", "p&=+ ä").unwrap();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /login HTTP/1.1\r\n"));
        assert!(request.contains("content-type: application/x-www-form-urlencoded\r\n"));
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let form = reqwest::Url::parse(&format!("http://localhost/?{body}")).unwrap();
        let fields: BTreeMap<_, _> = form.query_pairs().into_owned().collect();
        assert_eq!(
            fields,
            BTreeMap::from([
                ("username".to_owned(), "test bot".to_owned()),
                ("password".to_owned(), "p&=+ ä".to_owned()),
                ("client".to_owned(), "bot".to_owned()),
                ("createAccount".to_owned(), "false".to_owned()),
            ])
        );
        let websocket = websocket_request(&cookie).into_client_request().unwrap();
        assert_eq!(websocket.uri(), "wss://hanab.live/ws?client=bot");
        assert_eq!(
            websocket.headers()["cookie"],
            "hanabi.sid=123.fake.signature"
        );
        assert_eq!(websocket.headers().get_all("cookie").iter().count(), 1);
    }

    #[test]
    fn unauthorized_login_reports_the_server_explanation() {
        let (url, server) = http_response(
            "401 Unauthorized",
            "Content-Type: application/json\r\n",
            r#"{"message":"This account requires a password reset.","code":"example"}"#,
        );
        let error = login(&client(), &url, "test bot", "do-not-print").unwrap_err();
        server.join().unwrap();
        assert_eq!(
            error.to_string(),
            "Login failed (HTTP 401 Unauthorized): This account requires a password reset."
        );
    }

    #[test]
    fn login_errors_handle_plain_text_empty_bodies_and_redact_the_password() {
        for (body, expected) in [
            ("Too many attempts.", "Too many attempts."),
            ("", "The server returned no explanation."),
            ("Rejected do-not-print", "Rejected [redacted]"),
        ] {
            let (url, server) = http_response("429 Too Many Requests", "", body);
            let error = login(&client(), &url, "test bot", "do-not-print").unwrap_err();
            server.join().unwrap();
            assert_eq!(
                error.to_string(),
                format!("Login failed (HTTP 429 Too Many Requests): {expected}")
            );
        }
    }

    #[test]
    fn successful_http_response_requires_a_nonempty_session_cookie() {
        for headers in [
            "",
            "Set-Cookie: theme=dark; Path=/\r\n",
            "Set-Cookie: hanabi.sid=; Max-Age=0; Path=/\r\n",
        ] {
            let (url, server) = http_response("200 OK", headers, r#"{"userId":123}"#);
            let error = login(&client(), &url, "test bot", "do-not-print").unwrap_err();
            server.join().unwrap();
            assert_eq!(
                error.to_string(),
                "Login succeeded but no hanabi.sid session cookie was returned"
            );
        }
    }

    #[test]
    fn welcome_accepts_current_and_legacy_account_fields() {
        for payload in [
            r#"{"userId":123,"username":"test bot","muted":false,"firstTimeUser":false,"settings":{},"friends":[],"blocked":[],"playingAtTables":[]}"#,
            r#"{"userID":123,"username":"test bot","muted":false,"totalGames":42}"#,
        ] {
            let welcome: WelcomeMessage = serde_json::from_str(payload).unwrap();
            assert_eq!(welcome.user_id, 123);
            assert_eq!(welcome.username, "test bot");
        }
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::net::TcpListener;
    use tungstenite::protocol::Role;

    // Exercise actual outgoing frames without contacting Hanabi Live.
    fn socket_pair() -> (Socket, WebSocket<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (
            WebSocket::from_raw_socket(MaybeTlsStream::Plain(client), Role::Client, None),
            WebSocket::from_raw_socket(server, Role::Server, None),
        )
    }

    fn connection() -> (HanabClient, WebSocket<TcpStream>) {
        let (client, server) = socket_pair();
        (
            HanabClient {
                client,
                connect: None,
                restart_announced: false,
                user_id: 1,
                username: "test bot".into(),
                user_states: BTreeMap::new(),
                table_states: BTreeMap::new(),
                table_id: 0,
                game: None,
                game_actions: Vec::new(),
                replay_segment: None,
                next_request_id: 1,
                pending_requests: BTreeMap::new(),
                follow: None,
                auto_joined: BTreeSet::new(),
                web: None,
                games_started: 0,
                interrupted: None,
                notes: false,
            },
            server,
        )
    }

    fn receive(server: &mut WebSocket<TcpStream>, expected_command: &str) -> Value {
        receive_frame(server, expected_command)["data"].clone()
    }

    fn receive_frame(server: &mut WebSocket<TcpStream>, expected_command: &str) -> Value {
        let message = server.read().unwrap().into_text().unwrap();
        let frame: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(frame["request"], expected_command);
        assert!(frame["id"].as_u64().is_some_and(|id| id > 0));
        assert_eq!(frame.as_object().unwrap().len(), 3);
        frame
    }

    fn assert_no_message(server: &mut WebSocket<TcpStream>) {
        server.get_mut().set_nonblocking(true).unwrap();
        let result = server.read();
        server.get_mut().set_nonblocking(false).unwrap();
        assert!(matches!(result, Err(tungstenite::Error::Io(error))
            if error.kind() == std::io::ErrorKind::WouldBlock));
    }

    fn init(mode: Value) -> InitMessage {
        serde_json::from_value(json!({
            "tableId":42, "playerNames":["test bot","Alice"],
            "mode":mode, "options":{"variantRecipe":"r-y-g-b-p"},
            "customDeal":false, "startedAt":"2026-12-03T12:00:00.000Z",
            "variant":{
                "variant":{"id":0,"recipe":"r-y-g-b-p","name":"No Variant",
                    "suits":["Red","Yellow","Green","Blue","Purple"]},
                "suits":[{"name":"Red","id":"r","pip":"hanabiRed1"},
                    {"name":"Yellow","id":"y","pip":"hanabiYellow2"},
                    {"name":"Green","id":"g","pip":"hanabiGreen3"},
                    {"name":"Blue","id":"b","pip":"hanabiBlue4"},
                    {"name":"Purple","id":"p","pip":"hanabiWhite5"}],
                "colors":[]
            }
        }))
        .unwrap()
    }

    /// A `gameInit` of a custom variant the vendored catalogue does not know: Rainbow-Ones,
    /// Critical Threes and Abundant Twos with a reversed White suit, as the server sends it.
    fn custom_init() -> Value {
        json!({
            "tableId":42, "playerNames":["test bot","Alice"],
            "mode":{"type":"playing","ourPlayerIndex":0},
            "options":{"variantRecipe":"r-y-g-b-wh.rev_1ra_3crit_2abundant"},
            "customDeal":false, "startedAt":"2026-12-03T12:00:00.000Z",
            "variant":{
                "variant":{"id":4711,"recipe":"r-y-g-b-wh.rev_1ra_3crit_2abundant",
                    "name":"Rainbow-Ones & Critical Threes & Abundant Twos & White Reversed",
                    "suits":["Red","Yellow","Green","Blue","White Reversed"],
                    "specialRanks":[{"rank":1,"allClueColors":true}],
                    "criticalRanks":[3],"abundantRanks":[2]},
                "suits":[{"name":"Red","id":"r","pip":"hanabiRed1"},
                    {"name":"Yellow","id":"y","pip":"hanabiYellow2"},
                    {"name":"Green","id":"g","pip":"hanabiGreen3"},
                    {"name":"Blue","id":"b","pip":"hanabiBlue4"},
                    {"name":"White","id":"wh","pip":"moon","fill":"#d9d9d9","noClueColors":true}],
                "colors":[{"name":"Red","fill":"#e50000"}]
            }
        })
    }

    #[test]
    fn game_init_builds_the_variant_from_its_rules() {
        let init: InitMessage = serde_json::from_value(custom_init()).unwrap();
        let variant = Variant::from_rules(init.variant.as_ref().unwrap()).unwrap();
        assert_eq!(variant.recipe, "r-y-g-b-wh.rev_1ra_3crit_2abundant");
        assert!(variant.suits[4].reversed && variant.suits[4].no_clue_colors);
        let (blue, white) = (3, 4);
        assert_eq!(
            variant.copies(variant.identity(blue, 3)),
            1,
            "critical threes"
        );
        assert_eq!(
            variant.copies(variant.identity(blue, 2)),
            3,
            "abundant twos"
        );
        assert_eq!(variant.copies(variant.identity(white, 5)), 3, "reversed");
        assert_eq!(
            variant.num_cards(),
            50,
            "a critical rank and an abundant rank"
        );
        let red = variant.clue_id(ClueValue::Color(0)).unwrap();
        assert!(
            variant.touch(red).contains(variant.identity(blue, 1)),
            "rainbow ones"
        );
        assert!(!variant.touch(red).contains(variant.identity(white, 1)));
        // the same rules as the recipe gives
        let built = Variant::by_recipe(&variant.recipe).unwrap();
        assert_eq!(built.num_cards(), variant.num_cards());
        assert!(
            variant
                .clue_ids()
                .all(|clue| built.touch(clue) == variant.touch(clue))
        );
        assert!(
            variant
                .all_identities()
                .iter()
                .all(|i| built.copies(i) == variant.copies(i))
        );
    }

    /// `custom_init` with plain ranks, white the right way up and `extra` suits after its
    /// five.
    fn init_with_suits(extra: &[(&str, Value)]) -> InitMessage {
        let mut message = custom_init();
        let rules = &mut message["variant"]["variant"];
        for key in [
            "specialRanks",
            "criticalRanks",
            "abundantRanks",
            "id",
            "recipe",
        ] {
            rules.as_object_mut().unwrap().remove(key);
        }
        rules["name"] = json!("Custom");
        rules["suits"][4] = json!("White");
        let names = rules["suits"].as_array_mut().unwrap();
        names.extend(extra.iter().map(|(name, _)| json!(name)));
        let suits = message["variant"]["suits"].as_array_mut().unwrap();
        suits.extend(extra.iter().map(|(_, suit)| suit.clone()));
        serde_json::from_value(message).unwrap()
    }

    #[test]
    fn game_init_takes_seven_and_eight_suits() {
        let purple = (
            "Purple",
            json!({"name":"Purple","id":"p","pip":"hanabiWhite5"}),
        );
        let teal = (
            "Teal",
            json!({"name":"Teal","id":"t","pip":"hanabiAltWhite6"}),
        );
        let black = (
            "Black",
            json!({"name":"Black","id":"bk","pip":"hanabiBlack","oneOfEach":true}),
        );
        let init = init_with_suits(&[purple.clone(), teal.clone()]);
        let game = HanabGame::from_message(&init).unwrap();
        assert_eq!((game.variant.num_suits(), game.state.deck_total), (7, 70));
        let init = init_with_suits(&[purple, teal, black]);
        let game = HanabGame::from_message(&init).unwrap();
        assert_eq!((game.variant.num_suits(), game.state.deck_total), (8, 75));
    }

    #[test]
    fn game_init_refuses_variants_beyond_the_engine_cleanly() {
        let suit = |name: &'static str, id: &str| (name, json!({"name":name,"id":id,"pip":"x"}));
        let init = init_with_suits(&[
            suit("Purple", "p"),
            suit("Teal", "t"),
            suit("Black", "bk"),
            suit("Pink", "pi"),
        ]);
        let reason = HanabGame::from_message(&init).err().unwrap();
        assert!(reason.contains("more than eight suits"), "{reason}");
        let (mut bot, mut server) = connection();
        bot.process_message("gameInit", &custom_init().to_string())
            .unwrap();
        assert!(bot.game.is_none(), "conventions do not cover special ranks");
        assert_no_message(&mut server);
    }

    fn initial_events() -> Vec<Value> {
        let mut events = Vec::new();
        for order in 0..5 {
            events.push(json!({"type":"draw","playerIndex":0,"order":order}));
        }
        for rank in 1..=5 {
            events.push(json!({"type":"draw","playerIndex":1,"order":rank+4,
                "identity":{"suitIndex":0,"rank":rank}}));
        }
        events
    }

    fn game_event(game: &mut HanabGame, event: Value) {
        game.process_action(&serde_json::from_value(event).unwrap());
    }

    fn dealt_game() -> HanabGame {
        let mut game =
            HanabGame::from_message(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap();
        for event in initial_events() {
            game_event(&mut game, event);
        }
        game
    }

    #[test]
    fn json_frames_reconnect_play_and_rebuild_the_finished_game() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/hanabi-live-json-frames.json"
        ))
        .unwrap();
        let (mut bot, mut server) = connection();
        let hub = Hub::new(Config::default());
        bot.web = Some(Arc::clone(&hub));
        let board = |hub: &Hub| -> Value {
            let response = hub.handle(&web::Request {
                method: "GET".into(),
                path: "/api/board".into(),
                ..web::Request::default()
            });
            assert_eq!(response.status, 200);
            serde_json::from_slice(&response.body).unwrap()
        };
        let mut expected_id = 1;
        for frame in fixture["frames"].as_array().unwrap() {
            bot.process_frame(&frame.to_string()).unwrap();
            let request = match (frame["event"].as_str(), frame["reply"].as_u64()) {
                (Some("welcome"), _) => Some("tableReattend"),
                (Some("tableJoined"), _) => Some("gameInitLoad"),
                (_, Some(2)) => Some("gameStateLoad"),
                (Some("gameState"), _) => Some("gameLoaded"),
                (Some("gameEvent"), _) if frame["data"]["events"][2]["turn"] == 2 => {
                    let game = bot.game.as_ref().unwrap();
                    assert_eq!((game.status.score, game.status.turn), (1, 2));
                    assert_eq!(game.hands[1].len(), 5);
                    assert_eq!(game.hands[1][0].index, 10);
                    // the web UI shows the live table from our seat, with our decision
                    let live = board(&hub);
                    assert_eq!(live["session"]["live"], true);
                    assert_eq!(live["session"]["complete"], false);
                    assert_eq!(live["session"]["observer"], 0);
                    assert_eq!(live["session"]["bot"], 0);
                    assert_eq!(live["session"]["bot_name"], "test bot");
                    assert_eq!(live["session"]["table"], "Current game");
                    assert_eq!(live["session"]["result"], "playing");
                    assert_eq!(live["session"]["decisions"], json!([3]));
                    assert_eq!(live["board"]["decision"]["turn"], 3);
                    Some("playerAction")
                }
                (Some("gameFinished"), _) => {
                    assert_eq!(bot.game_actions.len(), 18);
                    // The finished history replaces hidden draws with identities.
                    assert_eq!(
                        serde_json::to_value(&bot.game_actions[0]).unwrap(),
                        frame["data"]["events"][0]
                    );
                    assert_eq!(bot.replay_segment, Some(3));
                    assert!(!bot.game.as_ref().unwrap().can_act);
                    // the unhidden history makes every seat's view available
                    let finished = board(&hub);
                    assert_eq!(finished["session"]["complete"], true, "{finished}");
                    assert_eq!(finished["session"]["live"], false);
                    // the current protocol names the game in `view`
                    assert_eq!(finished["session"]["game_id"], 124);
                    let label = finished["session"]["label"].as_str().unwrap();
                    assert!(
                        label.starts_with("#1 · Current game · hanab.live 124 · "),
                        "{label}"
                    );
                    assert_eq!(finished["session"]["result"], "score 1, terminated by vote");
                    // a finished game becomes a replay, the bot's seat stays marked
                    assert_eq!(finished["session"]["bot"], 0);
                    None
                }
                _ => None,
            };
            if let Some(command) = request {
                let outgoing = receive_frame(&mut server, command);
                assert_eq!(outgoing["id"], expected_id);
                assert_eq!(outgoing["data"]["tableId"], 42);
                if command == "playerAction" {
                    serde_json::from_value::<ActionMessage>(outgoing["data"].clone()).unwrap();
                }
                expected_id += 1;
            }
            assert_no_message(&mut server);
        }
        assert_eq!(expected_id, 6);
        assert!(bot.pending_requests.is_empty());
        assert_eq!(bot.table_states[&42].phase, TablePhase::SharedReplay);
        assert_eq!(bot.replay_segment, Some(1));
        let game = bot.game.as_ref().unwrap();
        assert_eq!(
            (game.status.turn, game.status.score, game.status.clues),
            (3, 1, 7)
        );
        assert!(game.hands.iter().all(|hand| hand.len() == 5));
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    fn sessions(hub: &Hub) -> Vec<Value> {
        let response = hub.handle(&web::Request {
            method: "GET".into(),
            path: "/api/sessions".into(),
            ..web::Request::default()
        });
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        body["sessions"].as_array().unwrap().clone()
    }

    #[test]
    fn game_ends_are_read_by_name_or_number_and_unknown_events_are_skipped() {
        for (end, expected) in [
            (json!("strikeout"), "strikeout"),
            (json!(2), "strikeout"),
            (json!(10), "terminatedByVote"),
            (json!(42), "ending 42"),
        ] {
            let mut game = dealt_game();
            // an unknown event in the batch must not drop the game end with it
            let batch: GameEventBatch = serde_json::from_value(json!({"events":[
                {"type":"somethingNew","x":1},
                {"type":"gameOver","endCondition":end,"playerIndex":0},
            ]}))
            .unwrap();
            let GameEventBatch::Current { events } = batch else {
                panic!("current batch")
            };
            for event in &events {
                game.process_action(event);
            }
            assert!(!game.is_live());
            assert_eq!(game.end_condition.as_deref(), Some(expected));
        }
    }

    #[test]
    fn leaving_a_running_game_marks_it_and_a_reload_continues_its_session() {
        let (mut bot, mut server) = connection();
        let hub = Hub::new(Config::default());
        bot.web = Some(Arc::clone(&hub));
        let start = |bot: &mut HanabClient, server: &mut WebSocket<TcpStream>| {
            bot.process_message(
                "gameInit",
                &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0})))
                    .unwrap(),
            )
            .unwrap();
            receive(server, "gameStateLoad");
            let events: Vec<Value> = initial_events()
                .into_iter()
                .chain([json!({"type":"turn","turn":0,"currentPlayerIndex":1})])
                .collect();
            bot.process_message(
                "gameState",
                &json!({"tableId":42,"events":events}).to_string(),
            )
            .unwrap();
            receive(server, "gameLoaded");
        };
        start(&mut bot, &mut server);
        assert_eq!(sessions(&hub)[0]["result"], "playing");
        bot.process_message("tableLeft", r#"{"tableId":42}"#)
            .unwrap();
        let list = sessions(&hub);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["live"], false, "{list:?}");
        assert_eq!(list[0]["result"], "abandoned at turn 1");
        // back at the same game (a reconnect): the same session, live again
        bot.table_id = 42;
        start(&mut bot, &mut server);
        let list = sessions(&hub);
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0]["key"], "live-1");
        assert_eq!(list[0]["live"], true);
        // a new game on the restarted table is a new session
        bot.game.as_mut().unwrap().finished = true;
        bot.publish();
        start(&mut bot, &mut server);
        let list = sessions(&hub);
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0]["key"], "live-2");
        assert_eq!(list[1]["live"], false);
        assert_no_message(&mut server);
    }

    #[test]
    fn an_announced_server_restart_reconnects_and_continues_the_game() {
        let (mut bot, mut server) = connection();
        let hub = Hub::new(Config::default());
        bot.web = Some(Arc::clone(&hub));
        bot.process_message(
            "gameInit",
            &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap(),
        )
        .unwrap();
        receive(&mut server, "gameStateLoad");
        let events: Vec<Value> = initial_events()
            .into_iter()
            .chain([json!({"type":"turn","turn":0,"currentPlayerIndex":1})])
            .collect();
        let state = json!({"tableId":42,"events":events}).to_string();
        bot.process_message("gameState", &state).unwrap();
        receive(&mut server, "gameLoaded");

        // the first attempt finds the server still down
        let (next_client, mut next_server) = socket_pair();
        let mut attempts = vec![Ok(next_client), Err("connection refused".to_string())];
        bot.connect = Some(Box::new(move || attempts.pop().unwrap()));
        let restart = json!({"event":"serverRestart","data":{"message":"<b>Update</b>"}});
        server
            .send(Message::Text(restart.to_string().into()))
            .unwrap();
        server.close(None).unwrap();
        drop(server);
        bot.receive();
        assert!(bot.restart_announced);
        bot.disconnected();
        assert_eq!(sessions(&hub)[0]["live"], false);
        bot.client = bot
            .reconnect(Duration::from_secs(5), Duration::from_millis(1))
            .unwrap();

        // the new connection's welcome brings the bot back to its game
        let welcome = json!({
            "userId":1,"username":"test bot","playingAtTables":[42],
            "users":[],
            "tables":[{"tableId":42,"phase":{"type":"playing"},"playerNames":["test bot","Alice"],
                "settings":{"name":"Current game","maxPlayers":6,"options":{"variantRecipe":"r-y-g-b-p"}},
                "owner":{"userId":2,"username":"Alice"},"passwordProtected":false,
                "progress":0,"spectators":[]}]
        });
        bot.process_message("welcome", &welcome.to_string())
            .unwrap();
        assert_eq!(receive(&mut next_server, "tableReattend")["tableId"], 42);
        bot.process_message(
            "gameInit",
            &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap(),
        )
        .unwrap();
        receive(&mut next_server, "gameStateLoad");
        bot.process_message("gameState", &state).unwrap();
        receive(&mut next_server, "gameLoaded");
        let list = sessions(&hub);
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0]["key"], "live-1");
        assert_eq!(list[0]["live"], true);
    }

    #[test]
    fn server_shutdown_and_restart_close_codes_announce_a_restart() {
        // as hanab.live sent it: serverShutdown, then close 1012 without TLS close_notify
        let (mut bot, mut server) = connection();
        let shutdown = json!({"event":"serverShutdown","data":{}});
        server
            .send(Message::Text(shutdown.to_string().into()))
            .unwrap();
        drop(server);
        bot.receive();
        assert!(bot.restart_announced);

        // the close code alone announces it too
        let (mut bot, mut server) = connection();
        server
            .close(Some(tungstenite::protocol::CloseFrame {
                code: CloseCode::Restart,
                reason: "Server maintenance".into(),
            }))
            .unwrap();
        drop(server);
        bot.receive();
        assert!(bot.restart_announced);

        // a normal close does not
        let (mut bot, mut server) = connection();
        server.close(None).unwrap();
        drop(server);
        bot.receive();
        assert!(!bot.restart_announced);
    }

    #[test]
    fn reconnecting_gives_up_when_the_server_stays_down() {
        let (mut bot, _server) = connection();
        let mut attempts = 0;
        bot.connect = Some(Box::new(move || {
            attempts += 1;
            Err(format!("attempt {attempts} refused"))
        }));
        let error = bot
            .reconnect(Duration::from_millis(50), Duration::from_millis(1))
            .err()
            .unwrap();
        assert!(error.starts_with("Could not reconnect within"), "{error}");

        // an unannounced close ends the bot without reconnecting
        let (mut bot, server) = connection();
        bot.connect = Some(Box::new(|| panic!("must not reconnect")));
        drop(server);
        assert_eq!(bot.run(), Ok(()));
    }

    #[test]
    fn a_shared_replay_table_names_the_finished_game() {
        let (mut bot, mut server) = connection();
        let hub = Hub::new(Config::default());
        bot.web = Some(Arc::clone(&hub));
        bot.process_message(
            "table",
            &table(42, "playing", "Alice", &["test bot", "Alice"], 6),
        )
        .unwrap();
        bot.process_message(
            "gameInit",
            &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap(),
        )
        .unwrap();
        receive(&mut server, "gameStateLoad");
        assert_eq!(
            bot.game.as_ref().unwrap().table_name.as_deref(),
            Some("Table")
        );
        // a finished message without an id, then the table turns into the shared replay
        bot.process_message(
            "gameFinished",
            r#"{"tableId":42,"sharedReplay":{"turn":0}}"#,
        )
        .unwrap();
        assert_eq!(bot.game.as_ref().unwrap().game_id, None);
        bot.process_message(
            "table",
            &json!({"tableId":42,"phase":{"type":"sharedReplay","gameId":777},
                "playerNames":["test bot","Alice"],"settings":{"name":"Renamed"}})
            .to_string(),
        )
        .unwrap();
        let list = sessions(&hub);
        assert_eq!(list[0]["game_id"], 777);
        // the table's new name is for its next round
        assert_eq!(list[0]["table"], "Table");
        assert_eq!(list[0]["live"], false);
        assert!(
            list[0]["label"]
                .as_str()
                .unwrap()
                .contains("hanab.live 777")
        );
        assert_no_message(&mut server);
    }

    #[test]
    fn table_joined_loads_started_games_and_replays_but_waits_in_pregame() {
        for stage in ["pregame", "justStarted", "playing", "replay"] {
            let (mut bot, mut server) = connection();
            bot.game = Some(dealt_game());
            bot.replay_segment = Some(3);
            bot.process_frame(
                &json!({"event":"tableJoined","data":{"tableId":42,"stage":stage}}).to_string(),
            )
            .unwrap();
            assert_eq!(bot.table_id, 42);
            assert!(bot.game.is_none());
            assert!(bot.replay_segment.is_none());
            if stage != "pregame" {
                assert_eq!(receive(&mut server, "gameInitLoad"), json!({"tableId":42}));
            }
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn setup_replies_are_correlated_and_cannot_restore_a_departed_table() {
        let (mut bot, mut server) = connection();
        for table in [42, 99] {
            bot.process_frame(
                &json!({"event":"tableJoined","data":{"tableId":table,"stage":"playing"}})
                    .to_string(),
            )
            .unwrap();
            assert_eq!(
                receive(&mut server, "gameInitLoad"),
                json!({"tableId":table})
            );
        }
        let mut setup =
            serde_json::to_value(init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap();
        setup.as_object_mut().unwrap().remove("tableId");
        // The old reply has no table ID, and must not initialize the new table.
        bot.process_frame(&json!({"reply":1,"data":setup}).to_string())
            .unwrap();
        assert!(bot.game.is_none());
        assert_no_message(&mut server);
        bot.process_frame(&json!({"reply":2,"data":setup}).to_string())
            .unwrap();
        assert!(bot.game.is_some());
        assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":99}));
        // A duplicate reply and an unrelated acknowledgement have no effect.
        for frame in [json!({"reply":2,"data":setup}), json!({"reply":3})] {
            bot.process_frame(&frame.to_string()).unwrap();
            assert_no_message(&mut server);
        }
        bot.process_frame(r#"{"event":"tableJoined","data":{"tableId":99,"stage":"justStarted"}}"#)
            .unwrap();
        assert_eq!(receive(&mut server, "gameInitLoad"), json!({"tableId":99}));
        bot.process_frame(r#"{"event":"tableLeft","data":{"tableId":99}}"#)
            .unwrap();
        bot.process_frame(&json!({"reply":4,"data":setup}).to_string())
            .unwrap();
        assert_eq!(bot.table_id, 0);
        assert!(bot.game.is_none());
        assert!(bot.pending_requests.is_empty());
        assert_no_message(&mut server);
    }

    #[test]
    fn refused_requests_and_malformed_frames_do_not_initialize_a_game() {
        let (mut bot, mut server) = connection();
        for malformed in [
            "welcome {}",
            "{",
            "null",
            "{}",
            r#"{"reply":"1"}"#,
            r#"{"event":"welcome","data":{}}"#,
        ] {
            assert!(bot.process_frame(malformed).is_err());
        }
        bot.process_frame(r#"{"event":"tableJoined","data":{"tableId":42,"stage":"playing"}}"#)
            .unwrap();
        receive(&mut server, "gameInitLoad");
        bot.process_frame(r#"{"reply":1,"error":{"message":"You are not at this table."}}"#)
            .unwrap();
        assert!(bot.game.is_none());
        assert!(bot.pending_requests.is_empty());
        bot.send("tableJoin", r#"{"tableId":42,"password":"secret"}"#);
        receive(&mut server, "tableJoin");
        bot.process_frame(r#"{"reply":2,"error":{"message":"Incorrect password."}}"#)
            .unwrap();
        assert_eq!(bot.table_id, 0);
        assert!(bot.pending_requests.is_empty());
        bot.process_frame(
            r#"{"event":"welcome","data":{"userId":7,"username":"bot","muted":false}}"#,
        )
        .unwrap();
        assert_eq!(bot.user_id, 7);
        assert_no_message(&mut server);
    }

    #[test]
    fn batched_events_apply_completely_before_acting_and_ignore_other_tables() {
        let (mut bot, mut server) = connection();
        bot.table_id = 42;
        bot.game = Some(dealt_game());
        bot.process_frame(r#"{"event":"gameEvent","data":{"tableId":99,"events":[{"type":"turn","turn":2,"currentPlayerIndex":0}]}}"#).unwrap();
        assert_eq!(bot.game.as_ref().unwrap().status.turn, 0);
        assert!(bot.game_actions.is_empty());
        bot.process_frame(r#"{"event":"gameEvent","data":{"tableId":42,"events":[{"type":"turn","turn":2,"currentPlayerIndex":0},{"type":"gameOver","endCondition":"terminatedByVote","voters":[0,1]}]}}"#).unwrap();
        assert_eq!(bot.game.as_ref().unwrap().status.turn, 2);
        assert_eq!(bot.game_actions.len(), 2);
        assert!(!bot.game.as_ref().unwrap().can_act);
        assert_no_message(&mut server);
    }

    #[test]
    fn replay_snapshots_restore_the_cursor_and_never_send_moves() {
        let (mut bot, mut server) = connection();
        bot.table_id = 42;
        bot.game = Some(dealt_game());
        bot.process_frame(
            &json!({"event":"gameState","data":{
                "tableId":42,"events":initial_events(),
                "phase":{"type":"replay","deck":[],"sharedReplay":{"turn":4}}
            }})
            .to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
        assert_eq!(bot.replay_segment, Some(4));
        assert!(!bot.game.as_ref().unwrap().can_act);
        assert_no_message(&mut server);
    }

    #[test]
    fn paused_snapshots_wait_for_resume_before_sending_a_move() {
        let (mut bot, mut server) = connection();
        bot.table_id = 42;
        bot.game = Some(dealt_game());
        bot.process_frame(
            &json!({"event":"gameState","data":{
                "tableId":42,"events":initial_events(),
                "phase":{"type":"playing","pause":{"pausingPlayerIndex":1,"queued":false}}
            }})
            .to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
        assert_no_message(&mut server);
        bot.process_frame(r#"{"event":"pause","data":{"tableId":99,"queued":false}}"#)
            .unwrap();
        assert!(bot.game.as_ref().unwrap().paused);
        assert_no_message(&mut server);
        bot.process_frame(r#"{"event":"pause","data":{"tableId":42,"queued":false}}"#)
            .unwrap();
        assert_eq!(receive(&mut server, "playerAction")["tableId"], 42);
        bot.process_frame(r#"{"event":"pause","data":{"tableId":42,"queued":false}}"#)
            .unwrap();
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn current_protocol_reconnects_plays_once_and_finishes_in_shared_replay() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/hanabi-live-current-protocol.json"
        ))
        .unwrap();
        let (mut bot, mut server) = connection();
        for message in fixture["messages"].as_array().unwrap() {
            let command = message["command"].as_str().unwrap();
            let payload = &message["payload"];
            bot.process_message(command, &payload.to_string())
                .unwrap_or_else(|error| panic!("{command}: {error}"));
            match command {
                "welcome" => {
                    assert_eq!(bot.user_states.len(), 7);
                    assert!(matches!(
                        bot.user_states[&3].activity,
                        UserActivity::SoloReplay
                    ));
                    assert_eq!(bot.table_states.len(), 4);
                    assert_eq!(bot.table_id, 42);
                    assert_eq!(receive(&mut server, "tableReattend"), json!({"tableId":42}));
                }
                "tableStarted" => {
                    assert_eq!(receive(&mut server, "gameInitLoad"), json!({"tableId":42}));
                }
                "gameInit" => {
                    assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
                }
                "gameState" => {
                    assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
                    assert_eq!(bot.game_actions.len(), 12);
                    assert_eq!(bot.game.as_ref().unwrap().current_player_index, Some(1));
                }
                "gameEvent" if payload["event"]["turn"] == 2 => {
                    let action: ActionMessage =
                        serde_json::from_value(receive(&mut server, "playerAction")).unwrap();
                    assert_eq!(action.table_id, 42);
                    bot.act().unwrap();
                }
                _ => {}
            }
            assert_no_message(&mut server);
        }
        assert_eq!(bot.table_states[&42].phase, TablePhase::SharedReplay);
        assert!(!bot.table_states[&42].has_active_player("test bot"));
        let game = bot.game.as_ref().unwrap();
        assert_eq!(
            (game.status.turn, game.status.score, game.status.clues),
            (3, 1, 7)
        );
        assert!(game.hands.iter().all(|hand| hand.len() == 5));
        assert_eq!(bot.game_actions.len(), 17);
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn lobby_payloads_from_log_update_state_and_accept_server_chat() {
        let (mut bot, _server) = connection();
        // Minimized, anonymized shapes from bot.log, including fields we ignore.
        for (command, payload) in [
            (
                "userList",
                json!({"users":[{"userId":7,"username":"Alice",
                "activity":{"type":"sharedReplay","tableId":42},"inactive":false,
                "bot":false,"hGroupConventions":true,"hGroupLevel":7}]}),
            ),
            (
                "tableList",
                json!({"tables":[{"tableId":42,"joined":false,
                "phase":"sharedReplay","playerNames":["Alice","Bob"],
                "settings":{"name":"Test table","options":{"variantRecipe":"r-y-g-b-p"}},
                "progress":50,"numPlayers":2}]}),
            ),
            ("lobbyStatus", json!({"type":"loading"})),
            (
                "chat",
                json!({"text":"Welcome!","kind":{"type":"public","author":{"type":"server"}},"sentAt":1234}),
            ),
            ("lobbyStatus", json!({"type":"ready","totalGames":42})),
            (
                "user",
                json!({"userId":7,"username":"Alice","activity":{"type":"lobby"},"inactive":false}),
            ),
            ("userInactive", json!({"userId":7,"inactive":true})),
            (
                "table",
                json!({"tableId":42,"joined":false,"phase":"pregame","playerNames":["Alice"],"settings":{"name":"Next game"}}),
            ),
        ] {
            bot.process_message(command, &payload.to_string()).unwrap();
        }
        assert!(bot.user_states[&7].inactive);
        assert!(matches!(bot.user_states[&7].activity, UserActivity::Lobby));
        assert_eq!(bot.table_states[&42].phase, TablePhase::Pregame);
        assert_eq!(bot.table_id, 0);
        bot.process_message("userLeft", r#"{"userId":7}"#).unwrap();
        bot.process_message("tableGone", r#"{"tableId":42}"#)
            .unwrap();
        assert!(bot.user_states.is_empty());
        assert!(bot.table_states.is_empty());
    }

    #[test]
    fn private_join_commands_use_activity_and_current_table_requests() {
        let (mut bot, mut server) = connection();
        bot.process_message("user", r#"{"userId":7,"username":"Alice","activity":{"type":"pregame","tableId":42},"inactive":false}"#).unwrap();
        bot.process_message(
            "chat",
            r#"{"text":"/join","kind":{"type":"private","author":{"type":"server"},"recipient":"test bot"}}"#,
        )
        .unwrap();
        assert_eq!(bot.table_id, 0);
        bot.process_message(
            "chat",
            r#"{"text":"/join","kind":{"type":"private","author":{"type":"user","username":"Alice"},"recipient":"test bot"}}"#,
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":42,"password":"secret"})
        );
        bot.process_message("tableJoined", r#"{"tableId":42}"#)
            .unwrap();
        assert_eq!(bot.table_id, 42);

        for activity in ["playing", "spectating", "sharedReplay"] {
            bot.process_message("user", &json!({
                "userId":7,"username":"Alice","activity":{"type":activity,"tableId":43},"inactive":false
            }).to_string()).unwrap();
            bot.process_message(
                "chat",
                r#"{"text":"/join","kind":{"type":"private","author":{"type":"user","username":"Alice"},"recipient":"test bot"}}"#,
            )
            .unwrap();
            assert_eq!(receive(&mut server, "tableSpectate"), json!({"tableId":43}));
            assert_eq!(bot.table_id, 43);
        }

        bot.process_message("user", r#"{"userId":7,"username":"Alice","activity":{"type":"playing","tableId":44},"inactive":false}"#).unwrap();
        bot.process_message(
            "table",
            r#"{"tableId":44,"phase":{"type":"playing"},"playerNames":["Alice","test bot"]}"#,
        )
        .unwrap();
        bot.process_message(
            "chat",
            r#"{"text":"/join","kind":{"type":"private","author":{"type":"user","username":"Alice"},"recipient":"test bot"}}"#,
        )
        .unwrap();
        assert_eq!(receive(&mut server, "tableReattend"), json!({"tableId":44}));
        assert_eq!(bot.table_id, 44);
        assert_no_message(&mut server);
    }

    #[test]
    fn solo_replay_activity_updates_do_not_join_a_private_table() {
        let (mut bot, mut server) = connection();
        bot.process_message("user", r#"{"userId":7,"username":"Alice","activity":{"type":"pregame","tableId":42},"inactive":false}"#).unwrap();
        for activity in ["soloReplay", "replay"] {
            bot.process_message(
                "user",
                &json!({
                    "userId":7,"username":"Alice","activity":{"type":activity},"inactive":false
                })
                .to_string(),
            )
            .unwrap();
            bot.process_message(
                "chat",
                r#"{"text":"/join","kind":{"type":"private","author":{"type":"user","username":"Alice"},"recipient":"test bot"}}"#,
            )
            .unwrap();
            assert!(matches!(
                bot.user_states[&7].activity,
                UserActivity::SoloReplay
            ));
            assert_eq!(bot.table_id, 0);
            assert_no_message(&mut server);
        }
    }

    fn table(table_id: usize, phase: &str, owner: &str, players: &[&str], max: usize) -> String {
        json!({
            "tableId":table_id,"phase":{"type":phase},"playerNames":players,
            "settings":{"name":"Table","maxPlayers":max,"options":{"variantRecipe":"r-y-g-b-p"}},
            "owner":{"userId":7,"username":owner},"passwordProtected":false,"progress":0
        })
        .to_string()
    }

    #[test]
    fn follow_joins_only_free_pregame_tables_of_the_followed_user_once() {
        let (mut bot, mut server) = connection();
        bot.follow = Some("alice".into());
        // Other owners, started games and full tables are left alone.
        for payload in [
            table(40, "pregame", "Bob", &["Bob"], 6),
            table(41, "playing", "Alice", &["Alice", "Bob"], 6),
            table(42, "pregame", "Alice", &["Alice", "Bob"], 2),
        ] {
            bot.process_message("table", &payload).unwrap();
        }
        assert_eq!(bot.table_id, 0);
        assert_no_message(&mut server);

        bot.process_message("table", &table(43, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":43,"password":"secret"})
        );
        assert_eq!(bot.table_id, 43);
        bot.process_message("tableJoined", r#"{"tableId":43,"stage":"pregame"}"#)
            .unwrap();
        // Seated in pregame: another table by the same owner does not pull us away.
        bot.process_message("table", &table(44, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        assert_no_message(&mut server);

        // A boot is respected: the table is not rejoined, but a later one is.
        bot.process_message("tableBooted", r#"{"tableId":43}"#)
            .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":44,"password":"secret"})
        );
        bot.process_message("tableLeft", r#"{"tableId":44}"#)
            .unwrap();
        bot.process_message("table", &table(43, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        bot.process_message("table", &table(44, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        assert_eq!(bot.table_id, 0);
        assert_no_message(&mut server);
    }

    #[test]
    fn follow_joins_on_welcome_and_after_ownership_transfer() {
        let (mut bot, mut server) = connection();
        bot.follow = Some("Alice".into());
        bot.process_message(
            "welcome",
            &json!({"userId":1,"username":"test bot","playingAtTables":[],"users":[],
                "tables":[serde_json::from_str::<Value>(&table(42, "pregame", "Alice", &["Alice"], 6)).unwrap()]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":42,"password":"secret"})
        );

        let (mut bot, mut server) = connection();
        bot.follow = Some("Alice".into());
        bot.process_message("table", &table(42, "pregame", "Bob", &["Bob", "Alice"], 6))
            .unwrap();
        assert_no_message(&mut server);
        bot.process_message(
            "tableOwner",
            r#"{"tableId":42,"owner":{"userId":2,"username":"Alice"}}"#,
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":42,"password":"secret"})
        );
    }

    #[test]
    fn follow_leaves_a_finished_replay_but_not_a_running_game() {
        let (mut bot, mut server) = connection();
        bot.follow = Some("Alice".into());
        bot.process_message(
            "table",
            &table(42, "playing", "Bob", &["test bot", "Alice"], 6),
        )
        .unwrap();
        bot.table_id = 42;
        bot.game = Some(dealt_game());
        bot.process_message("table", &table(43, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        assert_no_message(&mut server);

        bot.process_message(
            "gameFinished",
            r#"{"tableId":42,"sharedReplay":{"turn":3}}"#,
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "tableJoin"),
            json!({"tableId":43,"password":"secret"})
        );
        assert_eq!(bot.table_id, 43);
        assert!(bot.game.is_none());

        // A refused join returns the bot to the lobby without retrying.
        let id = bot.next_request_id - 1;
        bot.process_frame(&json!({"reply":id,"error":{"message":"Table is full."}}).to_string())
            .unwrap();
        assert_eq!(bot.table_id, 0);
        bot.process_message("table", &table(43, "pregame", "Alice", &["Alice"], 6))
            .unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn chat_ignores_join_requests_without_a_known_user_addressing_the_bot() {
        let (mut bot, mut server) = connection();
        bot.process_message("user", r#"{"userId":7,"username":"Alice","activity":{"type":"pregame","tableId":42},"inactive":false}"#).unwrap();
        for kind in [
            json!({"type":"private","author":{"type":"user","username":"Alice"},"recipient":"Bob"}),
            json!({"type":"private","author":{"type":"user","username":"Unknown"},"recipient":"test bot"}),
            json!({"type":"private","author":{"type":"server"},"recipient":"test bot"}),
            json!({"type":"private","author":{"type":"discord","username":"Alice"},"recipient":"test bot"}),
            json!({"type":"public","author":{"type":"user","username":"Alice"}}),
            json!({"type":"public","author":{"type":"discord"}}),
            json!({"type":"suggestion","recipient":"test bot","settings":{"name":"Suggested table","options":{"variantRecipe":"r-y-g-b-p"}}}),
        ] {
            bot.process_message("chat", &json!({"text":"/join","kind":kind}).to_string())
                .unwrap();
            assert_eq!(bot.table_id, 0);
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn public_dump_replays_only_user_messages_at_the_current_table() {
        let (mut bot, mut server) = connection();
        bot.table_id = 42;
        bot.game = Some(dealt_game());
        bot.game.as_mut().unwrap().status.turn = 9;
        bot.game_actions = initial_events()
            .into_iter()
            .map(|event| serde_json::from_value(event).unwrap())
            .collect();
        for turn in 1..=2 {
            bot.game_actions.push(GameAction::Turn {
                turn,
                current_player_index: Some(1),
            });
        }
        bot.replay_segment = Some(1);

        for (table_id, author) in [
            (None, json!({"type":"user","username":"Alice"})),
            (Some(43), json!({"type":"user","username":"Alice"})),
            (Some(42), json!({"type":"server"})),
            (Some(42), json!({"type":"discord","username":"Alice"})),
        ] {
            bot.process_message(
                "chat",
                &json!({
                    "text":"dump","tableId":table_id,"kind":{"type":"public","author":author}
                })
                .to_string(),
            )
            .unwrap();
            assert_eq!(bot.game.as_ref().unwrap().status.turn, 9);
        }

        bot.process_message(
            "chat",
            r#"{"text":"dump","tableId":42,"kind":{"type":"public","author":{"type":"user","username":"Alice"}}}"#,
        )
        .unwrap();
        let game = bot.game.as_ref().unwrap();
        assert_eq!(game.status.turn, 1);
        assert!(game.hands.iter().all(|hand| hand.len() == 5));
        assert_no_message(&mut server);
    }

    #[test]
    fn reconnect_without_joined_flag_prefers_active_membership_over_old_replays() {
        for (replay_phase, phase) in [
            (json!("sharedReplay"), json!("pregame")),
            (json!("sharedReplay"), json!("playing")),
            (
                json!({"type":"sharedReplay","gameId":123}),
                json!({"type":"pregame"}),
            ),
            (json!({"type":"sharedReplay"}), json!({"type":"playing"})),
        ] {
            let (mut bot, mut server) = connection();
            bot.process_message(
                "tableList",
                &json!({"tables":[
                    {"tableId":41,"phase":replay_phase,"playerNames":["test bot","Alice"]},
                    {"tableId":42,"phase":phase,"playerNames":["test bot","Alice"]}
                ]})
                .to_string(),
            )
            .unwrap();
            assert_eq!(receive(&mut server, "tableReattend"), json!({"tableId":42}));
            assert_eq!(bot.table_id, 42);
            assert_eq!(bot.table_states.len(), 2);
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn welcome_alone_rejoins_the_game_we_are_playing() {
        // The current server sends no tableList; welcome carries the tables.
        let (mut bot, mut server) = connection();
        bot.process_message(
            "welcome",
            &json!({
                "userId":1,"username":"test bot","muted":false,"firstTimeUser":false,
                "settings":{},"friends":[],"blocked":[],"playingAtTables":[42],
                "spectatingAtTables":[],"users":[],
                "tables":[
                    {"tableId":41,"phase":{"type":"sharedReplay","gameId":1,"progress":100},
                     "playerNames":["test bot","Alice"]},
                    {"tableId":42,"phase":{"type":"playing","progress":10},
                     "playerNames":["test bot","Alice"]}
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "tableReattend"), json!({"tableId":42}));
        assert_eq!(bot.table_id, 42);
        assert_eq!(bot.table_states.len(), 2);
        assert_no_message(&mut server);

        // Without a table list, playingAtTables alone is enough.
        let (mut bot, mut server) = connection();
        bot.process_message(
            "welcome",
            r#"{"userId":1,"username":"test bot","muted":false,"playingAtTables":[7]}"#,
        )
        .unwrap();
        assert_eq!(receive(&mut server, "tableReattend"), json!({"tableId":7}));
        assert_no_message(&mut server);
    }

    #[test]
    fn reconnect_spectates_old_replay_when_no_active_membership_exists() {
        for phase in [
            json!("sharedReplay"),
            json!({"type":"sharedReplay","gameId":123}),
            json!({"type":"sharedReplay"}),
        ] {
            let (mut bot, mut server) = connection();
            bot.process_message(
                "tableList",
                &json!({"tables":[
                    {"tableId":41,"phase":{"type":"playing"},"playerNames":["Alice","Bob"]},
                    {"tableId":42,"phase":phase,"playerNames":["test bot","Alice"]}
                ]})
                .to_string(),
            )
            .unwrap();
            assert_eq!(receive(&mut server, "tableSpectate"), json!({"tableId":42}));
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn reported_game_state_acknowledges_loading_then_sends_the_opening_move() {
        let (mut bot, mut server) = connection();
        bot.process_message(
            "welcome",
            r#"{"userId":75582,"username":"hustenated1","muted":false}"#,
        )
        .unwrap();
        bot.process_message(
            "tableList",
            &json!({"tables":[
                {"tableId":9282,"phase":"playing","playerNames":["hustenated1","Alice","Bob"]}
            ]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "tableReattend"),
            json!({"tableId":9282})
        );
        bot.process_message("tableStarted", r#"{"tableId":9282,"stage":"inProgress"}"#)
            .unwrap();
        assert_eq!(
            receive(&mut server, "gameInitLoad"),
            json!({"tableId":9282})
        );
        let mut game_init = init(json!({"type":"playing","ourPlayerIndex":0}));
        game_init.table_id = 9282;
        game_init.player_names = vec!["hustenated1".into(), "Alice".into(), "Bob".into()];
        bot.process_message("gameInit", &serde_json::to_string(&game_init).unwrap())
            .unwrap();
        assert_eq!(
            receive(&mut server, "gameStateLoad"),
            json!({"tableId":9282})
        );
        assert_no_message(&mut server);

        bot.process_message(
            "gameState",
            include_str!("../../tests/fixtures/hanabi-live-game-state.json"),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":9282}));
        let action = receive(&mut server, "playerAction");
        assert_eq!(action["tableId"], 9282);
        assert_eq!(action["action"]["type"], "clue");
        let game = bot.game.as_ref().unwrap();
        assert_eq!(game.status.turn, 0);
        assert!(game.hands.iter().all(|hand| hand.len() == 5));
        assert_eq!(bot.game_actions.len(), 15);

        bot.process_message(
            "connected",
            r#"{"tableId":9282,"connected":[true,false,true]}"#,
        )
        .unwrap();
        bot.process_message(
            "clock",
            r#"{"tableId":9282,"playerTimesMs":[0,0,0],"currentPlayerIndex":0,"turnElapsedMs":0}"#,
        )
        .unwrap();
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn reported_four_player_state_acknowledges_loading_and_waits_for_own_turn() {
        let (mut bot, mut server) = connection();
        bot.process_message(
            "gameInit",
            &json!({
                "tableId":9355,"playerNames":["Alice","test bot","Bob","Carol"],
                "mode":{"type":"playing","ourPlayerIndex":1},"options":{"variantRecipe":"r-y-g-b-p"}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            receive(&mut server, "gameStateLoad"),
            json!({"tableId":9355})
        );
        bot.process_message(
            "gameState",
            &json!({"tableId":9355,"events":[
                {"type":"draw","playerIndex":0,"order":0,"identity":{"suitIndex":3,"rank":3}},
                {"type":"draw","playerIndex":0,"order":1,"identity":{"suitIndex":3,"rank":2}},
                {"type":"draw","playerIndex":0,"order":2,"identity":{"suitIndex":1,"rank":1}},
                {"type":"draw","playerIndex":0,"order":3,"identity":{"suitIndex":0,"rank":4}},
                {"type":"draw","playerIndex":1,"order":4},
                {"type":"draw","playerIndex":1,"order":5},
                {"type":"draw","playerIndex":1,"order":6},
                {"type":"draw","playerIndex":1,"order":7},
                {"type":"draw","playerIndex":2,"order":8,"identity":{"suitIndex":4,"rank":1}},
                {"type":"draw","playerIndex":2,"order":9,"identity":{"suitIndex":1,"rank":1}},
                {"type":"draw","playerIndex":2,"order":10,"identity":{"suitIndex":2,"rank":2}},
                {"type":"draw","playerIndex":2,"order":11,"identity":{"suitIndex":0,"rank":4}},
                {"type":"draw","playerIndex":3,"order":12,"identity":{"suitIndex":4,"rank":3}},
                {"type":"draw","playerIndex":3,"order":13,"identity":{"suitIndex":1,"rank":2}},
                {"type":"draw","playerIndex":3,"order":14,"identity":{"suitIndex":4,"rank":5}},
                {"type":"draw","playerIndex":3,"order":15,"identity":{"suitIndex":3,"rank":3}}
            ]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":9355}));
        let game = bot.game.as_ref().unwrap();
        assert_eq!(game.current_player_index, Some(0));
        assert!(game.hands.iter().all(|hand| hand.len() == 4));
        assert_eq!(bot.game_actions.len(), 16);
        assert_no_message(&mut server);

        // Once the opening player clues, the next live turn lets the bot act.
        bot.process_message(
            "gameEvent",
            r#"{"tableId":9355,"event":{"type":"clue","playerIndex":0,"receiverIndex":2,"orders":[8,9],"clue":{"type":"rank","rank":1}}}"#,
        )
        .unwrap();
        assert_no_message(&mut server);
        bot.process_message(
            "gameEvent",
            r#"{"tableId":9355,"event":{"type":"turn","turn":1,"currentPlayerIndex":1}}"#,
        )
        .unwrap();
        let action: ActionMessage =
            serde_json::from_value(receive(&mut server, "playerAction")).unwrap();
        assert_eq!(action.table_id, 9355);
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn current_game_state_loads_observers_without_sending_moves() {
        for mode in [
            json!({"type":"spectating"}),
            json!({"type":"shadowing","ourPlayerIndex":0}),
            json!({"type":"replay","ourPlayerIndex":0}),
            json!({"type":"soloReplay","gameId":123,"ourPlayerIndex":0}),
            json!({"type":"soloReplay"}),
            json!({"type":"sharedReplay","ourPlayerIndex":0,"sharedReplay":{"turn":0}}),
        ] {
            let (mut bot, mut server) = connection();
            bot.process_message("gameInit", &serde_json::to_string(&init(mode)).unwrap())
                .unwrap();
            assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
            bot.process_message("gameState", &json!({
                "tableId":42,"events":initial_events(),"notes":[],"connected":[false,false],"spectators":[]
            }).to_string()).unwrap();
            assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
            assert_eq!(bot.game_actions.len(), 10);
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn renamed_removal_and_boot_messages_clear_only_matching_state() {
        for (user_removed, table_removed, table_booted) in [
            ("userRemoved", "tableRemoved", "tableBooted"),
            ("userLeft", "tableGone", "tableBoot"),
        ] {
            let (mut bot, mut server) = connection();
            bot.process_message(
                "user",
                r#"{"userId":7,"username":"Alice","activity":{"type":"lobby"},"inactive":false}"#,
            )
            .unwrap();
            bot.process_message(
                "table",
                r#"{"tableId":42,"phase":"playing","playerNames":["test bot","Alice"]}"#,
            )
            .unwrap();
            bot.process_message(
                "gameInit",
                &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0})))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
            bot.game_actions.push(GameAction::Turn {
                turn: 1,
                current_player_index: Some(1),
            });
            bot.replay_segment = Some(1);

            for _ in 0..2 {
                bot.process_message(user_removed, r#"{"userId":7}"#)
                    .unwrap();
            }
            assert!(bot.user_states.is_empty());
            bot.process_message(table_removed, r#"{"tableId":42}"#)
                .unwrap();
            assert!(bot.table_states.is_empty());
            // Removing a lobby listing does not mean that we left the table.
            assert!(bot.game.is_some());
            bot.process_message(table_booted, r#"{"tableId":99}"#)
                .unwrap();
            assert!(bot.game.is_some());
            bot.process_message(table_booted, r#"{"tableId":42}"#)
                .unwrap();
            assert_eq!(bot.table_id, 0);
            assert!(bot.game.is_none());
            assert!(bot.game_actions.is_empty());
            assert!(bot.replay_segment.is_none());
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn draw_only_initial_history_starts_player_zero_and_waits_for_other_seats() {
        // The initial snapshot in bot.log has draws, but no turn event. The
        // server emits its first turn event only after player zero acts.
        let cards = [
            [(3, 1), (1, 1), (2, 5), (1, 1), (4, 3)],
            [(3, 2), (2, 2), (1, 2), (2, 1), (4, 4)],
            [(3, 1), (1, 2), (0, 1), (0, 2), (4, 1)],
        ];
        for own_player in 0..3 {
            let (mut bot, mut server) = connection();
            let mut game_init = init(json!({"type":"playing","ourPlayerIndex":own_player}));
            game_init.player_names = vec!["Alice".into(), "Bob".into(), "Carol".into()];
            bot.process_message("init", &serde_json::to_string(&game_init).unwrap())
                .unwrap();
            assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
            assert_no_message(&mut server);

            let mut events = Vec::new();
            for (player, hand) in cards.iter().enumerate() {
                for (position, &(suit, rank)) in hand.iter().enumerate() {
                    let mut event =
                        json!({"type":"draw","playerIndex":player,"order":5*player+position});
                    if player != own_player {
                        event["identity"] = json!({"suitIndex":suit,"rank":rank});
                    }
                    events.push(event);
                }
            }
            bot.process_message(
                "gameEventList",
                &json!({"tableId":42,"events":events}).to_string(),
            )
            .unwrap();
            // Readiness precedes the move, and only the opening player acts.
            assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
            if own_player == 0 {
                let action = receive(&mut server, "playerAction");
                assert_eq!(action["tableId"], 42);
                assert_eq!(action["action"]["type"], "clue");
            } else {
                assert_eq!(bot.game.as_ref().unwrap().current_player_index, Some(0));
            }
            bot.act().unwrap();
            assert_no_message(&mut server);
            assert_eq!(bot.game.as_ref().unwrap().status.turn, 0);
            assert!(
                bot.game
                    .as_ref()
                    .unwrap()
                    .hands
                    .iter()
                    .all(|hand| hand.len() == 5)
            );
        }
    }

    #[test]
    fn loads_game_history_and_sends_one_current_protocol_move_on_own_turn() {
        let (mut bot, mut server) = connection();
        bot.process_message("tableStarted", r#"{"tableId":42,"stage":"inProgress"}"#)
            .unwrap();
        assert_eq!(receive(&mut server, "gameInitLoad"), json!({"tableId":42}));
        bot.process_message(
            "init",
            &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
        let mut events = initial_events();
        events.push(json!({"type":"turn","turn":1,"currentPlayerIndex":1}));
        let history = json!({"tableId":42,"events":events}).to_string();
        // A repeated snapshot replaces, rather than duplicates, the state.
        for _ in 0..2 {
            bot.process_message("gameState", &history).unwrap();
            assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
            assert_eq!(bot.game_actions.len(), 11);
            assert_eq!(bot.game.as_ref().unwrap().hands[0].len(), 5);
            assert_no_message(&mut server);
        }
        bot.process_message(
            "gameEvent",
            r#"{"tableId":99,"event":{"type":"turn","turn":17,"currentPlayerIndex":0}}"#,
        )
        .unwrap();
        assert_eq!(bot.game.as_ref().unwrap().status.turn, 1);
        bot.process_message(
            "gameEvent",
            r#"{"tableId":42,"event":{"type":"turn","turn":2,"currentPlayerIndex":0}}"#,
        )
        .unwrap();
        let action = receive(&mut server, "playerAction");
        assert_eq!(action["tableId"], 42);
        assert_eq!(action["action"]["type"], "clue"); // Eight clues, and visible playable cards.
        assert_eq!(action["action"]["receiverIndex"], 1);
        assert!(serde_json::from_value::<ActionMessage>(action).is_ok());
        assert!(bot.game.as_mut().unwrap().act(42).is_none());
        bot.process_message(
            "gameEvent",
            r#"{"tableId":42,"event":{"type":"turn","turn":3}}"#,
        )
        .unwrap();
        assert_eq!(bot.game.as_ref().unwrap().current_player_index, None);
        bot.process_message("tableLeft", r#"{"tableId":99}"#)
            .unwrap();
        assert!(bot.game.is_some());
        bot.process_message("tableBoot", r#"{"tableId":42}"#)
            .unwrap();
        assert!(bot.game.is_none());
        assert!(bot.game_actions.is_empty());
    }

    #[test]
    fn moves_use_card_orders_absolute_seats_and_tagged_clues() {
        let game = dealt_game();
        let clue = |value| game.variant.clue_id(value).unwrap();
        for (action, expected) in [
            (Action::Play(CardId(4)), json!({"type":"play","order":4})),
            (
                Action::Discard(CardId(0)),
                json!({"type":"discard","order":0}),
            ),
            (
                Action::Clue {
                    target: Seat(1),
                    clue: clue(ClueValue::Rank(1)),
                },
                json!({"type":"clue","receiverIndex":1,"clue":{"type":"rank","rank":1}}),
            ),
            (
                Action::Clue {
                    target: Seat(1),
                    clue: clue(ClueValue::Color(2)),
                },
                json!({"type":"clue","receiverIndex":1,"clue":{"type":"color","color":2}}),
            ),
        ] {
            assert_eq!(
                serde_json::to_value(game.action_message(42, action)).unwrap(),
                json!({"tableId":42,"action":expected})
            );
        }
    }

    #[test]
    fn reconnect_replays_current_history_and_resumes_playing() {
        let (mut bot, mut server) = connection();
        let mut game_init = init(json!({"type":"playing","ourPlayerIndex":1}));
        game_init.player_names = vec!["Alice".into(), "test bot".into(), "Bob".into()];
        bot.process_message("init", &serde_json::to_string(&game_init).unwrap())
            .unwrap();
        assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
        // The reported reconnect payload, with only the table ID normalized.
        let history = include_str!("../../tests/fixtures/hanabi-live-reconnect.json");
        bot.process_message("gameState", history).unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
        let action: ActionMessage =
            serde_json::from_value(receive(&mut server, "playerAction")).unwrap();
        assert!(
            !matches!(action.action, PlayerAction::Clue { .. }),
            "no tokens remain"
        );
        let game = bot.game.as_ref().unwrap();
        assert_eq!(
            (
                game.status.turn,
                game.status.score,
                game.status.clues,
                game.status.num_strikes
            ),
            (34, 12, 0, 2)
        );
        assert_eq!(game.status.max_score, 25);
        assert_eq!(
            game.hands[1]
                .iter()
                .map(|slot| slot.index)
                .collect::<Vec<_>>(),
            vec![31, 23, 18, 8, 6]
        );
        bot.act().unwrap();
        assert_no_message(&mut server);
    }

    #[test]
    fn notes_record_knowledge_per_turn_and_a_reload_resends_only_changed_ones() {
        let (mut bot, mut server) = connection();
        bot.notes = true;
        bot.process_message(
            "init",
            &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0}))).unwrap(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));
        // We clued Alice's chop 1; then Alice clues our oldest and newest cards red.
        let mut events = initial_events();
        events.push(json!({"type":"clue","playerIndex":0,"receiverIndex":1,
            "orders":[5],"clue":{"type":"rank","rank":1}}));
        events.push(json!({"type":"turn","turn":1,"currentPlayerIndex":1}));
        bot.process_message(
            "gameState",
            &json!({"tableId":42,"events":events}).to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
        let note = receive(&mut server, "note");
        assert_eq!(
            note,
            json!({"tableId":42,"order":5,"text":"t1: [r1,y1,g1,b1,p1]"}),
            "what Alice knows about her card"
        );
        assert_no_message(&mut server);

        let red = json!({"type":"clue","playerIndex":1,"receiverIndex":0,
            "orders":[0,4],"clue":{"type":"color","color":0}});
        let turn = json!({"type":"turn","turn":2,"currentPlayerIndex":0});
        bot.process_message(
            "gameEvent",
            &json!({"tableId":42,"events":[red, turn]}).to_string(),
        )
        .unwrap();
        let mut sent = BTreeMap::new();
        for _ in 0..2 {
            let note = receive(&mut server, "note");
            let text = note["text"].as_str().unwrap().to_owned();
            assert!(text.starts_with("t2: [r"), "{text}");
            sent.insert(note["order"].as_u64().unwrap(), text);
        }
        assert_eq!(sent.keys().copied().collect::<Vec<_>>(), vec![0, 4]);
        receive(&mut server, "playerAction");

        // A reload replays the history: the server still has these notes but one.
        events.push(red);
        events.push(turn);
        let mut stored = vec![String::new(); 50];
        stored[5] = "t1: [r1,y1,g1,b1,p1]".into();
        stored[4] = sent[&4].clone();
        bot.process_message(
            "gameState",
            &json!({"tableId":42,"events":events,
                "notes":[{"username":"test bot","notes":stored,"spectator":false}]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
        assert_eq!(
            receive(&mut server, "note"),
            json!({"tableId":42,"order":0,"text":sent[&0]})
        );
        receive(&mut server, "playerAction");
    }

    #[test]
    fn notes_can_be_turned_off() {
        assert!(notes_enabled(None));
        assert!(notes_enabled(Some("1")));
        assert!(!notes_enabled(Some("0")));
        assert!(!notes_enabled(Some(" Off ")));
    }

    #[test]
    fn current_and_legacy_clues_load_from_history_and_live_events() {
        for legacy in [false, true] {
            let (mut bot, mut server) = connection();
            bot.process_message(
                "gameInit",
                &serde_json::to_string(&init(json!({"type":"playing","ourPlayerIndex":0})))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(receive(&mut server, "gameStateLoad"), json!({"tableId":42}));

            let rank_field = if legacy { "value" } else { "rank" };
            let color_field = if legacy { "value" } else { "color" };
            let rank_clue = json!({"type":"clue","playerIndex":0,"receiverIndex":1,
                "orders":[5],"clue":{"type":"rank",rank_field:1}});
            let color_clue = json!({"type":"clue","playerIndex":0,"receiverIndex":1,
                "orders":[5,6,7,8,9],"clue":{"type":"color",color_field:0}});
            let mut events = initial_events();
            events.push(rank_clue.clone());
            events.push(color_clue.clone());
            events.push(json!({"type":"turn","turn":3,"currentPlayerIndex":1}));
            bot.process_message(
                "gameState",
                &json!({"tableId":42,"events":events}).to_string(),
            )
            .unwrap();
            assert_eq!(receive(&mut server, "gameLoaded"), json!({"tableId":42}));
            assert_eq!(bot.game.as_ref().unwrap().status.clues, 6);

            for event in [rank_clue, color_clue] {
                bot.process_message(
                    "gameEvent",
                    &json!({"tableId":42,"event":event}).to_string(),
                )
                .unwrap();
            }
            assert_eq!(bot.game.as_ref().unwrap().status.clues, 4);
            // Both formats produce the current wire format when serialized.
            for (history_index, live_index, clue) in [
                (10, 13, json!({"type":"rank","rank":1})),
                (11, 14, json!({"type":"color","color":0})),
            ] {
                for index in [history_index, live_index] {
                    assert_eq!(
                        serde_json::to_value(&bot.game_actions[index]).unwrap()["clue"],
                        clue
                    );
                }
            }
            assert_no_message(&mut server);
        }
    }

    #[test]
    fn current_and_legacy_events_update_the_same_game_state() {
        for (receiver_field, failed_event, rank_field) in [
            ("receiverIndex", "misplay", "rank"),
            ("target", "discard", "value"),
        ] {
            let mut game = dealt_game();
            let clue = json!({"type":"clue","playerIndex":0,receiver_field:1,"orders":[5],"clue":{"type":"rank",rank_field:1}});
            game_event(&mut game, clue);
            game_event(
                &mut game,
                json!({"type":failed_event,"failed":true,"playerIndex":1,"order":9,"identity":{"suitIndex":0,"rank":5}}),
            );
            assert_eq!(
                (
                    game.status.clues,
                    game.status.num_strikes,
                    game.status.max_score
                ),
                (7, 1, 24)
            );
            game_event(
                &mut game,
                json!({"type":"discard","playerIndex":1,"order":8,"identity":{"suitIndex":0,"rank":4}}),
            );
            assert_eq!((game.status.clues, game.status.num_strikes), (8, 1));
        }
    }

    #[test]
    fn events_maintain_clues_scores_strikes_and_achievable_score() {
        let mut game = dealt_game();
        game_event(
            &mut game,
            json!({"type":"clue","playerIndex":0,"target":1,"orders":[5],"clue":{"type":"rank","value":1}}),
        );
        assert_eq!(game.status.clues, 7);
        game_event(
            &mut game,
            json!({"type":"play","playerIndex":1,"order":5,"identity":{"suitIndex":0,"rank":1}}),
        );
        assert_eq!((game.status.score, game.status.clues), (1, 7));
        game_event(
            &mut game,
            json!({"type":"discard","playerIndex":1,"order":9,"identity":{"suitIndex":0,"rank":5},"failed":false}),
        );
        assert_eq!((game.status.clues, game.status.max_score), (8, 24));
        game_event(
            &mut game,
            json!({"type":"discard","playerIndex":1,"order":8,"identity":{"suitIndex":0,"rank":4},"failed":true}),
        );
        assert_eq!(
            (
                game.status.num_strikes,
                game.status.clues,
                game.status.max_score
            ),
            (1, 8, 24)
        );
        game_event(
            &mut game,
            json!({"type":"draw","playerIndex":1,"order":10,"identity":{"suitIndex":0,"rank":4}}),
        );
        game_event(
            &mut game,
            json!({"type":"discard","playerIndex":1,"order":10,"identity":{"suitIndex":0,"rank":4},"failed":false}),
        );
        assert_eq!((game.status.clues, game.status.max_score), (8, 23));
        game.reset();
        assert_eq!(
            (
                game.status.score,
                game.status.num_strikes,
                game.status.max_score,
                game.status.clues
            ),
            (0, 0, 25, 8)
        );
        assert_eq!(game.state.discarded, [0; raikan::domain::MAX_IDENTITIES]);
    }

    #[test]
    fn completing_a_stack_restores_a_clue() {
        let mut game = dealt_game();
        game_event(
            &mut game,
            json!({"type":"clue","playerIndex":0,"target":1,"orders":[9],"clue":{"type":"rank","value":5}}),
        );
        for rank in 1..=5 {
            game_event(
                &mut game,
                json!({"type":"play","playerIndex":1,"order":rank+4,"identity":{"suitIndex":0,"rank":rank}}),
            );
        }
        assert_eq!((game.status.score, game.status.clues), (5, 8));
    }

    #[test]
    fn spectators_replays_and_finished_games_do_not_act() {
        for mode in [
            json!({"type":"spectating"}),
            json!({"type":"shadowing","ourPlayerIndex":1}),
            json!({"type":"replay","ourPlayerIndex":0}),
            json!({"type":"soloReplay","gameId":123,"ourPlayerIndex":0}),
            json!({"type":"soloReplay"}),
            json!({"type":"sharedReplay","ourPlayerIndex":0,"sharedReplay":{"turn":0}}),
        ] {
            let mut game = HanabGame::from_message(&init(mode)).unwrap();
            game.current_player_index = Some(game.own_player);
            assert!(game.act(42).is_none());
        }
        let mut game = dealt_game();
        game_event(
            &mut game,
            json!({"type":"gameOver","endCondition":"normal"}),
        );
        game_event(
            &mut game,
            json!({"type":"cardIdentity","playerIndex":0,"order":0,"identity":{"suitIndex":1,"rank":1}}),
        );
        game_event(
            &mut game,
            json!({"type":"playerTimes","playerTimesMs":[100,100],"durationMs":200}),
        );
        game.current_player_index = Some(0);
        assert!(game.act(42).is_none());
        game.reset();
        game.current_player_index = Some(0);
        assert!(game.act(42).is_none());
    }

    #[test]
    fn replay_cursor_uses_nested_actions_and_ignores_other_tables() {
        let (mut bot, _server) = connection();
        bot.table_id = 42;
        bot.process_message(
            "replayAction",
            r#"{"tableId":42,"action":{"type":"turn","turn":7}}"#,
        )
        .unwrap();
        bot.process_message(
            "replayAction",
            r#"{"tableId":99,"action":{"type":"turn","turn":9}}"#,
        )
        .unwrap();
        bot.process_message(
            "replayAction",
            r#"{"tableId":42,"action":{"type":"arrow","order":0}}"#,
        )
        .unwrap();
        assert_eq!(bot.replay_segment, Some(7));
    }
}
