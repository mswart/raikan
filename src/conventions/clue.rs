//! Clue reader: classifies a clue (fix, stall, re-touch, save, play) in precedence order and
//! records the readings of play clues.

use smallvec::SmallVec;

use super::locator::{ClueContext, FirstAction, PlayEvaluation};
use super::profile::Rule;
use super::records::{ClueRecord, Hypothesis, StepKind};
use super::rules::Fix;
use super::stall::StallKind;
use super::view::{Clued, View};
use crate::domain::{CardId, CardSet, ClueId, Identity, IdentitySet, Seat, SeatSet};
use crate::engine::Event;
use crate::variants::ClueValue;

impl View {
    /// Good touch for a newly clued card: it is none of the identities already clued
    /// elsewhere (except a resolved assignment to this very card).
    fn exclude_clued_elsewhere(&mut self, receiver: Seat, card: CardId) {
        self.exclude_clued_elsewhere_keeping(receiver, card, IdentitySet::EMPTY);
    }

    /// [`Self::exclude_clued_elsewhere`], keeping `keep` (distribution clues, level 8).
    pub(super) fn exclude_clued_elsewhere_keeping(
        &mut self,
        receiver: Seat,
        card: CardId,
        keep: IdentitySet,
    ) {
        for identity in self.variant.all_identities().iter() {
            let info = self.info[identity.index()];
            if info.clued.is_some()
                && !keep.contains(identity)
                && info.clued != Some(Clued::Holder(receiver))
                && info.locked != Some((receiver, card))
            {
                self.note_mut(card).remove(identity, true);
            }
        }
    }

    /// Remove `identity` from the clued cards of every seat except `giver` and `receiver`.
    fn exclude_from_third_parties(&mut self, giver: Seat, receiver: Seat, identity: Identity) {
        for seat in self.state.seats() {
            if seat == giver || seat == receiver {
                continue;
            }
            for &card in self.state.hand(seat) {
                if self.notes[card.index()].clued {
                    self.notes[card.index()].remove(identity, true);
                }
            }
        }
    }

    /// Process a clue. Returns the number of convention errors it makes (only meaningful
    /// when judging our own candidate clues).
    pub(super) fn clued(
        &mut self,
        giver: Seat,
        receiver: Seat,
        clue: ClueId,
        touched: CardSet,
        event: &Event,
    ) -> u8 {
        if touched.is_empty() {
            // A clue that touches nothing (Color Blind and similar variants) carries no
            // information and no convention meaning; it only passes the turn.
            self.push_snapshot();
            self.interpretations.on_non_play(giver);
            self.turn += 1;
            self.apply_public(event);
            self.refresh_derived();
            return 0;
        }
        self.last_rule = "L1.play-clue";
        let focus_before = self.clue_focus(receiver, touched);
        // For our own clues: how the receiver will read it, from its view before the clue.
        self.pending_receiver =
            (giver == self.me && receiver != self.me).then(|| Box::new(self.perspective(receiver)));
        let error = self.clued_inner(giver, receiver, clue, touched, event);
        self.pending_receiver = None;
        if self.trace.is_some() {
            let focus = self
                .interpretations
                .records
                .iter()
                .find(|r| r.turn == self.turn && r.receiver == receiver)
                .map(|r| r.focus)
                .or(focus_before)
                .map_or(0, |c| c.0);
            let readings = self
                .interpretations
                .records
                .iter()
                .filter(|r| r.turn == self.turn && r.receiver == receiver)
                .flat_map(|r| r.hypotheses.iter())
                .map(|h| crate::trace::ReadingTrace {
                    focus: self.variant.identity_name(h.focus_identity),
                    tier: format!("{:?}", h.tier),
                    steps: h
                        .steps
                        .iter()
                        .map(|s| {
                            format!(
                                "{}@#{} {:?}",
                                self.variant.identity_name(s.identity),
                                s.card.0,
                                s.kind
                            )
                        })
                        .collect(),
                })
                .collect();
            let entry = crate::trace::InterpretationTrace {
                kind: "interpretation",
                turn: self.turn,
                viewer: self.me.0,
                giver: giver.0,
                receiver: receiver.0,
                clue: self.variant.clue_name(clue),
                focus,
                rule: self.last_rule,
                readings,
                errors: error,
            };
            self.trace.push(entry);
        }
        error
    }

