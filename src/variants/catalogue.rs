//! Raw hanab.live catalogue: the suits (`suits.json`) and the variants' names and recipes
//! (`variants.json`), vendored at a pinned revision, plus the rules records the server sends.
//!
//! hanab.live names each variant by its recipe, such as `r-y-g-b-p-ra_1pi`; the server builds
//! the rules from it (see [`super::recipe`]) and sends them to clients as [`VariantRules`].

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Upstream revision of the vendored catalogue files in `data/hanabi-live/`: `suits.json`
/// from the repository at this revision, `variants.json` from hanab.live's
/// `/api/v1/variants` on the same day.
pub const CATALOGUE_REVISION: &str = "c0ea1610";

const SUITS_JSON: &str = include_str!("../../data/hanabi-live/suits.json");
const VARIANTS_JSON: &str = include_str!("../../data/hanabi-live/variants.json");

/// A suit (`CatalogSuit` of the protocol).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuitJson {
    pub name: String,
    /// The suit's ID in recipes, such as `r` or `ra.dark`.
    pub id: String,
    pub abbreviation: Option<String>,
    pub display_name: Option<String>,
    pub clue_colors: Option<Vec<String>>,
    #[serde(default)]
    pub one_of_each: bool,
    #[serde(default)]
    pub all_clue_colors: bool,
    #[serde(default)]
    pub no_clue_colors: bool,
    #[serde(default)]
    pub all_clue_ranks: bool,
    #[serde(default)]
    pub no_clue_ranks: bool,
    #[serde(default)]
    pub prism: bool,
    #[serde(default)]
    pub inverted: bool,
}

/// A rank that clues touch in a special way, such as the ones of Rainbow-Ones
/// (`CatalogSpecialRank` of the protocol).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpecialRankJson {
    pub rank: u8,
    #[serde(default)]
    pub all_clue_colors: bool,
    #[serde(default)]
    pub all_clue_ranks: bool,
    #[serde(default)]
    pub no_clue_colors: bool,
    #[serde(default)]
    pub no_clue_ranks: bool,
    /// A rank clue does not touch the rank, but the other rank clues do, each in its suits.
    #[serde(default)]
    pub deceptive: bool,
}

/// A variant's rules (`CatalogVariant` of the protocol).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantJson {
    /// The server's database number; absent for a variant built here from its recipe.
    #[serde(default)]
    pub id: Option<u32>,
    #[serde(default)]
    pub recipe: String,
    pub name: String,
    /// Suit names, which may end in " Reversed".
    pub suits: Vec<String>,
    pub clue_colors: Option<Vec<String>>,
    pub clue_ranks: Option<Vec<u8>>,
    pub stack_size: Option<u8>,
    /// At most one entry per rank.
    #[serde(default)]
    pub special_ranks: Vec<SpecialRankJson>,
    /// Ranks with one copy in each suit.
    #[serde(default)]
    pub critical_ranks: Vec<u8>,
    /// Ranks with one more copy in each suit.
    #[serde(default)]
    pub abundant_ranks: Vec<u8>,
    #[serde(default)]
    pub scarce_ones: bool,
    #[serde(default)]
    pub clue_starved: bool,
    #[serde(default)]
    pub color_clues_touch_nothing: bool,
    #[serde(default)]
    pub rank_clues_touch_nothing: bool,
    #[serde(default)]
    pub alternating_clues: bool,
    #[serde(default)]
    pub cow_and_pig: bool,
    #[serde(default)]
    pub duck: bool,
    #[serde(default)]
    pub odds_and_evens: bool,
    #[serde(default)]
    pub synesthesia: bool,
    #[serde(default)]
    pub up_or_down: bool,
    #[serde(default)]
    pub throw_it_in_a_hole: bool,
    #[serde(default)]
    pub funnels: bool,
    #[serde(default)]
    pub chimneys: bool,
    #[serde(default)]
    pub sudoku: bool,
}

impl VariantJson {
    pub fn special_rank(&self, rank: u8) -> Option<&SpecialRankJson> {
        self.special_ranks.iter().find(|s| s.rank == rank)
    }
}

/// The rules of a variant as `gameInit` and `pregame` send them (`VariantRules` of the
/// protocol): its entry and the suits it uses, so that no catalogue is needed. The colors
/// are left out: clues name colors by their names only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantRules {
    pub variant: VariantJson,
    /// Each suit once, without its reversed version.
    pub suits: Vec<SuitJson>,
}

/// A variant of the server's list: its name and recipe.
#[derive(Debug, Clone, Deserialize)]
pub struct VariantListEntry {
    pub name: String,
    pub recipe: String,
}

pub struct Catalogue {
    /// Suits by name.
    pub suits: HashMap<String, SuitJson>,
    /// Suits by recipe ID (`r`, `ra.dark`, …).
    pub suit_ids: HashMap<String, SuitJson>,
    /// Every variant hanab.live had at the pinned revision.
    pub variants: Vec<VariantListEntry>,
    /// Index into `variants` by name.
    names: HashMap<String, usize>,
    /// Index into `variants` by recipe.
    recipes: HashMap<String, usize>,
}

impl Catalogue {
    pub fn by_name(&self, name: &str) -> Option<&VariantListEntry> {
        self.names.get(name).map(|&i| &self.variants[i])
    }

    pub fn by_recipe(&self, recipe: &str) -> Option<&VariantListEntry> {
        self.recipes.get(recipe).map(|&i| &self.variants[i])
    }
}

/// The parsed catalogue, built once per process.
pub fn catalogue() -> &'static Catalogue {
    static CATALOGUE: OnceLock<Catalogue> = OnceLock::new();
    CATALOGUE.get_or_init(|| {
        let suits: Vec<SuitJson> =
            serde_json::from_str(SUITS_JSON).expect("vendored suits.json must parse");
        let variants: Vec<VariantListEntry> =
            serde_json::from_str(VARIANTS_JSON).expect("vendored variants.json must parse");
        Catalogue {
            suit_ids: suits.iter().map(|s| (s.id.clone(), s.clone())).collect(),
            suits: suits.into_iter().map(|s| (s.name.clone(), s)).collect(),
            names: variants
                .iter()
                .enumerate()
                .map(|(i, v)| (v.name.clone(), i))
                .collect(),
            recipes: variants
                .iter()
                .enumerate()
                .map(|(i, v)| (v.recipe.clone(), i))
                .collect(),
            variants,
        }
    })
}
