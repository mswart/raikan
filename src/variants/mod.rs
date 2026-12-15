//! Variant-driven game rules: identities, copies, clues, touch and stacks.
//!
//! A [`Variant`] is built from the rules hanab.live sends for a game, or from a recipe with
//! the vendored hanab.live catalogue, and precomputes every table the other layers need.
//! Suit, clue colour and identity are separate concepts: the only place a touch rule lives
//! is [`Variant::touch`]. Code above this layer asks capability
//! queries and never keys on variant names.

pub mod catalogue;
pub mod recipe;

use crate::domain::{ClueId, Identity, IdentitySet, MAX_CARDS, MAX_IDENTITIES, MAX_SUITS};
use catalogue::{SuitJson, VariantJson, catalogue};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

pub use catalogue::{CATALOGUE_REVISION, VariantRules};

/// The hanab.live wire value of a clue: a clue-colour index or a rank value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ClueValue {
    Color(u8),
    Rank(u8),
}

/// A mechanic that the engine does not implement yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VariantError {
    UnknownVariant(String),
    UnknownSuit(String),
    InvalidRecipe {
        recipe: String,
        problem: String,
    },
    Unsupported {
        variant: String,
        feature: &'static str,
    },
}

impl std::fmt::Display for VariantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownVariant(name) => write!(f, "unknown variant {name:?}"),
            Self::UnknownSuit(name) => write!(f, "unknown suit {name:?}"),
            Self::InvalidRecipe { recipe, problem } => {
                write!(f, "invalid variant recipe {recipe:?}: {problem}")
            }
            Self::Unsupported { variant, feature } => {
                write!(f, "variant {variant:?} needs unsupported feature {feature}")
            }
        }
    }
}

impl std::error::Error for VariantError {}

/// Gameplay properties of one suit in a variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuitInfo {
    pub name: String,
    /// Single lower-case letter(s) used in text formats (`r`, `y`, `m` for rainbow, …).
    pub abbreviation: String,
    pub clue_colors: Vec<String>,
    pub one_of_each: bool,
    pub all_clue_colors: bool,
    pub no_clue_colors: bool,
    pub all_clue_ranks: bool,
    pub no_clue_ranks: bool,
    pub prism: bool,
    /// Played from the highest rank down (outside Up or Down).
    pub reversed: bool,
    /// Orange: a play command discards the card and a discard command plays it.
    pub inverted: bool,
}

/// Rank number of the Up or Down START card (as hanab.live numbers it).
pub const START_RANK: u8 = 7;

/// Direction of a play stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    #[default]
    Up,
    Down,
    /// Up or Down before a 1, 2, 4 or 5 decides it.
    Undecided,
}

/// State of one play stack. Which ranks it still needs is the variant's business
/// ([`Variant::playable`]); nothing outside this module assumes "rank + 1".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Stack {
    /// Cards played on the stack.
    pub played: u8,
    /// Rank of the last card played (0 = empty).
    pub top: u8,
    /// Rank of the first card played (0 = empty).
    pub start: u8,
    pub direction: Direction,
}

/// How the stacks of a suit are built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackKind {
    /// 1 up to the top rank.
    Up,
    /// The top rank down to 1 (reversed suits).
    Down,
    /// Up or Down: 1 or START up, or 5 or START down.
    UpOrDown,
    /// Sudoku: any rank not started by another suit, then upwards wrapping round.
    Sudoku,
}

/// All play stacks, indexed by suit.
pub type Stacks = [Stack; MAX_SUITS];

/// Per-identity counters (e.g. discarded copies).
pub type IdentityCounts = [u8; MAX_IDENTITIES];

/// Clue-token parameters in half-token units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenRules {
    pub max: u8,
    pub start: u8,
    pub clue_cost: u8,
    pub discard_gain: u8,
    pub stack_complete_gain: u8,
}

#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    /// hanab.live's name for the variant's suits and modifiers, such as `r-y-g-b-p-ra_1pi`.
    pub recipe: String,
    pub suits: Vec<SuitInfo>,
    /// Ranks per suit (5 normally, 4 with a reduced stack size), START excluded.
    pub num_ranks: u8,
    /// Identities per suit: `num_ranks`, plus the START card in Up or Down.
    stride: u8,
    pub stack_kinds: Vec<StackKind>,
    /// Clues must alternate between colour and rank.
    pub alternating_clues: bool,
    /// Colour (`.0`) or rank (`.1`) clues touch nothing and may be given anyway.
    pub empty_clues: (bool, bool),
    pub clue_colors: Vec<String>,
    pub clue_ranks: Vec<u8>,
    clues: Vec<ClueValue>,
    touch: Vec<IdentitySet>,
    copies: IdentityCounts,
    num_cards: u8,
    pub tokens: TokenRules,
    /// Variant-wide rule modifiers in effect (e.g. `special-rank`, `clue-starved`).
    pub modifiers: Vec<&'static str>,
}

impl Variant {
    /// The standard five-suit game.
    pub fn no_variant() -> Variant {
        Self::by_name("No Variant").expect("No Variant is always supported")
    }

    /// The variant hanab.live calls `name`. Names from before hanab.live left "(5 Suits)" out
    /// of them, such as `Rainbow (5 Suits)`, and recipes are accepted too.
    pub fn by_name(name: &str) -> Result<Variant, VariantError> {
        let catalogue = catalogue();
        let entry = catalogue.by_name(name).or_else(|| {
            name.strip_suffix(" (5 Suits)")
                .and_then(|short| catalogue.by_name(short))
        });
        match entry {
            Some(entry) => Self::from_recipe(&entry.recipe, &entry.name),
            None if recipe::looks_like_recipe(name) => Self::by_recipe(name),
            None => Err(VariantError::UnknownVariant(name.to_string())),
        }
    }

    /// The variant of a recipe, such as `r-y-g-b-p-ra_1pi`, named as hanab.live names it (as
    /// the recipe itself when the vendored catalogue does not know it).
    pub fn by_recipe(recipe: &str) -> Result<Variant, VariantError> {
        let name = catalogue()
            .by_recipe(recipe)
            .map_or(recipe, |entry| entry.name.as_str());
        Self::from_recipe(recipe, name)
    }

    fn from_recipe(recipe: &str, name: &str) -> Result<Variant, VariantError> {
        let suits = &catalogue().suits;
        Self::from_json(&recipe::entry(recipe, name)?, &|suit| suits.get(suit))
    }

