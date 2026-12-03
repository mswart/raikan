//! Replay import and export in hanab.live formats (JSON, `/export/ID` JSON and
//! `replay-json` URL), and references to games stored on hanab.live. hanab.live names a
//! variant by its recipe in both, such as `r-y-g-b-p-ra`.

use super::{Action, EndReason, World};
use crate::domain::{CardId, Seat};
use crate::variants::{ClueValue, Variant};
use serde::{Deserialize, Serialize};

const BASE62: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const URL_PREFIX: &str = "https://hanab.live/replay-json/";

/// One action of a replay as hanab.live stores it (absolute seats, card orders).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayAction {
    Action(Action),
    GameOver { seat: Seat, reason: EndReason },
}

/// A complete game record: variant, seats, deck and actions.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    /// What [`Variant::by_name`] reads: the variant's name, or its recipe when the vendored
    /// catalogue does not know it (see [`Variant::reference`]).
    pub variant: String,
    pub players: Vec<String>,
    pub deck: World,
    pub actions: Vec<ReplayAction>,
}

#[derive(Debug)]
pub enum ReplayError {
    Json(serde_json::Error),
    Variant(crate::variants::VariantError),
    Format(String),
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(err) => write!(f, "invalid replay JSON: {err}"),
            Self::Variant(err) => write!(f, "{err}"),
            Self::Format(msg) => write!(f, "invalid replay: {msg}"),
        }
    }
}

impl std::error::Error for ReplayError {}

#[derive(Serialize, Deserialize)]
struct JsonCard {
    #[serde(rename = "suitIndex")]
    suit_index: u8,
    rank: u8,
}

#[derive(Serialize, Deserialize)]
struct JsonAction {
    #[serde(rename = "type")]
    kind: u8,
    target: u8,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    value: Option<u8>,
}

#[derive(Serialize)]
struct JsonOptions {
    #[serde(rename = "variantRecipe")]
    variant_recipe: String,
}

#[derive(Serialize)]
struct JsonGame {
    #[serde(rename = "playerNames")]
    players: Vec<String>,
    deck: Vec<JsonCard>,
    actions: Vec<JsonAction>,
    options: JsonOptions,
}

/// A game as read: the format written by [`Replay::to_json`] or hanab.live's `/export/ID`
/// (`playerNames`, `options.variantRecipe`, actions as `{"type": "clue", ...}`). Older files
/// name the variant by `options.variant` or, for No Variant, `options.variantId` 0.
#[derive(Deserialize)]
struct JsonGameIn {
    #[serde(alias = "playerNames")]
    players: Vec<String>,
    deck: Vec<JsonCard>,
    actions: Vec<JsonActionIn>,
    #[serde(default)]
    options: JsonOptionsIn,
}