    #[allow(clippy::too_many_lines)]
    fn clued_inner(
        &mut self,
        giver: Seat,
        receiver: Seat,
        clue: ClueId,
        touched: CardSet,
        event: &Event,
    ) -> u8 {
        self.push_snapshot();
        let touch = self.variant.touch(clue);
        let old_chop = self.chop(receiver);
        let newly_clued = self.newly_touched(receiver, touched);
        let fix = self.fix_kind(receiver, clue, touched);
        let mut focus = self
            .clue_focus(receiver, touched)
            .expect("clues touch at least one card");
        if self.is_rank_clue(clue, 1) && self.rule(Rule::OnesOrder) {
            focus = old_chop
                .filter(|c| newly_clued.contains(*c))
                .or_else(|| self.first_one(receiver, touched))
                .expect("nonempty rank-1 clue");
            if fix.is_none() && old_chop == Some(focus) && newly_clued.contains(focus) {
                self.note_mut(focus).one_chop_focus = true;
            }
        }
        let mut save_options = IdentitySet::EMPTY;
        if old_chop == Some(focus)
            && newly_clued.contains(focus)
            && !self.loaded_play_clue(receiver, clue)
        {
            for identity in self.note(focus).belief.soft.iter() {
                if touch.contains(identity)
                    && self.can_save(giver, receiver, clue, touched, identity)
                {
                    save_options.insert(identity);
                }
            }
        }
        // Whether the clue may save the focus as this view sees it (third parties), judged
        // before the clue changes the notes.
        let focus_save_clue = self
            .identity(focus)
            .is_none_or(|i| self.save_clue_allowed(receiver, clue, touched, i));
        let stall = if fix.is_some() {
            None
        } else {
            self.stall_kind(giver, receiver, clue, touched)
        };
        // A 5 stall takes precedence over a 5's chop move; fixes over everything.
        let chop_move = if fix.is_none() && stall.is_none() {
            self.chop_move_clue(receiver, clue, touched)
        } else {
            None
        };
        let tempo_focus = (stall == Some(StallKind::Tempo))
            .then(|| self.stall_focus(receiver, touched))
            .flatten();
        if stall == Some(StallKind::Five) && self.context.early_game {
            self.context.early_five_stalled = true;
        }
        self.context.last_loss = None;
        self.context.must_clue = None;
        // Urgency Principle: a finessed player may defer the blind play once for a really
        // important clue: a save of the card on chop.
        let urgent = self.rule(Rule::Urgency)
            && fix.is_none()
            && !save_options.is_empty()
            && old_chop == Some(focus)
            && newly_clued.contains(focus)
            && !self.context.deferred.contains(giver)
            && {
                // A bluff cannot be deferred (Lie Principle): only finesses make it urgent.
                let mut probe = self.interpretations.clone();
                probe.end_bluffs(giver);
                probe.on_non_play(giver)
            };
        let skipped_finesse = giver == self.me
            && !urgent
            && self.state.hand(self.me).iter().any(|&c| {
                let note = self.note(c);
                note.promised.is_some() && note.play && !note.clued
            });
        if urgent {
            self.context.deferred.insert(giver);
            self.interpretations.end_bluffs(giver);
        } else {
            self.context.deferred.remove(giver);
            self.interpretations.on_non_play(giver);
        }
        let touched_cards: SmallVec<[CardId; 6]> = touched.iter().collect();
        self.interpretations.on_clue(&touched_cards);
        self.turn += 1;
        self.apply_public(event);
        self.refresh_derived();
        // A re-clue of a card already queued (playable now, or known and waiting on its
        // connections) gets nothing played that would not play anyway. Judged before the
        // clue completes the card's identity, which would lock it.
        let focus_queued = {
            let note = self.note(focus);
            !note.locked
                && !note.fixed
                && (note.play || (note.delayed > 0 && note.belief.size() == 1))
        };

        let mut error = if skipped_finesse { 2 } else { 0 };
        let playable = self.playable_set();
        let trash = self.trash_set();
        let hand: SmallVec<[CardId; 6]> = self.newest_first(receiver).map(|(_, c)| c).collect();
        for &card in &hand {
            let identity = self.identity(card);
            let note = self.note_mut(card);
            let old_size = note.belief.size();
            let previous_first = note.belief.soft.min();
            note.apply_clue(touch, touched.contains(card));
            if matches!(fix, Some(Fix::Literal(conflicts)) if conflicts.contains(card)) {
                note.belief.reset_soft();
                note.base.reset_soft();
                note.fixed = true;
                note.locked = false;
                note.stopped = false;
                if old_size == 1 {
                    self.info[previous_first.expect("size was tested").index()].clued = None;
                }
            }
            let note = self.note_mut(card);
            if touched.contains(card) {
                note.clued = true;
            }
            if let Some(single) = note.belief.identity() {
                if note.clued {
                    if !note.play {
                        note.locked = true;
                    }
                    if receiver == self.me || identity == Some(single) {
                        let info = &mut self.info[single.index()];
                        info.clued = Some(Clued::Everyone);
                        info.locked = Some((receiver, card));
                    }
                }
                let note = self.note_mut(card);
                note.update_attributes(playable, trash);
                // Knowing an unclued card's identity does not promise it will be kept; good
                // touch only reserves protected cards.
                if note.clued {
                    for &other in &hand {
                        if other != card && self.notes[other.index()].clued {
                            self.notes[other.index()].remove(single, true);
                        }
                    }
                }
            }
        }
        // A finesse on a card that the clue now rules out moves to a touched card (prompt).
        for record in &mut self.interpretations.records {
            for hypothesis in &mut record.hypotheses {
                let targets: SmallVec<[CardId; 5]> =
                    hypothesis.pending_steps().map(|s| s.card).collect();
                for step in hypothesis
                    .steps
                    .iter_mut()
                    .filter(|s| !s.done && s.kind == StepKind::Finesse && s.holder == receiver)
                {
                    if self.state.hand(receiver).contains(&step.card)
                        && !self.notes[step.card.index()]
                            .belief
                            .contains_hard(step.identity)
                        && let Some(&card) = hand.iter().find(|&&c| {
                            touched.contains(c)
                                && !targets.contains(&c)
                                && self.notes[c.index()].belief.contains_hard(step.identity)
                        })
                    {
                        step.card = card;
                        step.kind = StepKind::Prompt;
                        step.layers = 0;
                    }
                }
            }
        }
        {
            let state = &self.state;
            let notes = &self.notes;
            self.interpretations.retain_consistent(|step| {
                state.holder(step.card).is_some()
                    && notes[step.card.index()].belief.contains_hard(step.identity)
            });
        }
        if let Some(fix) = fix {
            match fix {
                Fix::Literal(conflicts) => {
                    self.interpretations
                        .retain_consistent(|step| !conflicts.contains(step.card));
                }
                Fix::Stop(card) => {
                    let options = self.stop_options(receiver, card);
                    let note = self.note_mut(card);
                    note.stopped = true;
                    note.fixed = true;
                    note.base = options;
                    self.interpretations
                        .retain_consistent(|step| step.card != card);
                }
            }
            // A correction never promises ancillary cards as new plays. Keep their literal
            // information and apply only ordinary good touch.
            for card in newly_clued.iter() {
                self.exclude_clued_elsewhere(receiver, card);
            }
            self.refresh_derived();
            self.refresh_clued_cards();
            self.last_rule = match fix {
                Fix::Literal(_) => "L3.fix",
                Fix::Stop(_) => "L3.stop",
            };
            return error;
        }
        self.refresh_derived();
        if stall.is_some() {
            // Tempo promises an immediate play of the focus only. Other stalls convey literal
            // information and good touch without a new chain.
            if let Some(focus) = tempo_focus {
                self.note_mut(focus).base.soft_limit(playable);
            }
            for card in newly_clued.iter() {
                if !self.note(card).locked {
                    self.exclude_clued_elsewhere(receiver, card);
                }
                if receiver != self.me
                    && let Some(identity) = self.identity(card)
                {
                    self.exclude_from_third_parties(giver, receiver, identity);
                }
            }
            self.refresh_derived();
            self.refresh_clued_cards();
            self.last_rule = match stall {
                Some(StallKind::Five) if self.context.early_game => "L2.five-stall",
                Some(StallKind::Five) => "L9.stall.five",
                Some(StallKind::Tempo) => "L9.stall.tempo",
                Some(StallKind::FillIn) => "L9.stall.fill-in",
                Some(StallKind::LockedSave) => "L9.stall.locked-save",
                Some(StallKind::EightClueSave) => "L9.stall.eight-clue-save",
                _ => "L9.stall.burn",
            };
            return error;
        }
        if let Some(chop_move) = chop_move {
            // The clue only protects other cards: the touched cards keep their literal
            // information (and good touch), nothing is promised to play.
            let mut moved = IdentitySet::EMPTY;
            for card in chop_move.cards.iter() {
                // Our own chop move must protect something worth keeping, once.
                if giver == self.me
                    && let Some(identity) = self.identity(card)
                {
                    let duplicate = moved.contains(identity)
                        || self.info[identity.index()].clued.is_some()
                        || self.state.seats().any(|seat| {
                            self.state.hand(seat).iter().any(|&other| {
                                other != card
                                    && self.note(other).chop_moved
                                    && self.identity(other) == Some(identity)
                            })
                        });
                    // A trash chop move must not replace a direct save clue: 5s are clued
                    // with 5, and a single chop card that a save clue could touch.
                    let direct_save = chop_move.rule == "L4.trash-chop-move"
                        && (self.variant.rank_of(identity) == self.variant.num_ranks
                            || (chop_move.cards.len() == 1
                                && self.variant.clue_ids().any(|save| {
                                    self.variant.touch(save).contains(identity)
                                        && self.can_save(
                                            giver,
                                            receiver,
                                            save,
                                            self.known_touches(receiver, save),
                                            identity,
                                        )
                                })));
                    if duplicate || direct_save || !self.worth_protecting(card) {
                        error += 2;
                    }
                    moved.insert(identity);
                }
                self.note_mut(card).chop_moved = true;
            }
            for card in newly_clued.iter() {
                if !self.note(card).locked {
                    self.exclude_clued_elsewhere(receiver, card);
                }
                if receiver != self.me
                    && let Some(identity) = self.identity(card)
                {
                    self.exclude_from_third_parties(giver, receiver, identity);
                }
            }
            self.refresh_derived();
            self.refresh_clued_cards();
            self.last_rule = chop_move.rule;
            return error;
        }
        if newly_clued.is_empty() {
            let queued_before = self.queued_clued_cards();
            let prompt_blocked = self.prompt_blocked(receiver, focus);
            let note = self.note_mut(focus);
            let burn = focus_queued;
            if burn {
                // useless re-clue
                error += 1;
            }
            note.play = true;
            error += self.resolve_play_clue(giver, receiver, focus, touched, clue, false);
            self.refresh_derived();
            self.refresh_clued_cards();
            self.last_rule = "L1.play-clue";
            if self.rule(Rule::ValuableTempoClue) && !burn {
                // A tempo clue is valuable when it gets two or more clued cards played,
                // when its focus (not a 5) could not have been prompted directly, or when
                // it unlocks a locked hand. Otherwise it also chop moves (level 6).
                let gained = (self.queued_clued_cards() - queued_before).len();
                let valuable = gained >= 2 || prompt_blocked || old_chop.is_none();
                self.last_rule = "L6.valuable-tempo-clue";
                if !valuable
                    && self.rule(Rule::TempoClueChopMove)
                    && self.chop_moves_allowed()
                    && let Some(chop) = old_chop
                {
                    if giver == self.me && !self.worth_protecting(chop) {
                        error += 2;
                    }
                    self.note_mut(chop).chop_moved = true;
                    self.refresh_derived();
                    self.last_rule = "L6.tempo-clue-chop-move";
                }
            }
            return error;
        }

        let rank_clue = matches!(self.variant.clue_value(clue), ClueValue::Rank(_));
        // The focus comes first, even when it is a re-touched card (as with 1s order).
        let order: SmallVec<[CardId; 6]> = std::iter::once(focus)
            .chain(
                self.newest_first(receiver)
                    .map(|(_, c)| c)
                    .filter(|&c| c != focus && newly_clued.contains(c)),
            )
            .collect();
        // Distribution clue (end-game): the focus may duplicate a playable card of a loaded
        // hand.
        let mut distribution = self.distribution_identities(receiver);
        // Sarcastic finesse (level 10): the focus may duplicate the giver's own clued card
        // that the giver does not know, when that identity still needs a connection.
        if self.rule(Rule::SarcasticFinesse) {
            for &card in self.state.hand(giver) {
                let note = self.note(card);
                if note.clued
                    && note.belief.size() > 1
                    && let Some(identity) = self.identity(card)
                    && !playable.contains(identity)
                {
                    distribution.insert(identity);
                }
            }
        }
        for card in order {
            let duplicate = (card == focus && save_options.is_empty() && rank_clue)
                .then(|| self.duplicated_play(giver, receiver, card, touched, clue))
                .flatten();
            if !self.note(card).locked {
                let keep = if card == focus {
                    distribution
                } else {
                    IdentitySet::EMPTY
                };
                self.exclude_clued_elsewhere_keeping(receiver, card, keep);
            }
            let identity = self.identity(card);
            if card == focus {
                if let Some(duplicate) = duplicate {
                    let note = self.note_mut(card);
                    note.base.soft_clear();
                    note.base.add_soft(duplicate);
                    note.belief = note.base;
                    // Recover from duplicates, but do not reward giving them.
                    error += 1;
                    self.last_rule = "L3.duplicated-play";
                } else if self.note(card).belief.intersects(save_options)
                    && (receiver == self.me || focus_save_clue)
                {
                    let note = self.note_mut(card);
                    for potential in note.belief.soft.iter() {
                        if !save_options.contains(potential) && !playable.contains(potential) {
                            note.remove(potential, true);
                        }
                    }
                    self.last_rule = "L1.save";
                } else {
                    self.last_rule = "L1.play-clue";
                    self.note_mut(card).play = true;
                    error += self.resolve_play_clue(giver, receiver, card, touched, clue, true);
                }
                if let Some(single) = self.note(card).belief.identity()
                    && (receiver == self.me || identity == Some(single))
                {
                    let info = &mut self.info[single.index()];
                    info.clued = Some(Clued::Everyone);
                    info.locked = Some((receiver, card));
                    if receiver == self.me {
                        let me = self.me;
                        for seat in self.state.seats() {
                            if seat == me || seat == giver {
                                continue;
                            }
                            for &other in self.state.hand(seat) {
                                if self.notes[other.index()].clued {
                                    self.notes[other.index()].remove(single, true);
                                }
                            }
                        }
                    }
                }
            }
            let playable = self.playable_set();
            let trash = self.trash_set();
            let note = self.note_mut(card);
            note.update_attributes(playable, trash);
            if card == focus && note.trash {
                error += 5;
            }
            if receiver != self.me
                && let Some(identity) = identity
            {
                if self.info[identity.index()].clued.is_none() {
                    self.info[identity.index()].clued = Some(Clued::Holder(receiver));
                } else {
                    // potentially a bad re-clue
                    let sure_trash = self
                        .note(card)
                        .belief
                        .soft
                        .iter()
                        .all(|alternative| self.info[alternative.index()].clued.is_some());
                    if !sure_trash && !(card == focus && distribution.contains(identity)) {
                        error += 1;
                    }
                }
                self.exclude_from_third_parties(giver, receiver, identity);
            }
        }
        self.refresh_derived();
        self.refresh_clued_cards();
        error
    }