    /// The variant of the rules hanab.live sends with a game (`gameInit`'s `variant`). These
    /// carry everything needed, so any variant the server makes can be built, custom ones too.
    pub fn from_rules(rules: &VariantRules) -> Result<Variant, VariantError> {
        Self::from_json(&rules.variant, &|name| {
            rules.suits.iter().find(|suit| suit.name == name)
        })
    }

    /// A name or recipe [`Variant::by_name`] turns back into this variant: the name if the
    /// catalogue knows it with this recipe, else the recipe.
    pub fn reference(&self) -> String {
        if catalogue()
            .by_name(&self.name)
            .is_some_and(|entry| entry.recipe == self.recipe)
        {
            self.name.clone()
        } else {
            self.recipe.clone()
        }
    }

    /// Every variant name in the catalogue, supported or not.
    pub fn catalogue_names() -> impl Iterator<Item = &'static str> {
        catalogue().variants.iter().map(|v| v.name.as_str())
    }

    fn from_json<'a>(
        json: &VariantJson,
        suit_named: &dyn Fn(&str) -> Option<&'a SuitJson>,
    ) -> Result<Variant, VariantError> {
        let unsupported = |feature| VariantError::Unsupported {
            variant: json.name.clone(),
            feature,
        };
        for (flag, feature) in [
            (json.throw_it_in_a_hole, "throw-it-in-a-hole"),
            (json.cow_and_pig, "cow-and-pig"),
            (json.duck, "duck"),
        ] {
            if flag {
                return Err(unsupported(feature));
            }
        }

        let mut suit_jsons: Vec<(&SuitJson, bool)> = Vec::with_capacity(json.suits.len());
        for name in &json.suits {
            let (base, reversed) = match name.strip_suffix(" Reversed") {
                Some(base) => (base, true),
                None => (name.as_str(), false),
            };
            let suit = suit_named(base).ok_or_else(|| VariantError::UnknownSuit(name.clone()))?;
            suit_jsons.push((suit, reversed));
        }
        if suit_jsons.len() > MAX_SUITS {
            return Err(unsupported("more than eight suits"));
        }

        let suits: Vec<SuitInfo> = suit_jsons
            .iter()
            .map(|&(s, reversed)| {
                let clue_colors = match &s.clue_colors {
                    Some(colors) => colors.clone(),
                    None if s.all_clue_colors || s.no_clue_colors || s.prism => Vec::new(),
                    None => vec![s.name.clone()],
                };
                SuitInfo {
                    name: if reversed {
                        format!("{} Reversed", s.name)
                    } else {
                        s.name.clone()
                    },
                    reversed,
                    inverted: s.inverted,
                    abbreviation: s
                        .abbreviation
                        .clone()
                        .unwrap_or_else(|| default_abbreviation(&s.name))
                        .to_lowercase(),
                    clue_colors,
                    one_of_each: s.one_of_each,
                    all_clue_colors: s.all_clue_colors,
                    no_clue_colors: s.no_clue_colors,
                    all_clue_ranks: s.all_clue_ranks,
                    no_clue_ranks: s.no_clue_ranks,
                    prism: s.prism,
                }
            })
            .collect();

        let clue_colors = match &json.clue_colors {
            Some(colors) => colors.clone(),
            None => {
                let mut colors: Vec<String> = Vec::new();
                for suit in &suits {
                    if suit.all_clue_colors {
                        continue;
                    }
                    for color in &suit.clue_colors {
                        if !colors.contains(color) {
                            colors.push(color.clone());
                        }
                    }
                }
                colors
            }
        };
        let clue_ranks = json
            .clue_ranks
            .clone()
            .unwrap_or_else(|| vec![1, 2, 3, 4, 5]);
        let num_ranks = json.stack_size.unwrap_or(5);

        let mut clues = Vec::new();
        for color in 0..clue_colors.len() {
            clues.push(ClueValue::Color(color as u8));
        }
        for &rank in &clue_ranks {
            clues.push(ClueValue::Rank(rank));
        }

        let up_or_down = json.up_or_down;
        let stride = num_ranks + u8::from(up_or_down);
        let ranks: Vec<u8> = (1..=num_ranks)
            .chain(up_or_down.then_some(START_RANK))
            .collect();
        let num_identities = suits.len() * stride as usize;
        if num_identities > MAX_IDENTITIES {
            return Err(unsupported("more than 48 card identities"));
        }
        let index = |suit: usize, rank: u8| {
            suit * stride as usize
                + if rank == START_RANK {
                    num_ranks as usize
                } else {
                    rank as usize - 1
                }
        };

        // Copies as hanab.live's getNumCopiesOfCard.
        let mut copies = [0u8; MAX_IDENTITIES];
        for (suit_index, suit) in suits.iter().enumerate() {
            for &rank in &ranks {
                let count = if suit.one_of_each || json.critical_ranks.contains(&rank) {
                    1
                } else if json.abundant_ranks.contains(&rank) {
                    usual_copies(json, suit, rank) + 1
                } else {
                    usual_copies(json, suit, rank)
                };
                copies[index(suit_index, rank)] = count;
            }
        }
        let num_cards: usize = copies.iter().map(|&c| c as usize).sum();
        if num_cards > MAX_CARDS {
            return Err(unsupported("more than 120 cards"));
        }

        let mut touch = Vec::with_capacity(clues.len());
        for clue in &clues {
            let mut set = IdentitySet::EMPTY;
            for (suit_index, suit) in suits.iter().enumerate() {
                for &rank in &ranks {
                    let touched = match *clue {
                        ClueValue::Color(color) => touches_color(
                            json,
                            &clue_colors,
                            suit,
                            rank,
                            &clue_colors[color as usize],
                        ),
                        ClueValue::Rank(clue_rank) => {
                            touches_rank(json, &clue_ranks, suit_index, suit, rank, clue_rank)
                        }
                    };
                    if touched {
                        set.insert(Identity(index(suit_index, rank) as u8));
                    }
                }
            }
            touch.push(set);
        }
        let stack_kinds = suits
            .iter()
            .map(|suit| {
                if json.sudoku {
                    StackKind::Sudoku
                } else if up_or_down {
                    StackKind::UpOrDown
                } else if suit.reversed {
                    StackKind::Down
                } else {
                    StackKind::Up
                }
            })
            .collect();

        let tokens = if json.clue_starved {
            TokenRules {
                max: 16,
                start: 16,
                clue_cost: 2,
                discard_gain: 1,
                stack_complete_gain: 1,
            }
        } else {
            TokenRules {
                max: 16,
                start: 16,
                clue_cost: 2,
                discard_gain: 2,
                stack_complete_gain: 2,
            }
        };

        let modifiers: Vec<&'static str> = [
            (!json.special_ranks.is_empty(), "special-rank"),
            (!json.critical_ranks.is_empty(), "critical-rank"),
            (!json.abundant_ranks.is_empty(), "abundant-rank"),
            (json.scarce_ones, "scarce-ones"),
            (json.clue_starved, "clue-starved"),
            (json.color_clues_touch_nothing, "color-clues-touch-nothing"),
            (json.rank_clues_touch_nothing, "rank-clues-touch-nothing"),
            (json.odds_and_evens, "odds-and-evens"),
            (json.synesthesia, "synesthesia"),
            (json.funnels, "funnels"),
            (json.chimneys, "chimneys"),
            (json.stack_size.is_some(), "stack-size"),
            (json.clue_colors.is_some(), "clue-colors"),
            (json.clue_ranks.is_some(), "clue-ranks"),
            (up_or_down, "up-or-down"),
            (json.sudoku, "sudoku"),
            (json.alternating_clues, "alternating-clues"),
        ]
        .into_iter()
        .filter_map(|(set, name)| set.then_some(name))
        .collect();

        Ok(Variant {
            modifiers,
            name: json.name.clone(),
            recipe: json.recipe.clone(),
            suits,
            num_ranks,
            stride,
            stack_kinds,
            alternating_clues: json.alternating_clues,
            empty_clues: (
                json.color_clues_touch_nothing,
                json.rank_clues_touch_nothing,
            ),
            clue_colors,
            clue_ranks,
            clues,
            touch,
            copies,
            num_cards: num_cards as u8,
            tokens,
        })
    }

    // ----- identities -----

    pub fn num_suits(&self) -> usize {
        self.suits.len()
    }

    pub fn num_identities(&self) -> usize {
        self.suits.len() * self.stride as usize
    }

    pub fn all_identities(&self) -> IdentitySet {
        IdentitySet::first(self.num_identities())
    }

    /// Whether the variant has Up or Down START cards.
    pub fn has_start(&self) -> bool {
        self.stride > self.num_ranks
    }

    /// The ranks of a suit, START last.
    pub fn ranks(&self) -> impl Iterator<Item = u8> + use<> {
        (1..=self.num_ranks).chain(self.has_start().then_some(START_RANK))
    }

    pub fn identity(&self, suit: usize, rank: u8) -> Identity {
        debug_assert!(
            suit < self.suits.len()
                && ((1..=self.num_ranks).contains(&rank)
                    || (rank == START_RANK && self.has_start()))
        );
        let offset = if rank == START_RANK {
            self.num_ranks
        } else {
            rank - 1
        };
        Identity((suit * self.stride as usize) as u8 + offset)
    }

    pub fn suit_of(&self, identity: Identity) -> usize {
        identity.index() / self.stride as usize
    }

    /// The rank number (`START_RANK` for a START card).
    pub fn rank_of(&self, identity: Identity) -> u8 {
        let offset = (identity.index() % self.stride as usize) as u8;
        if offset == self.num_ranks {
            START_RANK
        } else {
            offset + 1
        }
    }

    /// All identities of one suit.
    pub fn suit_identities(&self, suit: usize) -> IdentitySet {
        IdentitySet(((1u64 << self.stride) - 1) << (suit * self.stride as usize))
    }

    /// All identities of one rank.
    pub fn rank_identities(&self, rank: u8) -> IdentitySet {
        (0..self.suits.len())
            .map(|s| self.identity(s, rank))
            .collect()
    }

    pub fn copies(&self, identity: Identity) -> u8 {
        self.copies[identity.index()]
    }

    pub fn num_cards(&self) -> u8 {
        self.num_cards
    }

    pub fn max_score(&self) -> u8 {
        self.suits.len() as u8 * self.num_ranks
    }

    /// Short text form such as `r1`, `m5` or `rs` (START).
    pub fn identity_name(&self, identity: Identity) -> String {
        let rank = self.rank_of(identity);
        let abbreviation = &self.suits[self.suit_of(identity)].abbreviation;
        if rank == START_RANK {
            format!("{abbreviation}s")
        } else {
            format!("{abbreviation}{rank}")
        }
    }

    /// Parse the short text form produced by [`Variant::identity_name`].
    pub fn parse_identity(&self, text: &str) -> Option<Identity> {
        let last = text.get(text.len().checked_sub(1)?..)?;
        let rank: u8 = if last == "s" && self.has_start() {
            START_RANK
        } else {
            last.parse().ok()?
        };
        let abbreviation = &text[..text.len() - 1];
        let suit = self
            .suits
            .iter()
            .position(|s| s.abbreviation == abbreviation)?;
        ((1..=self.num_ranks).contains(&rank) || rank == START_RANK)
            .then(|| self.identity(suit, rank))
    }

    /// The deck in catalogue order: suits in order, ranks ascending, copies consecutive.
    pub fn deck_order(&self) -> Vec<Identity> {
        let mut deck = Vec::with_capacity(self.num_cards as usize);
        for identity in self.all_identities().iter() {
            for _ in 0..self.copies(identity) {
                deck.push(identity);
            }
        }
        deck
    }

    // ----- clues -----

    pub fn num_clues(&self) -> usize {
        self.clues.len()
    }

    pub fn clue_ids(&self) -> impl Iterator<Item = ClueId> + use<> {
        (0..self.clues.len() as u8).map(ClueId)
    }

    pub fn clue_value(&self, clue: ClueId) -> ClueValue {
        self.clues[clue.index()]
    }

    pub fn clue_id(&self, value: ClueValue) -> Option<ClueId> {
        self.clues
            .iter()
            .position(|&c| c == value)
            .map(|i| ClueId(i as u8))
    }

    /// The identities a clue touches. This is the only touch rule in the code base.
    pub fn touch(&self, clue: ClueId) -> IdentitySet {
        self.touch[clue.index()]
    }

    pub fn clue_name(&self, clue: ClueId) -> String {
        match self.clue_value(clue) {
            ClueValue::Color(c) => self.clue_colors[c as usize].to_lowercase(),
            ClueValue::Rank(r) => r.to_string(),
        }
    }

    // ----- capabilities -----

    /// Some identity is touched by more than one colour clue (rainbow, dual colours, prism).
    pub fn has_multi_color_touch(&self) -> bool {
        self.all_identities().iter().any(|i| {
            self.clue_ids()
                .filter(|&c| matches!(self.clue_value(c), ClueValue::Color(_)))
                .filter(|&c| self.touch(c).contains(i))
                .count()
                > 1
        })
    }

    /// Some identity is touched by no colour clue (white, null, …).
    pub fn has_colorless(&self) -> bool {
        self.all_identities().iter().any(|i| {
            !self
                .clue_ids()
                .filter(|&c| matches!(self.clue_value(c), ClueValue::Color(_)))
                .any(|c| self.touch(c).contains(i))
        })
    }

    /// Whether some card of `suit` is touched by more than one colour clue (rainbow,
    /// dual colours, prism).
    pub fn is_multi_color_suit(&self, suit: usize) -> bool {
        let colors: Vec<ClueId> = self
            .clue_ids()
            .filter(|&c| matches!(self.clue_value(c), ClueValue::Color(_)))
            .collect();
        self.suit_identities(suit).iter().any(|i| {
            colors
                .iter()
                .filter(|&&c| self.touch(c).contains(i))
                .count()
                > 1
        })
    }

    /// Whether the H-Group conventions implemented so far cover this variant: plain,
    /// rainbow and white suits and their dark (one of each) forms (black, dark rainbow,
    /// gray), without variant-wide modifiers. Returns what is missing.
    pub fn convention_support(&self) -> Result<(), String> {
        if let Some(modifier) = self.modifiers.first() {
            return Err(format!("variant modifier {modifier}"));
        }
        for suit in &self.suits {
            if suit.reversed || suit.inverted {
                return Err(format!("{} suit", suit.name));
            }
            if suit.all_clue_ranks || suit.no_clue_ranks || suit.prism {
                return Err(format!("{} suit", suit.name));
            }
            let plain =
                suit.clue_colors.len() == 1 && !suit.all_clue_colors && !suit.no_clue_colors;
            let rainbow = suit.all_clue_colors && !suit.no_clue_colors;
            let white = suit.no_clue_colors && !suit.all_clue_colors;
            if !(plain || rainbow || white) {
                return Err(format!("{} suit", suit.name));
            }
        }
        Ok(())
    }

    /// Some suit has a single copy of each card (black and other dark suits).
    pub fn has_unique_suits(&self) -> bool {
        self.suits.iter().any(|s| s.one_of_each)
    }

    // ----- stacks -----

    /// The stacks before the first play.
    pub fn initial_stacks(&self) -> Stacks {
        let mut stacks = Stacks::default();
        for (suit, kind) in self.stack_kinds.iter().enumerate() {
            stacks[suit].direction = match kind {
                StackKind::Down => Direction::Down,
                StackKind::UpOrDown => Direction::Undecided,
                StackKind::Up | StackKind::Sudoku => Direction::Up,
            };
        }
        stacks
    }

    /// Every complete line of ranks the stack of `suit` can still be built along (the
    /// cards already played first). One line once the stack's direction and start are
    /// fixed; several for an empty Up or Down or Sudoku stack.
    pub fn lines(&self, stacks: &Stacks, suit: usize) -> SmallVec<[Line; 4]> {
        let n = self.num_ranks;
        let stack = stacks[suit];
        let up = |first: u8| -> Line {
            std::iter::once(first)
                .chain((if first == START_RANK { 2 } else { first + 1 })..=n)
                .collect()
        };
        let down = |first: u8| -> Line {
            let from = if first == START_RANK {
                n - 1
            } else {
                first - 1
            };
            std::iter::once(first).chain((1..=from).rev()).collect()
        };
        let mut lines = SmallVec::new();
        match self.stack_kinds[suit] {
            StackKind::Up => lines.push(up(1)),
            StackKind::Down => lines.push(down(n)),
            StackKind::UpOrDown => {
                let first = if stack.played == 0 { 0 } else { stack.start };
                match stack.direction {
                    Direction::Up => lines.push(up(first)),
                    Direction::Down => lines.push(down(first)),
                    Direction::Undecided => {
                        if stack.played == 0 {
                            lines.push(up(1));
                            lines.push(down(n));
                        }
                        lines.push(up(START_RANK));
                        lines.push(down(START_RANK));
                    }
                }
            }
            StackKind::Sudoku => {
                let wrap =
                    |first: u8| -> Line { (0..n).map(|k| (first - 1 + k) % n + 1).collect() };
                if stack.played > 0 {
                    lines.push(wrap(stack.start));
                } else {
                    let taken: SmallVec<[u8; 6]> = (0..self.suits.len())
                        .filter(|&other| other != suit && stacks[other].played > 0)
                        .map(|other| stacks[other].start)
                        .collect();
                    for first in 1..=n {
                        if !taken.contains(&first) {
                            lines.push(wrap(first));
                        }
                    }
                }
            }
        }
        lines
    }

    /// Identities that can be played successfully now.
    pub fn playable(&self, stacks: &Stacks) -> IdentitySet {
        let mut set = IdentitySet::EMPTY;
        for suit in 0..self.suits.len() {
            let played = stacks[suit].played as usize;
            for line in self.lines(stacks, suit) {
                if let Some(&rank) = line.get(played) {
                    set.insert(self.identity(suit, rank));
                }
            }
        }
        set
    }

    /// Identities already on the stacks.
    pub fn played(&self, stacks: &Stacks) -> IdentitySet {
        let mut set = IdentitySet::EMPTY;
        for suit in 0..self.suits.len() {
            let played = stacks[suit].played as usize;
            if let Some(line) = self.lines(stacks, suit).first() {
                for &rank in &line[..played.min(line.len())] {
                    set.insert(self.identity(suit, rank));
                }
            }
        }
        set
    }

    /// Play `identity` on its stack, which must accept it. Returns whether the stack is
    /// now complete.
    pub fn play(&self, stacks: &mut Stacks, identity: Identity) -> bool {
        let suit = self.suit_of(identity);
        let rank = self.rank_of(identity);
        let stack = &mut stacks[suit];
        if stack.played == 0 {
            stack.start = rank;
        }
        if stack.direction == Direction::Undecided {
            let n = self.num_ranks;
            if rank == 1 || rank == 2 {
                stack.direction = Direction::Up;
            } else if rank + 1 == n || rank == n {
                stack.direction = Direction::Down;
            }
        }
        stack.played += 1;
        stack.top = rank;
        stack.played == self.num_ranks
    }

    /// The live part of each line of `suit`: the ranks still to play, up to the first one
    /// with no copy left.
    fn live_remainders(
        &self,
        stacks: &Stacks,
        discarded: &IdentityCounts,
        suit: usize,
    ) -> SmallVec<[Line; 4]> {
        let played = stacks[suit].played as usize;
        self.lines(stacks, suit)
            .into_iter()
            .map(|line| {
                line[played.min(line.len())..]
                    .iter()
                    .copied()
                    .take_while(|&rank| {
                        let identity = self.identity(suit, rank);
                        discarded[identity.index()] < self.copies(identity)
                    })
                    .collect()
            })
            .collect()
    }

    /// Identities that can never be played anymore: already played, or not on any line
    /// before a rank with no copy left.
    pub fn trash(&self, stacks: &Stacks, discarded: &IdentityCounts) -> IdentitySet {
        // The first rank with no copy left is lost, not trash (callers treat lost cards
        // separately); everything behind it is trash.
        let mut useful = IdentitySet::EMPTY;
        for suit in 0..self.suits.len() {
            let played = stacks[suit].played as usize;
            for line in self.lines(stacks, suit) {
                for &rank in &line[played.min(line.len())..] {
                    let identity = self.identity(suit, rank);
                    useful.insert(identity);
                    if discarded[identity.index()] >= self.copies(identity) {
                        break;
                    }
                }
            }
        }
        self.all_identities() - useful
    }

    /// Identities that are still needed and have exactly one copy left.
    pub fn critical(&self, stacks: &Stacks, discarded: &IdentityCounts) -> IdentitySet {
        let trash = self.trash(stacks, discarded);
        self.all_identities()
            .iter()
            .filter(|&i| !trash.contains(i))
            .filter(|&i| self.copies(i) - discarded[i.index()].min(self.copies(i)) == 1)
            .collect()
    }

    /// Identities that must be played before `identity` can be played (on the first line
    /// that contains it).
    pub fn predecessors(&self, identity: Identity, stacks: &Stacks) -> IdentitySet {
        let suit = self.suit_of(identity);
        let rank = self.rank_of(identity);
        let played = stacks[suit].played as usize;
        for line in self.lines(stacks, suit) {
            let rest = &line[played.min(line.len())..];
            if let Some(position) = rest.iter().position(|&r| r == rank) {
                return rest[..position]
                    .iter()
                    .map(|&r| self.identity(suit, r))
                    .collect();
            }
        }
        IdentitySet::EMPTY
    }

    /// Highest score still reachable given the stacks and the discarded cards.
    pub fn max_reachable(&self, stacks: &Stacks, discarded: &IdentityCounts) -> u8 {
        (0..self.suits.len())
            .map(|suit| {
                stacks[suit].played
                    + self
                        .live_remainders(stacks, discarded, suit)
                        .iter()
                        .map(|line| line.len() as u8)
                        .max()
                        .unwrap_or(0)
            })
            .sum()
    }

    /// Highest score reachable from the start given the discarded cards.
    pub fn max_reachable_score(&self, discarded: &IdentityCounts) -> u8 {
        self.max_reachable(&self.initial_stacks(), discarded)
    }

    pub fn stack_score(&self, stacks: &Stacks) -> u8 {
        stacks[..self.suits.len()].iter().map(|s| s.played).sum()
    }

    /// Whether a played identity is the last rank of its stack in the standard order (the
    /// top rank, or 1 for a reversed suit). Prefer the result of [`Variant::play`].
    pub fn completes_stack(&self, identity: Identity) -> bool {
        let rank = self.rank_of(identity);
        match self.stack_kinds[self.suit_of(identity)] {
            StackKind::Down => rank == 1,
            _ => rank == self.num_ranks,
        }
    }

    /// Whether any suit is inverted (orange): a discard is then legal at maximum tokens.
    pub fn has_inverted(&self) -> bool {
        self.suits.iter().any(|s| s.inverted)
    }

    /// Whether a clue of this kind may touch no card.
    pub fn may_touch_nothing(&self, clue: ClueId) -> bool {
        match self.clue_value(clue) {
            ClueValue::Color(_) => self.empty_clues.0,
            ClueValue::Rank(_) => self.empty_clues.1,
        }
    }
}

