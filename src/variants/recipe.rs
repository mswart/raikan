//! Variant recipes: the text hanab.live names each variant by, such as `r-y-g-b-p-ra_1pi`.
//!
//! ```text
//! recipe   = suits ( "_" modifier )*
//! suits    = suit ( "-" suit )*
//! suit     = suitId ( "." suitFlag )*      such as "ra", "ra.dark" or "ra.rev"
//! modifier = rank code                     such as "1pi", "5de", "4crit", "2abundant", "1scarce"
//!          | flag                          such as "cb" or "sudoku"
//! ```
//!
//! [`entry`] turns a recipe into the variant's rules as hanab.live's engine does
//! (`catalog_fields` in `server/engine/src/recipe.rs`). It does not insist on the one
//! canonical spelling of a variant the server requires.

use super::VariantError;
use super::catalogue::{SpecialRankJson, VariantJson, catalogue};

const MIN_RANK: u8 = 1;
const MAX_RANK: u8 = 5;
const USUAL_RANKS: [u8; 5] = [1, 2, 3, 4, 5];
/// The rank clues of Odds and Evens: odd and even.
const ODD_AND_EVEN_CLUES: [u8; 2] = [1, 2];
/// The suit a card whose suit is unknown gets; no recipe uses it.
const UNKNOWN_SUIT_ID: &str = "uk";

/// Whether `text` has only the characters of a recipe.
pub fn looks_like_recipe(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase())
}

/// How clues touch the cards of a suit, which a rank modifier naming the suit gives a rank.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Touch {
    all_clue_colors: bool,
    all_clue_ranks: bool,
    no_clue_colors: bool,
    no_clue_ranks: bool,
}

/// The touch of the suit with ID `id`, if a rank modifier may name it: a light suit that
/// clues touch in a special way, and that is neither prism nor inverted.
fn special_touch(id: &str) -> Option<Touch> {
    if id.contains('.') || id == UNKNOWN_SUIT_ID {
        return None;
    }
    let suit = catalogue().suit_ids.get(id)?;
    let touch = Touch {
        all_clue_colors: suit.all_clue_colors,
        all_clue_ranks: suit.all_clue_ranks,
        no_clue_colors: suit.no_clue_colors,
        no_clue_ranks: suit.no_clue_ranks,
    };
    let special = touch.all_clue_colors
        || touch.all_clue_ranks
        || touch.no_clue_colors
        || touch.no_clue_ranks;
    (special && !suit.one_of_each && !suit.prism && !suit.inverted).then_some(touch)
}

/// The suit name of one suit of a recipe, such as `Dark Rainbow Reversed` for `ra.dark.rev`.
fn suit_name(
    token: &str,
    invalid: &dyn Fn(String) -> VariantError,
) -> Result<String, VariantError> {
    let mut parts = token.split('.');
    let id = parts.next().unwrap_or_default();
    if !is_word(id) || id == UNKNOWN_SUIT_ID {
        return Err(invalid(format!("suit {token:?} has no valid suit ID")));
    }
    let (mut dark, mut reversed) = (false, false);
    for flag in parts {
        match flag {
            "dark" if !dark && !reversed => dark = true,
            "rev" if !reversed => reversed = true,
            _ => return Err(invalid(format!("suit {token:?} has a bad flag {flag:?}"))),
        }
    }
    let key = if dark {
        format!("{id}.dark")
    } else {
        id.to_string()
    };
    let suit = catalogue()
        .suit_ids
        .get(&key)
        .ok_or_else(|| VariantError::UnknownSuit(key.clone()))?;
    Ok(if reversed {
        format!("{} Reversed", suit.name)
    } else {
        suit.name.clone()
    })
}