    /// Clued cards (any hand) that are queued to play.
    fn queued_clued_cards(&self) -> CardSet {
        self.state
            .seats()
            .flat_map(|seat| self.state.hand(seat).iter().copied())
            .filter(|&c| {
                let note = self.note(c);
                note.clued && (note.play || note.delayed > 0)
            })
            .collect()
    }

    /// A prompt for the identities `focus` may have would take another clued card of the
    /// receiver first (a newer clued card that may share an identity), and `focus` is not
    /// a known 5: a tempo clue on it is valuable.
    fn prompt_blocked(&self, receiver: Seat, focus: CardId) -> bool {
        let belief = self.note(focus).belief.soft;
        if belief.is_subset(self.variant.rank_identities(self.variant.num_ranks)) {
            return false;
        }
        self.newest_first(receiver)
            .map(|(_, c)| c)
            .take_while(|&c| c != focus)
            .any(|c| {
                let note = self.note(c);
                note.clued && !note.play && note.delayed == 0 && note.belief.intersects(belief)
            })
    }

    /// How the Free Choice rule applies to a colour clue, as this view can tell. A view that
    /// sees the receiver's hand knows whether another colour would have touched exactly the
    /// same cards; the receiver cannot and keeps both readings.
    fn clue_contexts(
        &self,
        receiver: Seat,
        clue: ClueId,
        touched: CardSet,
    ) -> SmallVec<[ClueContext; 2]> {
        let plain = ClueContext {
            clue: Some(clue),
            matching: false,
        };
        if !self.rule(Rule::FreeChoiceFinesse)
            || !matches!(self.variant.clue_value(clue), ClueValue::Color(_))
        {
            return smallvec::smallvec![plain];
        }
        let hand = self.state.hand(receiver);
        if hand.iter().any(|&c| self.identity(c).is_none()) {
            return smallvec::smallvec![
                plain,
                ClueContext {
                    matching: true,
                    ..plain
                }
            ];
        }
        let free_choice = self.variant.clue_ids().any(|other| {
            other != clue
                && matches!(self.variant.clue_value(other), ClueValue::Color(_))
                && self.visible_touched(receiver, other) == touched
        });
        smallvec::smallvec![ClueContext {
            matching: free_choice,
            ..plain
        }]
    }

