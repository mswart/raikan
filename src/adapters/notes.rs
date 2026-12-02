//! Card notes for hanab.live: what the bot knows about each touched card, as a history
//! `t3: [r1,y1] | t7: [r1]`.
//!
//! Each entry is stamped with the turn (hanab.live's 1-based action number) whose action
//! changed it: the first entry is when the card first carried knowledge (clued, finessed,
//! chop moved or known trash), later entries are updates. hanab.live reads only the text
//! after the last `|`, so the card face always shows the latest entry. Inside an entry,
//! keywords are bracketed (`[cm]`, `[f]`, `[kt]`) and the identities come last, as the
//! client's note parser needs them; the `tN:` prefix outside the brackets is ignored by it.
//!
//! Teammates' cards carry what the holder knows about them, as the bot models it, not their
//! true identity.

use crate::conventions::{CardNote, View};
use crate::domain::{CardId, IdentitySet, MAX_CARDS};
use crate::variants::{START_RANK, Variant, catalogue::catalogue};

/// The server keeps at most this many characters of a note.
pub const MAX_NOTE_LENGTH: usize = 300;

/// Larger identity sets are left out of a note: they say little and cost space.
const MAX_LISTED_IDENTITIES: usize = 6;

/// Marks the dropped middle of a history that outgrew [`MAX_NOTE_LENGTH`].
const ELISION: &str = "...";

/// The one-letter words hanab.live's note parser reserves (`ALL_RESERVED_NOTES`): never a
/// suit letter.
const RESERVED_LETTERS: &[&str] = &["f", "x"];

/// The note history of every card, for one viewer.
pub struct NoteLog {
    abbreviations: Vec<String>,
    cards: Vec<CardLog>,
}

#[derive(Clone, Default)]
struct CardLog {
    /// The latest entry, without its turn.
    last: Option<String>,
    entries: Vec<(i16, String)>,
}

impl NoteLog {
    pub fn new(variant: &Variant) -> Self {
        Self {
            abbreviations: note_abbreviations(variant),
            cards: vec![CardLog::default(); MAX_CARDS],
        }
    }

    /// Record the knowledge about every card in a hand after `view`'s last action. Returns
    /// the cards whose note changed, with their full note text.
    pub fn update(&mut self, view: &View) -> Vec<(CardId, String)> {
        let mut changed = Vec::new();
        for holder in view.state.seats() {
            let holder_view = (holder != view.me)
                .then(|| view.seat_view(holder))
                .flatten()
                .unwrap_or(view);
            for &card in view.state.hand(holder) {
                let entry = self.entry(&view.variant, holder_view.note(card));
                let log = &mut self.cards[card.index()];
                let entry = match entry {
                    Some(entry) => entry,
                    // knowledge the card had is gone: say so instead of keeping a stale note
                    None if log.last.is_some() => "[?]".to_string(),
                    None => continue,
                };
                if log.last.as_ref() == Some(&entry) {
                    continue;
                }
                log.last = Some(entry.clone());
                match log.entries.last_mut() {
                    // a second change within the same turn replaces the first
                    Some((turn, text)) if *turn == view.turn => *text = entry,
                    _ => log.entries.push((view.turn, entry)),
                }
                changed.push((card, self.text(card)));
            }
        }
        changed
    }

    /// The note of `card`: its entries joined by ` | `, the oldest middle ones dropped when
    /// the whole would not fit [`MAX_NOTE_LENGTH`]. Empty when it never carried knowledge.
    pub fn text(&self, card: CardId) -> String {
        let entries: Vec<String> = self.cards[card.index()]
            .entries
            .iter()
            .map(|(turn, text)| format!("t{turn}: {text}"))
            .collect();
        let full = entries.join(" | ");
        if full.len() <= MAX_NOTE_LENGTH || entries.len() < 2 {
            return full;
        }
        // keep the first entry and as many of the latest as fit
        let mut kept = Vec::new();
        let mut len = entries[0].len() + 2 * " | ".len() + ELISION.len();
        for entry in entries[1..].iter().rev() {
            if len + entry.len() + " | ".len() > MAX_NOTE_LENGTH && !kept.is_empty() {
                break;
            }
            len += entry.len() + " | ".len();
            kept.push(entry.as_str());
        }
        kept.reverse();
        format!("{} | {ELISION} | {}", entries[0], kept.join(" | "))
    }