#[derive(Deserialize, Default)]
struct JsonOptionsIn {
    variant: Option<String>,
    #[serde(rename = "variantRecipe")]
    variant_recipe: Option<String>,
    #[serde(rename = "variantId")]
    variant_id: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonActionIn {
    Compact(JsonAction),
    Named(NamedAction),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum NamedAction {
    Play {
        order: u8,
    },
    Discard {
        order: u8,
    },
    Clue {
        #[serde(rename = "receiverIndex")]
        receiver: u8,
        clue: NamedClue,
    },
    #[serde(rename_all = "camelCase")]
    GameOver {
        end_condition: String,
        #[serde(default)]
        player_index: Option<u8>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum NamedClue {
    Color { color: u8 },
    Rank { rank: u8 },
}

impl JsonActionIn {
    /// `(type, target, value)` as in the compact format.
    fn parts(&self) -> (u8, u8, Option<u8>) {
        match *self {
            Self::Compact(JsonAction {
                kind,
                target,
                value,
            }) => (kind, target, value),
            Self::Named(NamedAction::Play { order }) => (0, order, None),
            Self::Named(NamedAction::Discard { order }) => (1, order, None),
            Self::Named(NamedAction::Clue { receiver, ref clue }) => match *clue {
                NamedClue::Color { color } => (2, receiver, Some(color)),
                NamedClue::Rank { rank } => (3, receiver, Some(rank)),
            },
            Self::Named(NamedAction::GameOver {
                ref end_condition,
                player_index,
            }) => {
                let reason = match end_condition.as_str() {
                    "normal" => 1,
                    "strikeout" => 2,
                    _ => 3,
                };
                (4, player_index.unwrap_or(0), Some(reason))
            }
        }
    }
}

/// A game stored on hanab.live, from its id or one of its replay URLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameReference {
    pub id: u64,
    /// The turn of the URL fragment (`…/replay/ID#T`), if any.
    pub turn: Option<usize>,
}

impl GameReference {
    /// Parse `2073109`, `https://hanab.live/replay/2073109`,
    /// `https://hanab.live/shared-replay/2073109#71` or `https://hanab.live/export/2073109`;
    /// `None` for anything else (a file name, a `replay-json` URL).
    pub fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim();
        let (path, fragment) = match spec.split_once('#') {
            Some((path, fragment)) => (path, Some(fragment)),
            None => (spec, None),
        };
        let id = if path.bytes().all(|b| b.is_ascii_digit()) {
            path
        } else {
            let rest = path
                .strip_prefix("https://")
                .or_else(|| path.strip_prefix("http://"))?;
            let rest = rest.strip_prefix("www.").unwrap_or(rest);
            let (kind, id) = rest.strip_prefix("hanab.live/")?.split_once('/')?;
            if !matches!(kind, "replay" | "shared-replay" | "export") {
                return None;
            }
            id.trim_end_matches('/')
        };
        let id = id.parse().ok()?;
        let turn = match fragment {
            None | Some("") => None,
            Some(turn) => Some(turn.parse().ok()?),
        };
        Some(Self { id, turn })
    }

    /// The URL of the game's JSON export (readable by [`Replay::from_json`]).
    pub fn export_url(&self) -> String {
        format!("https://hanab.live/export/{}", self.id)
    }
}

const PLAYER_NAMES: [&str; 6] = ["Alice", "Bob", "Cathy", "Donald", "Emily", "Frank"];

/// Characters of a replay URL action's target (card order or seat, plus one).
const URL_TARGET_LENGTH: usize = 2;

impl Replay {
    pub fn new(variant: &Variant, num_seats: u8, deck: World) -> Self {
        Self {
            variant: variant.reference(),
            players: PLAYER_NAMES[..num_seats as usize]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            deck,
            actions: Vec::new(),
        }
    }

    pub fn num_seats(&self) -> u8 {
        self.players.len() as u8
    }

    /// The game actions (without the game-over marker).
    pub fn game_actions(&self) -> impl Iterator<Item = Action> + '_ {
        self.actions.iter().filter_map(|a| match a {
            ReplayAction::Action(action) => Some(*action),
            ReplayAction::GameOver { .. } => None,
        })
    }

    fn encode_action(&self, variant: &Variant, action: &ReplayAction) -> JsonAction {
        match *action {
            ReplayAction::Action(Action::Play(card)) => JsonAction {
                kind: 0,
                target: card.0,
                value: None,
            },
            ReplayAction::Action(Action::Discard(card)) => JsonAction {
                kind: 1,
                target: card.0,
                value: None,
            },
            ReplayAction::Action(Action::Clue { target, clue }) => match variant.clue_value(clue) {
                ClueValue::Color(c) => JsonAction {
                    kind: 2,
                    target: target.0,
                    value: Some(c),
                },
                ClueValue::Rank(r) => JsonAction {
                    kind: 3,
                    target: target.0,
                    value: Some(r),
                },
            },
            ReplayAction::GameOver { seat, reason } => JsonAction {
                kind: 4,
                target: seat.0,
                value: Some(match reason {
                    EndReason::Normal => 1,
                    EndReason::Strikeout => 2,
                    EndReason::Illegal => 3,
                }),
            },
        }
    }

    fn decode_action(
        variant: &Variant,
        kind: u8,
        target: u8,
        value: Option<u8>,
    ) -> Result<ReplayAction, ReplayError> {
        let clue = |value: ClueValue| {
            variant
                .clue_id(value)
                .ok_or_else(|| ReplayError::Format(format!("clue {value:?} does not exist")))
        };
        let value_or = || value.ok_or_else(|| ReplayError::Format("clue without value".into()));
        Ok(match kind {
            0 => ReplayAction::Action(Action::Play(CardId(target))),
            1 => ReplayAction::Action(Action::Discard(CardId(target))),
            2 => ReplayAction::Action(Action::Clue {
                target: Seat(target),
                clue: clue(ClueValue::Color(value_or()?))?,
            }),
            3 => ReplayAction::Action(Action::Clue {
                target: Seat(target),
                clue: clue(ClueValue::Rank(value_or()?))?,
            }),
            4 => ReplayAction::GameOver {
                seat: Seat(target),
                reason: match value {
                    Some(2) => EndReason::Strikeout,
                    Some(1) | None => EndReason::Normal,
                    Some(_) => EndReason::Illegal,
                },
            },
            other => return Err(ReplayError::Format(format!("unknown action type {other}"))),
        })
    }

    pub fn to_json(&self) -> String {
        let variant = Variant::by_name(&self.variant).expect("replay variant must be supported");
        let game = JsonGame {
            players: self.players.clone(),
            deck: self
                .deck
                .as_slice()
                .iter()
                .map(|&i| JsonCard {
                    suit_index: variant.suit_of(i) as u8,
                    rank: variant.rank_of(i),
                })
                .collect(),
            actions: self
                .actions
                .iter()
                .map(|a| self.encode_action(&variant, a))
                .collect(),
            options: JsonOptions {
                variant_recipe: variant.recipe.clone(),
            },
        };
        serde_json::to_string(&game).expect("replay serialises")
    }

    pub fn from_json(json: &str) -> Result<Self, ReplayError> {
        let game: JsonGameIn = serde_json::from_str(json).map_err(ReplayError::Json)?;
        let options = &game.options;
        let variant = match (
            &options.variant_recipe,
            &options.variant,
            options.variant_id,
        ) {
            (Some(recipe), _, _) => Variant::by_recipe(recipe),
            (None, Some(name), _) => Variant::by_name(name),
            (None, None, None | Some(0)) => Ok(Variant::no_variant()),
            (None, None, Some(id)) => {
                return Err(ReplayError::Format(format!(
                    "variant id {id}: hanab.live now names variants by recipe"
                )));
            }
        }
        .map_err(ReplayError::Variant)?;
        let mut deck = Vec::with_capacity(game.deck.len());
        for card in &game.deck {
            if card.suit_index as usize >= variant.num_suits()
                || !variant.ranks().any(|r| r == card.rank)
            {
                return Err(ReplayError::Format(format!(
                    "card {}/{} out of range",
                    card.suit_index, card.rank
                )));
            }
            deck.push(variant.identity(card.suit_index as usize, card.rank));
        }
        let actions = game
            .actions
            .iter()
            .map(|a| {
                let (kind, target, value) = a.parts();
                Self::decode_action(&variant, kind, target, value)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            variant: variant.reference(),
            players: game.players,
            deck: World::new(&deck),
            actions,
        })
    }

    /// The `https://hanab.live/replay-json/…` URL of this replay:
    /// `<seats><deck>,<actions>,<recipe>,<seed>` with an empty seed.
    pub fn to_url(&self) -> String {
        let variant = Variant::by_name(&self.variant).expect("replay variant must be supported");
        let mut url = String::with_capacity(
            URL_PREFIX.len() + 24 + self.deck.len() + 3 * self.actions.len() + variant.recipe.len(),
        );
        url.push_str(URL_PREFIX);
        url.push_str(&self.num_seats().to_string());
        url.push('1');
        // the rank range: 1..=stack size, or 1..=7 with START cards (rank 7)
        let max_rank = if variant.has_start() {
            crate::variants::START_RANK
        } else {
            variant.num_ranks
        };
        url.push(char::from_digit(max_rank as u32, 10).unwrap());
        let ranks = max_rank as usize;
        for &identity in self.deck.as_slice() {
            let index = variant.suit_of(identity) * ranks + variant.rank_of(identity) as usize - 1;
            url.push(BASE62[index] as char);
        }
        url.push(',');
        url.push_str("05");
        for action in &self.actions {
            let json = self.encode_action(&variant, action);
            let value = if json.kind == 4 {
                json.value.map(|v| v - 1) // hanab.live's end conditions start at `normal`
            } else {
                json.value
            };
            let v = value.map_or(0, |v| v as usize + 1);
            url.push(BASE62[v * 6 + json.kind as usize] as char);
            // the target, plus one (0 is "none"), in two base-62 digits
            let target = json.target as usize + 1;
            url.push(BASE62[target / BASE62.len()] as char);
            url.push(BASE62[target % BASE62.len()] as char);
        }
        url.push(',');
        url.push_str(&variant.recipe);
        url.push(',');
        url
    }

    /// Parse the data part of a replay URL (also accepts the full URL): hanab.live's
    /// `deck,actions,recipe,seed[,options]`, or the older `deck,actions[,variant id]` (No
    /// Variant only: other variant ids are no longer published). Hyphens that wrap the deck and
    /// the actions are ignored.
    pub fn from_url(url: &str) -> Result<Self, ReplayError> {
        let data = url.strip_prefix(URL_PREFIX).unwrap_or(url);
        let parts: Vec<&str> = data.split(',').collect();
        if parts.len() < 2 {
            return Err(ReplayError::Format(
                "expected deck,actions,recipe,seed".into(),
            ));
        }
        let (deck, actions) = (parts[0].replace('-', ""), parts[1].replace('-', ""));
        if parts.len() >= 4 {
            let variant = Variant::by_recipe(parts[2]).map_err(ReplayError::Variant)?;
            return Self::from_parts(&deck, &actions, &variant, URL_TARGET_LENGTH);
        }
        match parts.get(2).copied() {
            None | Some("0") => Self::from_parts(&deck, &actions, &Variant::no_variant(), 1),
            Some(id) => Err(ReplayError::Format(format!(
                "replay URL names variant id {id}: hanab.live now names variants by recipe"
            ))),
        }
    }

    /// Build a replay from the deck and action parts of a replay URL, whose action targets
    /// have `target_length` characters.
    fn from_parts(
        deck: &str,
        actions: &str,
        variant: &Variant,
        target_length: usize,
    ) -> Result<Self, ReplayError> {
        let decode = |c: u8| {
            BASE62.iter().position(|&b| b == c).ok_or_else(|| {
                ReplayError::Format(format!("invalid base62 character {:?}", c as char))
            })
        };
        let deck = deck.as_bytes();
        if deck.len() < 3 {
            return Err(ReplayError::Format("deck too short".into()));
        }
        let num_seats = (deck[0] as char)
            .to_digit(10)
            .ok_or_else(|| ReplayError::Format("player count must be a digit".into()))?
            as usize;
        let min_rank = (deck[1] as char).to_digit(10).unwrap_or(1) as usize;
        let max_rank = (deck[2] as char).to_digit(10).unwrap_or(5) as usize;
        let ranks = max_rank - min_rank + 1;
        let mut cards = Vec::with_capacity(deck.len() - 3);
        for &c in &deck[3..] {
            let index = decode(c)?;
            let (suit, rank) = (index / ranks, (index % ranks + min_rank) as u8);
            if suit >= variant.num_suits() || !variant.ranks().any(|r| r == rank) {
                return Err(ReplayError::Format(format!(
                    "card index {index} out of range"
                )));
            }
            cards.push(variant.identity(suit, rank));
        }
        let actions = actions.as_bytes();
        let width = 1 + target_length;
        if actions.len() < 2 || (actions.len() - 2) % width != 0 {
            return Err(ReplayError::Format("malformed action list".into()));
        }
        let min_type = (actions[0] as char).to_digit(10).unwrap_or(0) as usize;
        let max_type = (actions[1] as char).to_digit(10).unwrap_or(5) as usize;
        let types = max_type - min_type + 1;
        let mut decoded = Vec::new();
        for chunk in actions[2..].chunks(width) {
            let code = decode(chunk[0])?;
            let kind = (code % types + min_type) as u8;
            let mut value = (code / types).checked_sub(1).map(|v| v as u8);
            if kind == 4 && target_length > 1 {
                // hanab.live's end conditions start at `normal`, the older ones at `inProgress`
                value = value.map(|v| v + 1);
            }
            let target = if target_length == 1 {
                decode(chunk[1])?
            } else {
                // stored plus one: 0 is a game over without a player
                let mut target = 0;
                for &c in &chunk[1..] {
                    target = target * BASE62.len() + decode(c)?;
                }
                target.saturating_sub(1)
            };
            let target = u8::try_from(target)
                .map_err(|_| ReplayError::Format(format!("action target {target} out of range")))?;
            decoded.push(Self::decode_action(variant, kind, target, value)?);
        }
        Ok(Self {
            variant: variant.reference(),
            players: PLAYER_NAMES[..num_seats.min(6)]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            deck: World::new(&cards),
            actions: decoded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{deal, shuffled_world, step};

    fn sample() -> Replay {
        let variant = Variant::no_variant();
        let world = shuffled_world(&variant, 7);
        let (mut state, _) = deal(&variant, 3, &world);
        let mut replay = Replay::new(&variant, 3, world);
        for _ in 0..3 {
            let target = state.current.after(1, 3);
            let clue = variant
                .clue_ids()
                .find(|&c| {
                    !crate::engine::touched_cards(&variant, &state, &world, target, c).is_empty()
                })
                .unwrap();
            let action = Action::Clue { target, clue };
            step(&variant, &mut state, &world, action);
            replay.actions.push(ReplayAction::Action(action));
        }
        let action = Action::Play(state.hand(state.current)[0]);
        step(&variant, &mut state, &world, action);
        replay.actions.push(ReplayAction::Action(action));
        replay.actions.push(ReplayAction::GameOver {
            seat: Seat(1),
            reason: EndReason::Illegal,
        });
        replay
    }

    #[test]
    fn json_round_trip() {
        let replay = sample();
        let json = replay.to_json();
        assert!(json.contains("\"variantRecipe\":\"r-y-g-b-p\""));
        assert_eq!(Replay::from_json(&json).unwrap(), replay);
    }

    #[test]
    fn export_format() {
        let json = r#"{"playerNames":["a","b"],
            "deck":[{"suitIndex":0,"rank":1},{"suitIndex":1,"rank":5}],
            "actions":[{"type":"clue","receiverIndex":1,"clue":{"type":"color","color":1}},
                       {"type":"clue","receiverIndex":0,"clue":{"type":"rank","rank":1}},
                       {"type":"play","order":0},{"type":"discard","order":1}],
            "options":{"variantRecipe":"r-y-g-b-ra"},"notes":[[],[]],"seed":"p2v0s1"}"#;
        let replay = Replay::from_json(json).unwrap();
        assert_eq!(replay.variant, "Rainbow");
        assert_eq!(replay.players, ["a", "b"]);
        let variant = Variant::by_recipe("r-y-g-b-ra").unwrap();
        assert_eq!(variant.name, "Rainbow");
        assert_eq!(
            replay.actions,
            [
                ReplayAction::Action(Action::Clue {
                    target: Seat(1),
                    clue: variant.clue_id(ClueValue::Color(1)).unwrap()
                }),
                ReplayAction::Action(Action::Clue {
                    target: Seat(0),
                    clue: variant.clue_id(ClueValue::Rank(1)).unwrap()
                }),
                ReplayAction::Action(Action::Play(CardId(0))),
                ReplayAction::Action(Action::Discard(CardId(1))),
            ]
        );
        assert_eq!(Replay::from_json(&replay.to_json()).unwrap(), replay);
    }

    #[test]
    fn game_references() {
        let r = |id, turn| Some(GameReference { id, turn });
        assert_eq!(GameReference::parse("2073109"), r(2073109, None));
        assert_eq!(
            GameReference::parse("https://hanab.live/shared-replay/2073109#71"),
            r(2073109, Some(71))
        );
        assert_eq!(
            GameReference::parse("https://hanab.live/replay/2073109/"),
            r(2073109, None)
        );
        assert_eq!(
            GameReference::parse("http://hanab.live/export/5#"),
            r(5, None)
        );
        assert_eq!(GameReference::parse("game.json"), None);
        assert_eq!(GameReference::parse(""), None);
        assert_eq!(GameReference::parse("https://hanab.live/replay/x"), None);
        assert_eq!(GameReference::parse("https://hanab.live/replay/5#x"), None);
        assert_eq!(GameReference::parse("https://example.org/replay/5"), None);
        assert_eq!(GameReference::parse(&sample().to_url()), None);
        assert_eq!(
            r(7, None).unwrap().export_url(),
            "https://hanab.live/export/7"
        );
    }

    #[test]
    fn url_round_trip() {
        let replay = sample();
        let url = replay.to_url();
        assert!(url.starts_with("https://hanab.live/replay-json/315"));
        assert!(url.ends_with(",r-y-g-b-p,"));
        let mut parsed = Replay::from_url(&url).unwrap();
        parsed.players = replay.players.clone();
        assert_eq!(parsed, replay);
    }

    #[test]
    fn url_format_of_hanab_live() {
        // hanab.live's shrink() of a 2-player game: clue Bob blue, Alice plays order 0, then
        // the game ends normally; wrapping hyphens are ignored
        let replay =
            Replay::from_url("https://hanab.live/replay-json/215ak-ufp,050ac-aabkac,r-y-g-b-ra,")
                .unwrap();
        assert_eq!(replay.variant, "Rainbow");
        assert_eq!(replay.players, ["Alice", "Bob"]);
        let variant = Variant::by_name("Rainbow").unwrap();
        assert_eq!(
            replay.actions,
            [
                ReplayAction::Action(Action::Clue {
                    target: Seat(1),
                    clue: variant.clue_id(ClueValue::Color(3)).unwrap()
                }),
                ReplayAction::Action(Action::Play(CardId(0))),
                ReplayAction::GameOver {
                    seat: Seat(1),
                    reason: EndReason::Normal
                },
            ]
        );
        // the older form, with two-character actions and a variant id
        let legacy = Replay::from_url("215akufp,05ub0ab1,0").unwrap();
        assert_eq!(legacy.actions.len(), 3);
        assert!(Replay::from_url("215akufp,05ub0ab1,3").is_err());
    }
}
