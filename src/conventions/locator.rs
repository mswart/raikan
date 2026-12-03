//! Locator: finds the connecting cards of a play clue (queued, known, prompt, finesse by
//! seat with layers, own queued cards, self-prompt, self-finesse).

use smallvec::SmallVec;

use super::profile::Rule;
use super::records::{Hypothesis, Step, StepKind, Tier};
use super::view::{Clued, PlayState, View};
use crate::domain::{CardId, CardSet, ClueId, Identity, Seat, SeatSet};

/// Which of the receiver's own cards a reading may use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FirstAction {
    NonSelf,
    SelfPrompt,
    SelfFinesse,
}

/// The clue being read, as far as connections depend on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ClueContext {
    pub clue: Option<ClueId>,
    /// Free Choice (rainbow): the giver could have used another colour touching exactly the
    /// same cards, so a prompt of a multi-colour card must match the clue's colour; a
    /// non-matching colour asks for a finesse instead.
    pub matching: bool,
}

#[derive(Clone, Debug)]
pub(super) struct PlayEvaluation {
    giver: Seat,
    receiver: Seat,
    focus: CardId,
    identity: Identity,
    pub steps: SmallVec<[Step; 5]>,
    tier: Tier,
    marked: CardSet,
    excluded_finesses: SeatSet,
    context: ClueContext,
}

impl PlayEvaluation {
    fn add_step(
        &mut self,
        view: &View,
        identity: Identity,
        holder: Seat,
        card: CardId,
        kind: StepKind,
    ) {
        let fallback = (kind == StepKind::Prompt)
            .then(|| {
                view.newest_first(holder)
                    .find(|&(_, c)| {
                        let note = view.note(c);
                        !note.touched() && !self.marked.contains(c)
                    })
                    .map(|(_, c)| c)
            })
            .flatten();
        let known_play = kind == StepKind::Prompt && {
            let note = view.note(card);
            note.play || note.delayed > 0
        };
        self.steps.push(Step {
            identity,
            holder,
            kind,
            card,
            fallback,
            layers: 0,
            done: false,
            known_play,
            interchangeable: false,
        });
    }