/// One way a stack can be built: its ranks in play order.
pub type Line = SmallVec<[u8; 6]>;

/// Copies of a card of a suit that is not dark, of a rank that is neither critical nor
/// abundant (hanab.live's `getUsualNumCopiesOfCard`).
fn usual_copies(json: &VariantJson, suit: &SuitInfo, rank: u8) -> u8 {
    if json.sudoku {
        2
    } else if rank == START_RANK {
        1
    } else if rank == 1 {
        if json.up_or_down || suit.reversed {
            1
        } else if json.scarce_ones {
            2
        } else {
            3
        }
    } else if rank == 5 {
        if suit.reversed { 3 } else { 1 }
    } else {
        2
    }
}

fn default_abbreviation(name: &str) -> String {
    match name {
        "Black" => "K".to_string(),
        "Rainbow" => "M".to_string(),
        "Brown" => "N".to_string(),
        _ => name.chars().next().unwrap_or('?').to_string(),
    }
}

fn touches_color(
    json: &VariantJson,
    clue_colors: &[String],
    suit: &SuitInfo,
    rank: u8,
    color: &str,
) -> bool {
    if json.color_clues_touch_nothing {
        return false;
    }
    if rank == START_RANK {
        // START counts as rank 0: a prism START shows the last colour.
        if suit.all_clue_colors {
            return true;
        }
        if suit.no_clue_colors {
            return false;
        }
        if suit.prism {
            return clue_colors.last().is_some_and(|c| c == color);
        }
        return suit.clue_colors.iter().any(|c| c == color);
    }
    let rank_color = || clue_colors.get((rank as usize - 1) % clue_colors.len().max(1));
    if json.synesthesia && !suit.no_clue_ranks && rank_color().is_some_and(|c| c == color) {
        return true;
    }
    if suit.all_clue_colors {
        return true;
    }
    if suit.no_clue_colors {
        return false;
    }
    if let Some(special) = json.special_rank(rank) {
        if special.all_clue_colors {
            return true;
        }
        if special.no_clue_colors {
            return false;
        }
    }
    if suit.prism {
        return rank_color().is_some_and(|c| c == color);
    }
    suit.clue_colors.iter().any(|c| c == color)
}