/// The rules of the variant `recipe` describes, named `name`.
pub fn entry(recipe: &str, name: &str) -> Result<VariantJson, VariantError> {
    let invalid = |problem: String| VariantError::InvalidRecipe {
        recipe: recipe.to_string(),
        problem,
    };
    let mut tokens = recipe.split('_');
    let suit_tokens: Vec<&str> = tokens.next().unwrap_or_default().split('-').collect();
    let mut suits = Vec::with_capacity(suit_tokens.len());
    for (index, token) in suit_tokens.iter().enumerate() {
        let id = token.split('.').next().unwrap_or_default();
        if suit_tokens[..index]
            .iter()
            .any(|other| other.split('.').next() == Some(id))
        {
            return Err(invalid(format!("the suit {id:?} is there twice")));
        }
        suits.push(suit_name(token, &invalid)?);
    }

    let mut json = VariantJson {
        recipe: recipe.to_string(),
        name: name.to_string(),
        ..VariantJson::default()
    };
    let mut removed_clue_ranks = Vec::new();
    let mut flags: Vec<&str> = Vec::new();
    for token in tokens {
        let digits = token.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            if flags.contains(&token) {
                return Err(invalid(format!("the flag {token:?} is there twice")));
            }
            flags.push(token);
            continue;
        }
        let (digits, code) = token.split_at(digits);
        let rank: u8 = match digits.parse() {
            Ok(rank) if (MIN_RANK..=MAX_RANK).contains(&rank) && !digits.starts_with('0') => rank,
            _ => return Err(invalid(format!("{token:?} has no rank from 1 to 5"))),
        };
        match code {
            "crit" => json.critical_ranks.push(rank),
            "abundant" => json.abundant_ranks.push(rank),
            "scarce" if rank == MIN_RANK && !json.scarce_ones => json.scarce_ones = true,
            _ => {
                if json.special_rank(rank).is_some() {
                    return Err(invalid(format!("rank {rank} has two special rules")));
                }
                let special = if code == "de" {
                    SpecialRankJson {
                        rank,
                        deceptive: true,
                        ..SpecialRankJson::default()
                    }
                } else {
                    let touch = special_touch(code)
                        .ok_or_else(|| invalid(format!("unknown rank modifier {token:?}")))?;
                    SpecialRankJson {
                        rank,
                        all_clue_colors: touch.all_clue_colors,
                        all_clue_ranks: touch.all_clue_ranks,
                        no_clue_colors: touch.no_clue_colors,
                        no_clue_ranks: touch.no_clue_ranks,
                        deceptive: false,
                    }
                };
                if special.deceptive || special.all_clue_ranks || special.no_clue_ranks {
                    removed_clue_ranks.push(rank);
                }
                json.special_ranks.push(special);
            }
        }
    }
    json.special_ranks.sort_by_key(|s| s.rank);
    json.critical_ranks.sort_unstable();
    json.abundant_ranks.sort_unstable();

    let mut number_mute = false;
    for &flag in &flags {
        match flag {
            "starved" => json.clue_starved = true,
            "cb" => json.color_clues_touch_nothing = true,
            "nb" => json.rank_clues_touch_nothing = true,
            "cm" => json.clue_colors = Some(Vec::new()),
            "nm" => number_mute = true,
            "alt" => json.alternating_clues = true,
            "cowpig" => json.cow_and_pig = true,
            "duck" => json.duck = true,
            "oe" => json.odds_and_evens = true,
            "syn" => json.synesthesia = true,
            "updown" => json.up_or_down = true,
            "hole" => json.throw_it_in_a_hole = true,
            "funnels" => json.funnels = true,
            "chimneys" => json.chimneys = true,
            "sudoku" => {
                json.sudoku = true;
                if suits.len() > MAX_RANK as usize {
                    return Err(invalid(
                        "Sudoku cannot have more than 5 suits, one rank for each".into(),
                    ));
                }
                if suits.len() != MAX_RANK as usize {
                    json.stack_size = Some(suits.len() as u8);
                }
            }
            _ => return Err(invalid(format!("unknown modifier {flag:?}"))),
        }
    }

    let top_rank = if json.sudoku {
        (suits.len() as u8).min(MAX_RANK)
    } else {
        MAX_RANK
    };
    let clue_ranks: Vec<u8> = if number_mute || json.synesthesia {
        Vec::new()
    } else if json.odds_and_evens {
        ODD_AND_EVEN_CLUES.to_vec()
    } else {
        let ranks: Vec<u8> = (MIN_RANK..=top_rank)
            .filter(|rank| !removed_clue_ranks.contains(rank))
            .collect();
        if ranks.is_empty() {
            return Err(invalid("the special ranks remove every rank clue".into()));
        }
        ranks
    };
    if clue_ranks != USUAL_RANKS {
        json.clue_ranks = Some(clue_ranks);
    }
    json.suits = suits;
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suits_and_flags() {
        let json = entry("r-y-g-b-p-ra.dark-bk", "x").unwrap();
        assert_eq!(
            json.suits,
            [
                "Red",
                "Yellow",
                "Green",
                "Blue",
                "Purple",
                "Dark Rainbow",
                "Black"
            ]
        );
        let json = entry("r-y-g-b-p.rev", "x").unwrap();
        assert_eq!(json.suits[4], "Purple Reversed");
        assert!(entry("r-y-g-b-p_cb_nb_alt", "x").is_ok_and(|j| {
            j.color_clues_touch_nothing && j.rank_clues_touch_nothing && j.alternating_clues
        }));
        assert_eq!(
            entry("r-y-g-b-p_cm", "x").unwrap().clue_colors,
            Some(vec![])
        );
        assert_eq!(entry("r-y-g-b-p_nm", "x").unwrap().clue_ranks, Some(vec![]));
        assert_eq!(
            entry("r-y-g-b-p_oe", "x").unwrap().clue_ranks,
            Some(vec![1, 2])
        );
        let sudoku = entry("r-y-g-b_sudoku", "x").unwrap();
        assert_eq!(
            (sudoku.stack_size, sudoku.clue_ranks),
            (Some(4), Some(vec![1, 2, 3, 4]))
        );
    }

    #[test]
    fn rank_modifiers() {
        let json = entry("r-y-g-b-p_1pi_3de_5ra_2crit_4crit_1abundant_1scarce", "x").unwrap();
        let ranks: Vec<u8> = json.special_ranks.iter().map(|s| s.rank).collect();
        assert_eq!(ranks, [1, 3, 5]);
        assert!(json.special_ranks[0].all_clue_ranks);
        assert!(json.special_ranks[1].deceptive);
        assert!(json.special_ranks[2].all_clue_colors);
        assert_eq!(
            json.clue_ranks,
            Some(vec![2, 4, 5]),
            "pink and deceptive remove clues"
        );
        assert_eq!(json.critical_ranks, [2, 4]);
        assert_eq!(json.abundant_ranks, [1]);
        assert!(json.scarce_ones);
    }

    #[test]
    fn rejects_malformed_recipes() {
        for recipe in [
            "",
            "r--y",
            "r-y_",
            "R-Y",
            "r+y",
            "r-y_tb",
            "r-y.bright",
            "r-y_6pi",
            "r-y_0pi",
            "r-y_1",
            "r-y_2scarce",
            "r-y_1pi_1ra",
            "r-y-r",
            "r-y_cb_cb",
            "r-y-uk",
            "r-y_1bk",
        ] {
            assert!(entry(recipe, "x").is_err(), "{recipe} was accepted");
        }
    }
}