    /// The bluff seat of a clue and its finesse position card, if the clue may be a bluff
    /// (level 11): only the seat right after the giver can be bluffed (Bluff Seat), only
    /// if it has no blind play pending (a queued bluff would not be revealed at once), and
    /// a bluff of the receiver itself (Self-Bluff) needs a rank clue.
    fn bluff_seat_card(&self, giver: Seat, receiver: Seat, clue: ClueId) -> Option<(Seat, CardId)> {
        if !self.rule(Rule::Bluff) {
            return None;
        }
        let seat = giver.after(1, self.num_seats());
        if seat == giver
            || (seat == receiver
                && !(self.rule(Rule::SelfBluff)
                    && matches!(self.variant.clue_value(clue), ClueValue::Rank(_))))
        {
            return None;
        }
        // Queued Bluffs are illegal: a seat that may already owe a blind play (in any live
        // reading, as far as this view can tell) would play that first.
        let hand = self.state.hand(seat);
        if hand.iter().any(|&c| {
            let note = self.note(c);
            !note.clued && note.promised.is_some()
        }) || self.interpretations.records.iter().any(|record| {
            record.for_seat(seat, self.known_focus(record)).any(|h| {
                h.pending_steps()
                    .any(|step| step.holder == seat && step.kind.is_blind())
            })
        }) {
            return None;
        }
        self.newest_first(seat)
            .map(|(_, c)| c)
            .find(|&c| !self.note(c).touched())
            .map(|card| (seat, card))
    }