    /// One entry for a card's knowledge, or `None` while it carries none worth a note.
    fn entry(&self, variant: &Variant, note: &CardNote) -> Option<String> {
        if note.trash {
            return Some("[kt]".to_string());
        }
        if !note.touched() {
            return None;
        }
        let mut parts = Vec::new();
        if note.chop_moved {
            parts.push("[cm]".to_string());
        }
        if note.promised.is_some() && !note.clued {
            parts.push("[f]".to_string());
        }
        let identities = note.belief.soft;
        if !identities.is_empty()
            && identities != variant.all_identities()
            && identities.len() <= MAX_LISTED_IDENTITIES
        {
            parts.push(format!("[{}]", self.identities(variant, identities)));
        }
        if parts.is_empty() {
            // clued, but too many identities to list
            parts.push("[cl]".to_string());
        }
        Some(parts.join(" "))
    }

    fn identities(&self, variant: &Variant, set: IdentitySet) -> String {
        set.iter()
            .map(|identity| {
                let suit = &self.abbreviations[variant.suit_of(identity)];
                match variant.rank_of(identity) {
                    START_RANK => format!("{suit}s"),
                    rank => format!("{suit}{rank}"),
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// The suit letters hanab.live's note parser reads in `variant`: the suit's abbreviation,
/// else that of the color of the same name (black `k`, pink `i`, brown `n`), else its first
/// letter; a letter an earlier suit took is replaced by the next unused letter of the suit's
/// name (`getUppercaseSuitAbbreviationsForVariant`).
pub fn note_abbreviations(variant: &Variant) -> Vec<String> {
    let mut used: Vec<String> = Vec::new();
    for suit in &variant.suits {
        let base = suit.name.strip_suffix(" Reversed").unwrap_or(&suit.name);
        let json = catalogue().suits.get(base);
        let display = json
            .and_then(|s| s.display_name.clone())
            .unwrap_or_else(|| suit.name.clone());
        let preferred = json
            .and_then(|s| s.abbreviation.clone())
            .unwrap_or_else(|| {
                match base {
                    "Black" => "k",
                    "Pink" => "i",
                    "Brown" => "n",
                    _ => &base[..base.chars().next().map_or(0, char::len_utf8)],
                }
                .to_string()
            })
            .to_lowercase();
        let letter = if used.contains(&preferred) {
            display
                .strip_prefix("Dark ")
                .unwrap_or(&display)
                .chars()
                .filter(|c| *c != ' ')
                .map(|c| c.to_lowercase().to_string())
                .find(|c| !used.contains(c) && !RESERVED_LETTERS.contains(&c.as_str()))
                .unwrap_or(preferred)
        } else {
            preferred
        };
        used.push(letter);
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abbreviations_follow_hanab_live() {
        let letters = |name: &str| note_abbreviations(&Variant::by_name(name).unwrap());
        assert_eq!(letters("No Variant"), ["r", "y", "g", "b", "p"]);
        assert_eq!(letters("Black (6 Suits)"), ["r", "y", "g", "b", "p", "k"]);
        assert_eq!(letters("Pink (5 Suits)"), ["r", "y", "g", "b", "i"]);
        assert_eq!(letters("Rainbow (6 Suits)")[5], "m");
    }

    fn log_with(entries: &[(i16, &str)]) -> NoteLog {
        let mut log = NoteLog::new(&Variant::by_name("No Variant").unwrap());
        log.cards[3].entries = entries.iter().map(|&(t, e)| (t, e.to_string())).collect();
        log
    }

    #[test]
    fn entries_are_joined_with_their_turns() {
        let log = log_with(&[(2, "[r1,y1]"), (5, "[r1]")]);
        assert_eq!(log.text(CardId(3)), "t2: [r1,y1] | t5: [r1]");
        assert_eq!(log.text(CardId(4)), "");
    }

    #[test]
    fn a_long_history_keeps_the_first_and_latest_entries() {
        let entries: Vec<(i16, String)> =
            (1..60).map(|t| (t, format!("[r{}]", 1 + t % 5))).collect();
        let borrowed: Vec<(i16, &str)> = entries.iter().map(|(t, e)| (*t, e.as_str())).collect();
        let text = log_with(&borrowed).text(CardId(3));
        assert!(text.len() <= MAX_NOTE_LENGTH, "{} chars", text.len());
        assert!(text.starts_with("t1: [r2] | ... | "), "{text}");
        assert!(text.ends_with("t59: [r5]"), "{text}");
    }
}