    pub(super) fn into_hypothesis(mut self, view: &View) -> Hypothesis {
        self.steps
            .sort_by_key(|step| view.variant.rank_of(step.identity));
        Hypothesis {
            focus_identity: self.identity,
            steps: self.steps,
            tier: self.tier,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn test(
        view: &View,
        identity: Identity,
        giver: Seat,
        receiver: Seat,
        focus: CardId,
        premarked: CardSet,
        first_action: FirstAction,
        excluded_finesses: SeatSet,
        context: ClueContext,
    ) -> Option<Self> {
        let mut evaluation = Self {
            giver,
            receiver,
            focus,
            identity,
            steps: SmallVec::new(),
            tier: Tier::Direct,
            marked: CardSet::EMPTY,
            excluded_finesses,
            context,
        };
        evaluation
            .resolve(view, premarked, first_action)
            .then_some(evaluation)
    }

    /// A bluff reading (level 11): the bluff seat `seat` blind-plays `card`, its finesse
    /// position, standing in for the next card of the focus suit; every other connecting
    /// card is already clued or queued, so the focus is one-away from playable through
    /// clued cards. Observers who see `card` need it to be playable and not the card it
    /// stands in for (that would be a finesse).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn test_bluff(
        view: &View,
        identity: Identity,
        giver: Seat,
        receiver: Seat,
        focus: CardId,
        premarked: CardSet,
        seat: Seat,
        card: CardId,
        context: ClueContext,
    ) -> Option<Self> {
        let mut evaluation = Self {
            giver,
            receiver,
            focus,
            identity,
            steps: SmallVec::new(),
            tier: if seat == receiver {
                Tier::SelfFinesse
            } else {
                Tier::Direct
            },
            marked: CardSet::EMPTY,
            excluded_finesses: SeatSet::EMPTY,
            context,
        };
        evaluation
            .resolve_bluff(view, premarked, seat, card)
            .then_some(evaluation)
    }

    fn resolve_bluff(&mut self, view: &View, premarked: CardSet, seat: Seat, card: CardId) -> bool {
        if !matches!(
            view.play_state(self.identity),
            PlayState::Normal | PlayState::Critical
        ) {
            return false;
        }
        self.marked = premarked;
        self.marked.insert(self.focus);
        self.marked.insert(card);
        self.add_step(
            view,
            self.identity,
            self.receiver,
            self.focus,
            StepKind::Focus,
        );
        let playable = view.playable_set();
        let suit = view.variant.suit_of(self.identity);
        let mut bluffed = false;
        for rank in 1..view.variant.rank_of(self.identity) {
            let previous = view.variant.identity(suit, rank);
            if view.play_state(previous) == PlayState::Trash {
                continue;
            }
            let steps = self.steps.len();
            let known = self.known_connection(view, previous, FirstAction::NonSelf);
            // Behind the bluffed card, our own clued card may be the connection: nothing is
            // played, the bluff only identifies it (Bluffs Through Already-Clued Cards).
            let own = if bluffed {
                FirstAction::SelfPrompt
            } else {
                FirstAction::NonSelf
            };
            let connected = match known {
                Some(found) => found,
                None => self.own_connection(view, previous, own),
            };
            if !bluffed {
                // The bluff stands in for the next card of the suit, which nobody holds
                // clued or queued (a prompt would take precedence: bluff prompts are
                // illegal; a copy clued in the giver's hand makes it a certain finesse),
                // not even possibly in the bluff seat's own clued cards.
                if known.is_some()
                    || view.info[previous.index()].clued.is_some()
                    || connected
                    || self.steps.len() != steps
                    || !playable.contains(previous)
                    || view
                        .identity(card)
                        .is_some_and(|i| i == previous || !playable.contains(i))
                    || (seat == view.me
                        && view.state.hand(seat).iter().any(|&c| {
                            let note = view.note(c);
                            !self.marked.contains(c) && note.clued && note.belief.contains(previous)
                        }))
                {
                    return false;
                }
                self.add_step(view, previous, seat, card, StepKind::Bluff);
                bluffed = true;
                continue;
            }
            // Further connecting cards are already clued: the bluff gives them information.
            // The bluff seat itself is not prompted (a bluff must not look like a prompt).
            if !connected
                || self.steps[steps..]
                    .iter()
                    .any(|step| step.holder == seat || step.kind.is_blind())
            {
                return false;
            }
        }
        bluffed
    }

    /// A connecting card for `previous` that needs no blind play, outside our own hand:
    /// one an earlier clue queued, one everybody knows, or a clued card its holder can be
    /// prompted on. `Some(false)`: the reading fails; `None`: none found.
    fn known_connection(
        &mut self,
        view: &View,
        previous: Identity,
        allowed: FirstAction,
    ) -> Option<bool> {
        let me = view.me;
        let n = view.num_seats();
        // An earlier clue may already reserve this connecting card, even while its other
        // meanings remain unresolved.
        let queued = (0..n).map(|offset| me.after(offset, n)).find_map(|holder| {
            view.state
                .hand(holder)
                .iter()
                .rev()
                .copied()
                .find(|&c| {
                    let note = view.note(c);
                    note.promised.is_some()
                        && !self.marked.contains(c)
                        && note.belief.contains(previous)
                        && if holder == me {
                            note.belief.size() == 1
                        } else {
                            view.identity(c) == Some(previous)
                        }
                })
                .map(|c| (holder, c))
        });
        if let Some((holder, card)) = queued {
            self.marked.insert(card);
            self.add_step(view, previous, holder, card, StepKind::Queued);
            return Some(true);
        }
        let info = view.info[previous.index()];
        // Everybody knows where it is.
        if info.clued == Some(Clued::Everyone) {
            if let Some((holder, card)) = info.locked
                && view.state.hand(holder).contains(&card)
            {
                let note = view.note(card);
                let kind = if note.play || note.delayed > 0 {
                    StepKind::Queued
                } else {
                    StepKind::Prompt
                };
                self.add_step(view, previous, holder, card, kind);
            }
            return Some(true);
        }
        // Clued, but its holder does not know for sure.
        if let Some(Clued::Holder(holder)) = info.clued {
            match self.find_clued_card(view, holder, previous, allowed) {
                Some(true) => return Some(true),
                Some(false) => return Some(false),
                None => {}
            }
        }
        // A clued card this view sees but cannot identify (the root's own card in a kept
        // seat view, known only by its hint) may be the connecting card: the seat sees
        // it. Already queued to play (one of several clued 1s), the connection waits on
        // that play; of several such cards the hint cannot tell which, so the next to play
        // stands in for it.
        if info.clued.is_none()
            && let Some((holder, cards)) = view.others().find_map(|holder| {
                let cards: SmallVec<[CardId; 6]> = view
                    .newest_first(holder)
                    .map(|(_, c)| c)
                    .filter(|&c| {
                        let note = view.note(c);
                        !self.marked.contains(c)
                            && note.clued
                            && view.identity(c).is_none()
                            && view.may_be(c, previous)
                            && note.play
                    })
                    .collect();
                (!cards.is_empty()).then_some((holder, cards))
            })
        {
            let card = cards
                .iter()
                .copied()
                .min_by_key(|&c| view.one_order(holder, c))
                .expect("non-empty");
            self.marked.insert(card);
            self.add_step(view, previous, holder, card, StepKind::Queued);
            self.steps.last_mut().expect("just added").interchangeable = cards.len() > 1;
            return Some(true);
        }
        // Otherwise the seat prompts it before looking for a finesse.
        if info.clued.is_none()
            && view.rule(Rule::Prompt)
            && let Some((holder, card)) = view.others().find_map(|holder| {
                self.pick_prompt(view, holder, previous, |c| {
                    let note = view.note(c);
                    !self.marked.contains(c)
                        && note.clued
                        && view.identity(c).is_none()
                        && view.may_be(c, previous)
                        && !note.play
                        && note.delayed == 0
                })
                .map(|card| (holder, card))
            })
        {
            self.marked.insert(card);
            self.add_step(view, previous, holder, card, StepKind::Prompt);
            return Some(true);
        }
        None
    }

    /// A connecting card for `previous` in our own hand that needs no blind play: a queued
    /// clued card, or one we know (a prompt).
    fn own_connection(&mut self, view: &View, previous: Identity, allowed: FirstAction) -> bool {
        let me = view.me;
        // Queued in our own hand. A delayed card that is only possibly `previous` is not
        // queued as it: a prompt goes to the newest clued card that could be it.
        let ones = view.variant.rank_identities(1);
        let queued_own: SmallVec<[(u8, CardId); 6]> = view
            .newest_first(me)
            .filter(|&(_, c)| {
                let note = view.note(c);
                !self.marked.contains(c)
                    && (note.clued || note.promised.is_some())
                    && note.belief.contains(previous)
                    && (self.giver != me || note.belief.size() == 1)
                    && (note.play || (note.delayed > 0 && note.belief.size() == 1))
            })
            .collect();
        let unknown_one = |c: CardId| {
            ones.contains(previous)
                && view.note(c).belief.soft.is_subset(ones)
                && view.note(c).belief.size() > 1
        };
        if let Some(&(_, card)) = queued_own.iter().min_by_key(|&&(pos, c)| {
            if ones.contains(previous) && view.note(c).belief.soft.is_subset(ones) {
                view.one_order(me, c)
            } else {
                (0, pos)
            }
        }) {
            // Of several unknown clued 1s, the next to play stands in for the connection;
            // which of them it is stays open.
            let interchangeable = unknown_one(card)
                && queued_own
                    .iter()
                    .any(|&(_, other)| other != card && unknown_one(other));
            self.marked.insert(card);
            self.add_step(view, previous, me, card, StepKind::Queued);
            self.steps.last_mut().expect("just added").interchangeable = interchangeable;
            return true;
        }
        if allowed != FirstAction::NonSelf {
            if view.rule(Rule::Prompt)
                && let Some(card) = self.pick_prompt(view, me, previous, |card| {
                    let note = view.note(card);
                    (self.giver != me || note.belief.size() == 1)
                        && note.clued
                        && !self.marked.contains(card)
                        && note.belief.contains(previous)
                })
            {
                self.marked.insert(card);
                self.add_step(view, previous, me, card, StepKind::Prompt);
                return true;
            }
            return false;
        }
        for (_, card) in view.newest_first(me) {
            let note = view.note(card);
            if self.marked.contains(card)
                || note.belief.size() != 1
                || !note.belief.contains(previous)
                || (note.clued && !self.prompt_matches(view, card, previous))
            {
                continue;
            }
            self.marked.insert(card);
            let kind = if note.clued {
                StepKind::Prompt
            } else {
                StepKind::Finesse
            };
            self.add_step(view, previous, me, card, kind);
            return true;
        }
        false
    }

    /// Whether `card` may be prompted as `previous` under the Free Choice rule.
    fn prompt_matches(&self, view: &View, card: CardId, previous: Identity) -> bool {
        match self.context.clue {
            Some(clue) if self.context.matching => {
                !view
                    .variant
                    .is_multi_color_suit(view.variant.suit_of(previous))
                    || view.public.touched_by(card) & (1 << clue.0) != 0
            }
            _ => true,
        }
    }

    /// The card of `holder` a prompt for `previous` applies to: the newest candidate, or in
    /// multi-colour variants the one with the most positive clue information (fewest
    /// identities allowed by positive clues; negative information is ignored).
    fn pick_prompt(
        &self,
        view: &View,
        holder: Seat,
        previous: Identity,
        candidate: impl Fn(CardId) -> bool,
    ) -> Option<CardId> {
        let candidates = view
            .newest_first(holder)
            .filter(|&(_, c)| candidate(c) && self.prompt_matches(view, c, previous));
        if view.rule(Rule::MultiColorPrompt) {
            candidates
                .min_by_key(|&(pos, c)| (view.public.positive(c).len(), pos))
                .map(|(_, c)| c)
        } else {
            candidates.map(|(_, c)| c).next()
        }
    }

    /// Look for a card already clued in `holder`'s hand. `None`: not found but the giver
    /// cannot see it (assume a duplicate); `Some(false)`: the reading fails.
    fn find_clued_card(
        &mut self,
        view: &View,
        holder: Seat,
        previous: Identity,
        allowed: FirstAction,
    ) -> Option<bool> {
        let prompts = view.rule(Rule::Prompt);
        if let Some((_, card)) = view.newest_first(holder).find(|&(_, c)| {
            let note = view.note(c);
            !self.marked.contains(c)
                && (note.clued || note.promised.is_some())
                && view.identity(c) == Some(previous)
                && (note.play || note.delayed > 0)
        }) {
            self.marked.insert(card);
            self.add_step(view, previous, holder, card, StepKind::Queued);
            return Some(true);
        }
        let known_prompt = |this: &Self| {
            this.pick_prompt(view, holder, previous, |c| {
                let note = view.note(c);
                !this.marked.contains(c)
                    && note.clued
                    && note.belief.contains(previous)
                    && note.belief.size() == 1
                    && !note.play
                    && note.delayed == 0
            })
        };
        if holder == self.giver {
            if prompts && let Some(card) = known_prompt(self) {
                self.marked.insert(card);
                self.add_step(view, previous, holder, card, StepKind::Prompt);
                return Some(true);
            }
            return None;
        }
        if holder == self.receiver && allowed == FirstAction::NonSelf {
            if prompts && let Some(card) = known_prompt(self) {
                self.marked.insert(card);
                self.add_step(view, previous, holder, card, StepKind::Prompt);
                return Some(true);
            }
            return Some(false);
        }
        if prompts
            && let Some(card) = self.pick_prompt(view, holder, previous, |c| {
                let note = view.note(c);
                !self.marked.contains(c)
                    && note.clued
                    && note.belief.contains(previous)
                    && !note.play
                    && note.delayed == 0
            })
        {
            self.marked.insert(card);
            self.add_step(view, previous, holder, card, StepKind::Prompt);
            return Some(true);
        }
        Some(false)
    }

    fn resolve(&mut self, view: &View, premarked: CardSet, first_action: FirstAction) -> bool {
        self.tier = match first_action {
            FirstAction::NonSelf => Tier::Direct,
            FirstAction::SelfPrompt => Tier::SelfPrompt,
            FirstAction::SelfFinesse => Tier::SelfFinesse,
        };
        self.marked = premarked;
        self.marked.insert(self.focus);
        self.add_step(
            view,
            self.identity,
            self.receiver,
            self.focus,
            StepKind::Focus,
        );
        let mut allowed = first_action;
        match view.play_state(self.identity) {
            PlayState::Playable | PlayState::CriticalPlayable => return true,
            PlayState::Trash | PlayState::Dead => return false,
            _ => {}
        }
        let me = view.me;
        let n = view.num_seats();
        let suit = view.variant.suit_of(self.identity);
        let finesses = view.rule(Rule::Finesse);
        let layered = view.rule(Rule::LayeredFinesse);
        let prompts = view.rule(Rule::Prompt);
        'rank_loop: for rank in 1..view.variant.rank_of(self.identity) {
            let previous = view.variant.identity(suit, rank);
            if view.play_state(previous) == PlayState::Trash {
                continue;
            }
            match self.known_connection(view, previous, allowed) {
                Some(true) => continue,
                Some(false) => return false,
                None => {}
            }
            // Finesse positions, from the seat before us backwards.
            if finesses {
                for offset in (1..n).rev() {
                    let seat = me.after(offset, n);
                    if seat == self.giver || self.excluded_finesses.contains(seat) {
                        // a giver does not know their own hand, so cannot target it
                        continue;
                    }
                    if seat == self.receiver && allowed != FirstAction::SelfFinesse {
                        continue;
                    }
                    let blocking_prompt = prompts
                        .then(|| {
                            self.pick_prompt(view, seat, previous, |c| {
                                let note = view.note(c);
                                !self.marked.contains(c)
                                    && note.clued
                                    && note.belief.contains(previous)
                                    && !view.identity(c).is_some_and(|i| {
                                        matches!(
                                            view.play_state(i),
                                            PlayState::Playable | PlayState::CriticalPlayable
                                        )
                                    })
                            })
                        })
                        .flatten();
                    let mut layers = 0;
                    let mut layer_identities: SmallVec<[Identity; 5]> = SmallVec::new();
                    let mut layer_cards: SmallVec<[CardId; 5]> = SmallVec::new();
                    for (_, card) in view.newest_first(seat) {
                        let note = view.note(card);
                        if note.touched() || self.marked.contains(card) {
                            continue;
                        }
                        let identity = view.identity(card);
                        if !view.may_be(card, previous) {
                            if let Some(identity) = identity
                                && layered
                                && view.playable_set().contains(identity)
                                && view.info[identity.index()].clued.is_none()
                                && !view
                                    .state
                                    .seats()
                                    .flat_map(|s| view.state.hand(s).iter().copied())
                                    .any(|other| {
                                        other != card
                                            && (view.note(other).clued
                                                || view.note(other).promised.is_some())
                                            && view.identity(other) == Some(identity)
                                    })
                                && !self.steps.iter().any(|step| {
                                    step.kind != StepKind::Focus && step.identity == identity
                                })
                                && !layer_identities.contains(&identity)
                            {
                                layers += 1;
                                layer_identities.push(identity);
                                layer_cards.push(card);
                                continue;
                            }
                            break;
                        }
                        if let Some(prompt) = blocking_prompt {
                            // Even a mistaken clue prompts the newest matching clued card
                            // first. Keep that meaning so everybody can recognise a wrong
                            // prompt.
                            self.marked.insert(prompt);
                            self.add_step(view, previous, seat, prompt, StepKind::Prompt);
                            self.marked.insert(card);
                            allowed = FirstAction::SelfFinesse;
                            continue 'rank_loop;
                        }
                        self.marked.insert(card);
                        for &layer in &layer_cards {
                            self.marked.insert(layer);
                        }
                        self.add_step(view, previous, seat, card, StepKind::Finesse);
                        self.steps.last_mut().expect("just added").layers = layers;
                        allowed = FirstAction::SelfFinesse;
                        continue 'rank_loop;
                    }
                }
            }
            if self.own_connection(view, previous, allowed) {
                continue;
            }
            if allowed == FirstAction::SelfFinesse
                && finesses
                && self.giver != me
                && !self.excluded_finesses.contains(me)
            {
                for (_, card) in view.newest_first(me) {
                    let note = view.note(card);
                    // Cards already promised to play (an earlier finesse) are not in finesse
                    // position any more.
                    if note.touched() || self.marked.contains(card) {
                        continue;
                    }
                    if !note.belief.contains(previous) {
                        break;
                    }
                    self.marked.insert(card);
                    self.add_step(view, previous, me, card, StepKind::Finesse);
                    continue 'rank_loop;
                }
            }
            return false;
        }
        true
    }
}