    /// Record the readings of a play clue on `focus`. Returns convention errors when we are
    /// the giver (the clue cannot be read correctly in time). `new_focus`: the focus is
    /// newly touched (a tempo clue is never a bluff).
    pub(super) fn resolve_play_clue(
        &mut self,
        giver: Seat,
        receiver: Seat,
        focus: CardId,
        premarked: CardSet,
        clue: ClueId,
        new_focus: bool,
    ) -> u8 {
        let mut error = 0;
        let contexts = self.clue_contexts(receiver, clue, premarked);
        let me = self.me;
        // potential double clues of a card we already hold
        let own_duplicates = if giver == me
            && let Some(clued) = self.identity(focus)
        {
            self.state
                .hand(me)
                .iter()
                .filter(|&&card| {
                    let note = self.note(card);
                    note.clued && note.belief.contains(clued)
                })
                .count() as u8
        } else {
            0
        };
        let receiver_check = if giver == me {
            self.pending_receiver.take()
        } else {
            None
        };
        // Observers can condition connecting cards on the visible focus. Use a temporary view
        // so these assumptions stay retractable with the record.
        let mut view = self.detached();
        // A kept seat view does not know our cards; it then reads like the receiver.
        let seen_focus = if receiver != me {
            self.identity(focus)
        } else {
            None
        };
        let observed = if let Some(identity) = seen_focus {
            PlayEvaluation::test(
                self,
                identity,
                giver,
                receiver,
                focus,
                premarked,
                FirstAction::SelfFinesse,
                SeatSet::EMPTY,
                contexts[0],
            )
            .map(|e| e.into_hypothesis(self))
        } else {
            None
        };
        if let Some(hypothesis) = &observed {
            for step in hypothesis
                .pending_steps()
                .filter(|s| s.holder != receiver && !s.interchangeable)
            {
                let playable = view.playable_set();
                let trash = view.trash_set();
                let note = view.note_mut(step.card);
                note.belief.soft_clear();
                note.belief.add_soft(step.identity);
                note.update_attributes(playable, trash);
                if step.kind != StepKind::Finesse {
                    view.note_mut(focus).belief.remove(step.identity, true);
                }
            }
        }
        let candidates = view.note(focus).belief.soft;
        let tiers: &[FirstAction] = if self.rule(Rule::SelfFinesse) {
            &[
                FirstAction::NonSelf,
                FirstAction::SelfPrompt,
                FirstAction::SelfFinesse,
            ]
        } else {
            &[FirstAction::NonSelf, FirstAction::SelfPrompt]
        };
        let reverse = self.rule(Rule::ReverseFinesse);
        let mut hypotheses: Vec<Hypothesis> = Vec::new();
        for &first_action in tiers {
            for identity in candidates.iter() {
                for &context in &contexts {
                    let mut exclusions: SmallVec<[SeatSet; 8]> =
                        smallvec::smallvec![SeatSet::EMPTY];
                    let mut index = 0;
                    while index < exclusions.len() {
                        let excluded = exclusions[index];
                        index += 1;
                        if let Some(evaluation) = PlayEvaluation::test(
                            &view,
                            identity,
                            giver,
                            receiver,
                            focus,
                            premarked,
                            first_action,
                            excluded,
                            context,
                        ) {
                            let hypothesis = evaluation.into_hypothesis(&view);
                            if reverse {
                                for step in hypothesis
                                    .pending_steps()
                                    .filter(|s| s.kind == StepKind::Finesse && s.holder != receiver)
                                {
                                    let mut next = excluded;
                                    next.insert(step.holder);
                                    if !exclusions.contains(&next) {
                                        exclusions.push(next);
                                    }
                                }
                            }
                            if !hypotheses.iter().any(|h| h.steps == hypothesis.steps) {
                                hypotheses.push(hypothesis);
                            }
                        }
                    }
                }
            }
        }
        // Bluffs (level 11): the seat right after the giver blind-plays its finesse position
        // on its very next turn; the focus is one-away from playable. Read without the
        // observer's own conclusions about the connecting cards: they assume a finesse.
        if let Some((seat, card)) = self
            .bluff_seat_card(giver, receiver, clue)
            .filter(|_| new_focus)
        {
            for identity in candidates.iter() {
                for &context in &contexts {
                    if let Some(evaluation) = PlayEvaluation::test_bluff(
                        self, identity, giver, receiver, focus, premarked, seat, card, context,
                    ) {
                        let hypothesis = evaluation.into_hypothesis(self);
                        if !hypotheses.iter().any(|h| h.steps == hypothesis.steps) {
                            hypotheses.push(hypothesis);
                        }
                    }
                }
            }
        }
        // Sarcastic finesse (level 10): duplicating our own unknown clued card is fine when
        // the true reading needs a finesse; the receiver returns the copy afterwards.
        let sarcastic_finesse = self.rule(Rule::SarcasticFinesse)
            && observed.as_ref().is_some_and(|h| {
                h.pending_steps()
                    .any(|s| s.kind == StepKind::Finesse && s.holder != me)
            });
        if !sarcastic_finesse {
            error += own_duplicates;
        }
        if let Some(observed) = observed {
            if !hypotheses.iter().any(|h| h.steps == observed.steps) {
                hypotheses.push(observed);
            }
        } else if seen_focus.is_some_and(|identity| {
            !hypotheses
                .iter()
                .any(|h| h.is_bluff() && h.focus_identity == identity)
        }) {
            error += 2;
        }
        if hypotheses.is_empty() {
            error += 2;
        }
        self.interpretations.add(ClueRecord {
            turn: self.turn,
            giver,
            receiver,
            focus,
            hypotheses,
        });
        self.refresh_derived();
        if let Some(mut receiver_view) = receiver_check
            && !self.note(focus).trash
        {
            // The receiver reads the whole clue with its own conventions.
            let event = Event::Clue {
                giver,
                target: receiver,
                clue,
                touched: premarked,
            };
            receiver_view.clued(giver, receiver, clue, premarked, &event);
            let identity = self.identity(focus);
            let ok = identity.is_some_and(|identity| {
                receiver_view.interpretations.records.iter().any(|record| {
                    record.turn == receiver_view.turn
                        && record.receiver == receiver
                        && receiver_view.resolves_before_receiver(record, identity)
                })
            });
            if !ok {
                error += 2;
            }
        }
        error
    }
}