fn touches_rank(
    json: &VariantJson,
    clue_ranks: &[u8],
    suit_index: usize,
    suit: &SuitInfo,
    rank: u8,
    clue_rank: u8,
) -> bool {
    if json.rank_clues_touch_nothing {
        return false;
    }
    if suit.all_clue_ranks {
        return true;
    }
    if suit.no_clue_ranks {
        return false;
    }
    if rank == START_RANK {
        // START counts as rank 0: only Funnels ("rank <= value") touch it.
        return json.funnels;
    }
    if json.funnels {
        return rank <= clue_rank;
    }
    if json.chimneys {
        return rank >= clue_rank;
    }
    if json.odds_and_evens {
        return if clue_rank == 1 {
            rank % 2 == 1
        } else {
            rank % 2 == 0
        };
    }
    if let Some(special) = json.special_rank(rank) {
        if special.all_clue_ranks {
            return true;
        }
        if special.no_clue_ranks {
            return false;
        }
        if special.deceptive {
            return clue_ranks.get(suit_index % clue_ranks.len().max(1)) == Some(&clue_rank);
        }
    }
    clue_rank == rank
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(variant: &Variant, set: IdentitySet) -> Vec<String> {
        set.iter().map(|i| variant.identity_name(i)).collect()
    }

    fn color(variant: &Variant, name: &str) -> ClueId {
        let index = variant.clue_colors.iter().position(|c| c == name).unwrap();
        variant.clue_id(ClueValue::Color(index as u8)).unwrap()
    }

    fn rank(variant: &Variant, rank: u8) -> ClueId {
        variant.clue_id(ClueValue::Rank(rank)).unwrap()
    }

    #[test]
    fn whole_catalogue_loads_or_reports_unsupported() {
        let mut supported = 0;
        for name in Variant::catalogue_names() {
            match Variant::by_name(name) {
                Ok(variant) => {
                    supported += 1;
                    assert!(variant.num_identities() <= MAX_IDENTITIES, "{name}");
                    assert!(variant.num_cards() as usize <= MAX_CARDS, "{name}");
                    assert_eq!(variant.deck_order().len(), variant.num_cards() as usize);
                }
                Err(VariantError::Unsupported { .. }) => {}
                Err(err) => panic!("{name}: {err}"),
            }
        }
        assert!(supported > 1000, "only {supported} variants supported");
    }

    #[test]
    fn no_variant() {
        let v = Variant::no_variant();
        assert_eq!(v.recipe, "r-y-g-b-p");
        assert_eq!(v.num_cards(), 50);
        assert_eq!(v.max_score(), 25);
        assert_eq!(v.clue_colors, ["Red", "Yellow", "Green", "Blue", "Purple"]);
        assert_eq!(v.num_clues(), 10);
        assert_eq!(
            names(&v, v.touch(color(&v, "Red"))),
            ["r1", "r2", "r3", "r4", "r5"]
        );
        assert_eq!(
            names(&v, v.touch(rank(&v, 2))),
            ["r2", "y2", "g2", "b2", "p2"]
        );
        assert_eq!(v.copies(v.identity(0, 1)), 3);
        assert_eq!(v.copies(v.identity(4, 5)), 1);
        assert_eq!(v.parse_identity("b3"), Some(v.identity(3, 3)));
        assert!(!v.has_multi_color_touch());
        assert!(!v.has_colorless());
        assert!(!v.has_unique_suits());
    }

    #[test]
    fn six_suits() {
        let v = Variant::by_name("6 Suits").unwrap();
        assert_eq!(v.num_cards(), 60);
        assert_eq!(v.num_identities(), 30);
        assert_eq!(
            names(&v, v.touch(color(&v, "Teal"))),
            ["t1", "t2", "t3", "t4", "t5"]
        );
        assert_eq!(v.touch(rank(&v, 5)).len(), 6);
    }

    #[test]
    fn black() {
        let v = Variant::by_name("Black (6 Suits)").unwrap();
        let black = v.suits.iter().position(|s| s.name == "Black").unwrap();
        assert_eq!(v.suits[black].abbreviation, "k");
        for rank in 1..=5 {
            assert_eq!(v.copies(v.identity(black, rank)), 1);
        }
        assert_eq!(v.num_cards(), 55);
        assert_eq!(
            names(&v, v.touch(color(&v, "Black"))),
            ["k1", "k2", "k3", "k4", "k5"]
        );
        assert!(v.has_unique_suits());
        // Every black card is critical from the start.
        let critical = v.critical(&Stacks::default(), &[0; MAX_IDENTITIES]);
        assert!(v.suit_identities(black).is_subset(critical));
    }

    #[test]
    fn rainbow() {
        let v = Variant::by_name("Rainbow (6 Suits)").unwrap();
        let rainbow = v.suits.iter().position(|s| s.name == "Rainbow").unwrap();
        assert_eq!(v.clue_colors.len(), 5, "rainbow adds no clue colour");
        for c in 0..5u8 {
            let touched = v.touch(v.clue_id(ClueValue::Color(c)).unwrap());
            assert!(v.suit_identities(rainbow).is_subset(touched));
            assert_eq!(touched.len(), 10);
        }
        assert!(v.has_multi_color_touch());
        assert!(!v.has_colorless());
    }

    #[test]
    fn white() {
        let v = Variant::by_name("White (6 Suits)").unwrap();
        let white = v.suits.iter().position(|s| s.name == "White").unwrap();
        assert_eq!(v.clue_colors.len(), 5, "white adds no clue colour");
        for c in 0..5u8 {
            let touched = v.touch(v.clue_id(ClueValue::Color(c)).unwrap());
            assert!(!touched.intersects(v.suit_identities(white)));
        }
        assert!(v.touch(rank(&v, 3)).contains(v.identity(white, 3)));
        assert!(v.has_colorless());
    }

    #[test]
    fn convention_support() {
        for name in [
            "No Variant",
            "6 Suits",
            "Rainbow (6 Suits)",
            "Rainbow (5 Suits)",
            "Black (6 Suits)",
            "White (6 Suits)",
            "Gray (6 Suits)",
            "Dark Rainbow (6 Suits)",
            "Black & Rainbow (6 Suits)",
            "Black & White (5 Suits)",
            "Black & Dark Rainbow (6 Suits)",
            "Rainbow & Gray (6 Suits)",
        ] {
            assert_eq!(
                Variant::by_name(name).unwrap().convention_support(),
                Ok(()),
                "{name}"
            );
        }
        for name in [
            "Pink (6 Suits)",
            "Brown (6 Suits)",
            "Null (6 Suits)",
            "Light Pink (6 Suits)",
            "Dark Pink (6 Suits)",
            "Dark Brown (6 Suits)",
            "Dark Null (6 Suits)",
            "Dark Prism (6 Suits)",
            "Dark Orange (6 Suits)",
            "Muddy Rainbow (6 Suits)",
            "Rainbow-Ones (6 Suits)",
        ] {
            assert!(
                Variant::by_name(name)
                    .unwrap()
                    .convention_support()
                    .is_err(),
                "{name}"
            );
        }
        let rainbow = Variant::by_name("Rainbow (6 Suits)").unwrap();
        assert!(rainbow.is_multi_color_suit(5));
        assert!(!rainbow.is_multi_color_suit(0));
    }

    #[test]
    fn unsupported_mechanics_are_reported() {
        for name in [
            "Throw It in a Hole (6 Suits)",
            "Cow and Pig (6 Suits)",
            "Duck (6 Suits)",
        ] {
            assert!(
                matches!(
                    Variant::by_name(name),
                    Err(VariantError::Unsupported { .. })
                ),
                "{name}"
            );
        }
        for name in [
            "Orange (6 Suits)",
            "Up or Down (6 Suits)",
            "Color Blind (5 Suits)",
            "Number Blind (5 Suits)",
            "Sudoku (5 Suits)",
            "Alternating Clues (6 Suits)",
        ] {
            let variant = Variant::by_name(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(variant.convention_support().is_err(), "{name}");
        }
    }

    /// Plays every card of `ranks` (in order) on the stack of suit `suit`.
    fn build(v: &Variant, stacks: &mut Stacks, suit: usize, ranks: &[u8]) -> bool {
        let mut completed = false;
        for &rank in ranks {
            let identity = v.identity(suit, rank);
            assert!(
                v.playable(stacks).contains(identity),
                "{} not playable",
                v.identity_name(identity)
            );
            completed = v.play(stacks, identity);
        }
        completed
    }

    #[test]
    fn reversed_suits() {
        let v = Variant::by_name("Teal Reversed (6 Suits)").unwrap();
        let suit = v
            .suits
            .iter()
            .position(|s| s.reversed)
            .expect("a reversed suit");
        assert_eq!(v.copies(v.identity(suit, 5)), 3);
        assert_eq!(v.copies(v.identity(suit, 1)), 1);
        assert_eq!(v.num_cards(), 60);
        let mut stacks = v.initial_stacks();
        assert!(v.playable(&stacks).contains(v.identity(suit, 5)));
        assert!(!v.playable(&stacks).contains(v.identity(suit, 1)));
        assert!(
            v.critical(&stacks, &[0; MAX_IDENTITIES])
                .contains(v.identity(suit, 1))
        );
        assert!(build(&v, &mut stacks, suit, &[5, 4, 3, 2, 1]));
        assert_eq!(v.stack_score(&stacks), 5);
        // a lost 3 makes 2 and 1 trash
        let mut stacks = v.initial_stacks();
        let mut discarded = [0u8; MAX_IDENTITIES];
        discarded[v.identity(suit, 3).index()] = 2;
        let trash = v.trash(&stacks, &discarded);
        assert!(trash.contains(v.identity(suit, 2)) && !trash.contains(v.identity(suit, 4)));
        assert!(!trash.contains(v.identity(suit, 3)), "lost, not trash");
        assert_eq!(v.max_reachable(&stacks, &discarded), 6 * 5 - 3);
        build(&v, &mut stacks, suit, &[5]);
        assert_eq!(
            names(&v, v.predecessors(v.identity(suit, 2), &stacks)),
            [
                v.identity_name(v.identity(suit, 3)),
                v.identity_name(v.identity(suit, 4))
            ]
        );
    }

    #[test]
    fn up_or_down() {
        let v = Variant::by_name("Up or Down (5 Suits)").unwrap();
        assert!(v.has_start());
        let start = v.identity(0, START_RANK);
        assert_eq!(v.identity_name(start), "rs");
        assert_eq!(v.parse_identity("rs"), Some(start));
        assert_eq!(v.rank_of(start), START_RANK);
        assert_eq!(v.suit_of(start), 0);
        assert_eq!(v.copies(start), 1);
        assert_eq!(v.copies(v.identity(0, 1)), 1);
        assert_eq!(v.num_cards(), 45);
        // START is touched by its colour, never by a rank
        for clue in v.clue_ids() {
            let touches = v.touch(clue).contains(start);
            match v.clue_value(clue) {
                ClueValue::Rank(_) => assert!(!touches),
                ClueValue::Color(c) => assert_eq!(touches, c == 0),
            }
        }
        let empty = v.initial_stacks();
        assert_eq!(
            names(&v, v.playable(&empty) & v.suit_identities(0)),
            ["r1", "r5", "rs"]
        );
        let mut stacks = v.initial_stacks();
        build(&v, &mut stacks, 0, &[START_RANK]);
        assert_eq!(
            names(&v, v.playable(&stacks) & v.suit_identities(0)),
            ["r2", "r4"]
        );
        assert!(build(&v, &mut stacks, 0, &[4, 3, 2, 1]));
        let mut stacks = v.initial_stacks();
        assert!(build(&v, &mut stacks, 1, &[1, 2, 3, 4, 5]));
        let mut stacks = v.initial_stacks();
        assert!(build(&v, &mut stacks, 2, &[5, 4, 3, 2, 1]));
        assert_eq!(v.max_score(), 25);
        // nothing is trash on an empty stack, and both 1 and 5 are critical
        assert!(v.trash(&empty, &[0; MAX_IDENTITIES]).is_empty());
        let critical = v.critical(&empty, &[0; MAX_IDENTITIES]);
        assert!(critical.contains(v.identity(0, 1)) && critical.contains(v.identity(0, 5)));
    }

    #[test]
    fn sudoku() {
        let v = Variant::by_name("Sudoku (5 Suits)").unwrap();
        assert!(v.all_identities().iter().all(|i| v.copies(i) == 2));
        let mut stacks = v.initial_stacks();
        // any rank starts a stack
        assert_eq!(
            names(&v, v.playable(&stacks) & v.suit_identities(0)),
            ["r1", "r2", "r3", "r4", "r5"]
        );
        assert!(!build(&v, &mut stacks, 0, &[3]));
        // ... but not one another suit started with
        assert!(!v.playable(&stacks).contains(v.identity(1, 3)));
        assert!(build(&v, &mut stacks, 0, &[4, 5, 1, 2]));
    }

    #[test]
    fn empty_clues_and_alternation() {
        let v = Variant::by_name("Color Blind (5 Suits)").unwrap();
        let red = color(&v, "Red");
        assert!(v.touch(red).is_empty() && v.may_touch_nothing(red));
        assert!(!v.may_touch_nothing(rank(&v, 1)));
        let v = Variant::by_name("Alternating Clues (5 Suits)").unwrap();
        assert!(v.alternating_clues);
    }

    #[test]
    fn names_and_recipes() {
        // hanab.live names a five-suit variant without "(5 Suits)"; the older names still work
        let rainbow = Variant::by_name("Rainbow (5 Suits)").unwrap();
        assert_eq!(
            (rainbow.name.as_str(), rainbow.recipe.as_str()),
            ("Rainbow", "r-y-g-b-ra")
        );
        assert_eq!(rainbow.reference(), "Rainbow");
        let by_recipe = Variant::by_name("r-y-g-b-ra").unwrap();
        assert_eq!(by_recipe.name, "Rainbow");
        // a custom variant has its recipe for a name, and is found again by it
        let custom = Variant::by_recipe("r-y-g-b-p-ra_1pi_3crit_5abundant").unwrap();
        assert_eq!(custom.name, custom.recipe);
        assert_eq!(custom.reference(), custom.recipe);
        assert_eq!(
            Variant::by_name(&custom.reference()).unwrap().num_cards(),
            60
        );
        assert!(matches!(
            Variant::by_name("Nonsense Variant"),
            Err(VariantError::UnknownVariant(_))
        ));
        assert!(matches!(
            Variant::by_recipe("r-y-g-b-p_nope"),
            Err(VariantError::InvalidRecipe { .. })
        ));
    }

    #[test]
    fn rank_modifiers() {
        let v = Variant::by_recipe("r-y-g-b-p_2crit_4crit_1abundant_5abundant").unwrap();
        let copies: Vec<u8> = (1..=5).map(|rank| v.copies(v.identity(0, rank))).collect();
        assert_eq!(copies, [4, 1, 2, 1, 2]);
        assert_eq!(v.num_cards(), 50);
        assert!(v.convention_support().is_err());
        // two special ranks, each touched its own way
        let v = Variant::by_recipe("r-y-g-b-p_1ra_5br").unwrap();
        let red = color(&v, "Red");
        assert!(v.touch(red).contains(v.identity(1, 1)));
        assert!(!v.touch(red).contains(v.identity(1, 5)));
        assert_eq!(
            v.clue_ranks,
            [1, 2, 3, 4],
            "brown fives take the 5 clue away"
        );
        assert!(!v.touch(rank(&v, 4)).contains(v.identity(1, 5)));
    }

    #[test]
    fn seven_and_eight_suits() {
        // 70 cards, more than a u64 holds
        let v = Variant::by_recipe("r-y-g-b-p-t-ra").unwrap();
        assert_eq!(
            (v.num_suits(), v.num_identities(), v.num_cards()),
            (7, 35, 70)
        );
        assert!(v.convention_support().is_ok());
        let v = Variant::by_recipe("r-y-g-b-p-t-ra-bk").unwrap();
        assert_eq!((v.num_suits(), v.num_cards()), (8, 75));
        assert!(v.convention_support().is_ok());
        assert_eq!(v.deck_order().len(), 75);
        // the largest decks: every rank abundant, and up or down with its START cards
        let v = Variant::by_name(
            "Abundant Ones & Abundant Twos & Abundant Threes & Abundant Fours & Abundant Fives \
             & Rainbow & Omni (8 Suits)",
        )
        .unwrap();
        assert_eq!(v.num_cards(), 120);
        let v = Variant::by_recipe("r-y-g-b-p-t-ra-bk_updown").unwrap();
        assert_eq!(v.num_identities(), 48);
        let v = Variant::by_recipe(
            "r-y-g-b-p-t-ra-bk_1abundant_2abundant_3abundant_4abundant_5abundant",
        )
        .unwrap();
        assert_eq!(v.num_cards(), 7 * 15 + 5);
    }

    #[test]
    fn decks_beyond_the_engine_are_unsupported() {
        assert!(matches!(
            Variant::by_recipe("r-y-g-b-p-t-ra-bk-wh"),
            Err(VariantError::Unsupported { .. })
        ));
    }

    #[test]
    fn stacks() {
        let v = Variant::no_variant();
        let mut stacks = v.initial_stacks();
        v.play(&mut stacks, v.identity(0, 1));
        v.play(&mut stacks, v.identity(0, 2));
        let mut discarded = [0u8; MAX_IDENTITIES];
        assert_eq!(
            names(&v, v.playable(&stacks)),
            ["r3", "y1", "g1", "b1", "p1"]
        );
        // both y3 lost: y4 and y5 can never be played
        discarded[v.identity(1, 3).index()] = 2;
        let trash = v.trash(&stacks, &discarded);
        assert_eq!(names(&v, trash), ["r1", "r2", "y4", "y5"]);
        let critical = v.critical(&stacks, &discarded);
        assert!(critical.contains(v.identity(0, 5)));
        assert!(!critical.contains(v.identity(1, 5)));
        assert_eq!(
            names(&v, v.predecessors(v.identity(0, 5), &stacks)),
            ["r3", "r4"]
        );
        assert_eq!(v.max_reachable_score(&discarded), 22);
        assert_eq!(v.stack_score(&stacks), 2);
    }
}
