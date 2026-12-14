use std::collections::BTreeMap;

use ai_bot_protocol::{
    ActiveTurnCatchUp, DeltaKind, EpochId, MilestoneKind, MilestoneRecord, PanelId, Seq, SessionId,
    SessionMeta, StreamFrame, ToolCallId, TurnId, UiCardId, UiCardSpec, UiSurface,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
    Disconnected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveTurnView {
    pub turn_id: TurnId,
    pub epoch_id: EpochId,
    pub started_seq: Seq,
    pub last_delta_seq: u64,
    pub text: String,
    pub thinking: String,
    pub tool_outputs: BTreeMap<ToolCallId, String>,
}

impl From<&ActiveTurnCatchUp> for ActiveTurnView {
    fn from(snap: &ActiveTurnCatchUp) -> Self {
        let mut tool_outputs = BTreeMap::new();
        for (call_id, chunk) in &snap.tool_outputs {
            tool_outputs.insert(call_id.clone(), chunk.clone());
        }
        Self {
            turn_id: snap.turn_id.clone(),
            epoch_id: snap.epoch_id,
            started_seq: snap.started_seq,
            last_delta_seq: snap.last_delta_seq,
            text: snap.text.clone(),
            thinking: snap.thinking.clone(),
            tool_outputs,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingCardView {
    pub card_id: UiCardId,
    pub turn_id: Option<TurnId>,
    pub surface: UiSurface,
    pub spec: UiCardSpec,
    pub blocking: bool,
    pub emitted_seq: Seq,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContextualPanelView {
    pub panel_id: PanelId,
    pub title: String,
    pub card_id: UiCardId,
    pub spec: UiCardSpec,
    pub updated_seq: Seq,
}

/// Pure, render-ready projection of a single Session folded deterministically from `StreamFrame`s.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionView {
    pub session_id: SessionId,
    pub meta: Option<SessionMeta>,
    pub connection: ConnectionState,
    pub caught_up: bool,
    pub watermark_seq: Seq,
    pub has_more_before: bool,
    pub milestones: Vec<MilestoneRecord>,
    pub active_turn: Option<ActiveTurnView>,
    pub pending_cards: Vec<PendingCardView>,
    pub contextual_panels: BTreeMap<PanelId, ContextualPanelView>,
}

impl SessionView {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            meta: None,
            connection: ConnectionState::Connecting,
            caught_up: false,
            watermark_seq: Seq::ZERO,
            has_more_before: false,
            milestones: Vec::new(),
            active_turn: None,
            pending_cards: Vec::new(),
            contextual_panels: BTreeMap::new(),
        }
    }

    /// Highest durable Milestone sequence applied so far (used as reconnect cursor).
    pub fn resume_cursor(&self) -> Seq {
        self.milestones
            .last()
            .map(|m| m.seq.max(self.watermark_seq))
            .unwrap_or(self.watermark_seq)
    }

    /// Earliest durable Milestone sequence currently loaded (used for `HistoryPage` scroll-back).
    pub fn oldest_loaded_seq(&self) -> Option<Seq> {
        self.milestones.first().map(|m| m.seq)
    }

    /// Pure deterministic fold of a single `StreamFrame`. Returns `true` if observable state changed.
    pub fn apply(&mut self, frame: &StreamFrame) -> bool {
        match frame {
            StreamFrame::WorkspaceSnapshot { sessions } => {
                if let Some(meta) = sessions.iter().find(|s| s.id == self.session_id) {
                    self.meta = Some(meta.clone());
                    return true;
                }
                false
            }
            StreamFrame::ReplayBatch {
                session_id,
                milestones,
                active_ui,
                has_more_before,
                watermark_seq,
            } => {
                if session_id != &self.session_id {
                    return false;
                }
                for ui_rec in active_ui {
                    self.apply_ui_milestone(ui_rec);
                }
                for rec in milestones {
                    self.insert_milestone(rec.clone());
                }
                if self.milestones.is_empty() || *has_more_before {
                    self.has_more_before = *has_more_before;
                }
                if *watermark_seq > self.watermark_seq {
                    self.watermark_seq = *watermark_seq;
                }
                true
            }
            StreamFrame::ActiveTurnCatchUp(snap) => {
                if snap.session_id != self.session_id {
                    return false;
                }
                self.active_turn = Some(ActiveTurnView::from(snap));
                true
            }
            StreamFrame::CaughtUp { watermark_seq } => {
                if *watermark_seq > self.watermark_seq {
                    self.watermark_seq = *watermark_seq;
                }
                self.caught_up = true;
                self.connection = ConnectionState::Connected;
                true
            }
            StreamFrame::Milestone(rec) => {
                if rec.session_id != self.session_id {
                    return false;
                }
                self.insert_milestone(rec.clone())
            }
            StreamFrame::Delta(delta) => {
                if delta.session_id != self.session_id {
                    return false;
                }
                let Some(active) = self.active_turn.as_mut() else {
                    return false;
                };
                if active.turn_id != delta.turn_id || delta.delta_seq <= active.last_delta_seq {
                    return false;
                }
                active.last_delta_seq = delta.delta_seq;
                match &delta.kind {
                    DeltaKind::Text { chunk } => active.text.push_str(chunk),
                    DeltaKind::Thinking { chunk } => active.thinking.push_str(chunk),
                    DeltaKind::ToolOutput {
                        tool_call_id,
                        chunk,
                    } => {
                        active
                            .tool_outputs
                            .entry(tool_call_id.clone())
                            .or_default()
                            .push_str(chunk);
                    }
                }
                true
            }
        }
    }

    /// Prepends an older page fetched via `ReadQuery::HistoryPage`, deduplicating by `Seq`.
    pub fn prepend_history(&mut self, mut older: Vec<MilestoneRecord>, has_more: bool) {
        older.retain(|m| m.session_id == self.session_id);
        let mut by_seq: BTreeMap<Seq, MilestoneRecord> = BTreeMap::new();
        for rec in older {
            by_seq.insert(rec.seq, rec);
        }
        for rec in self.milestones.drain(..) {
            by_seq.insert(rec.seq, rec);
        }
        self.milestones = by_seq.into_values().collect();
        self.has_more_before = has_more;
    }

    fn insert_milestone(&mut self, rec: MilestoneRecord) -> bool {
        if self
            .milestones
            .binary_search_by_key(&rec.seq, |m| m.seq)
            .is_ok()
        {
            return false;
        }
        if rec.seq > self.watermark_seq {
            self.watermark_seq = rec.seq;
        }
        self.apply_milestone_side_effects(&rec);
        let pos = self
            .milestones
            .partition_point(|existing| existing.seq < rec.seq);
        self.milestones.insert(pos, rec);
        true
    }

    fn apply_milestone_side_effects(&mut self, rec: &MilestoneRecord) {
        match &rec.kind {
            MilestoneKind::TurnStarted { turn_id, .. } => {
                let replace = self
                    .active_turn
                    .as_ref()
                    .is_none_or(|t| t.turn_id != *turn_id);
                if replace {
                    self.active_turn = Some(ActiveTurnView {
                        turn_id: turn_id.clone(),
                        epoch_id: rec.epoch_id,
                        started_seq: rec.seq,
                        last_delta_seq: 0,
                        text: String::new(),
                        thinking: String::new(),
                        tool_outputs: BTreeMap::new(),
                    });
                }
                if let Some(meta) = self.meta.as_mut() {
                    meta.active_turn = Some(turn_id.clone());
                    meta.latest_seq = meta.latest_seq.max(rec.seq);
                }
            }
            MilestoneKind::TurnFinished { turn_id, .. } => {
                if self
                    .active_turn
                    .as_ref()
                    .is_some_and(|t| t.turn_id == *turn_id)
                {
                    self.active_turn = None;
                }
                if let Some(meta) = self.meta.as_mut() {
                    if meta.active_turn.as_ref() == Some(turn_id) {
                        meta.active_turn = None;
                    }
                    meta.latest_seq = meta.latest_seq.max(rec.seq);
                }
            }
            MilestoneKind::EpochCutoff { new_epoch, .. } => {
                if let Some(meta) = self.meta.as_mut() {
                    meta.active_epoch = *new_epoch;
                    meta.latest_seq = meta.latest_seq.max(rec.seq);
                }
            }
            MilestoneKind::SessionUpdated { meta } => {
                self.meta = Some(meta.clone());
            }
            MilestoneKind::UiCardEmitted { .. } | MilestoneKind::UiActionResolved { .. } => {
                self.apply_ui_milestone(rec);
            }
            MilestoneKind::MessageCompleted { .. }
            | MilestoneKind::ToolStarted { .. }
            | MilestoneKind::ToolCompleted { .. } => {
                if let Some(meta) = self.meta.as_mut() {
                    meta.latest_seq = meta.latest_seq.max(rec.seq);
                }
            }
        }
    }

    fn apply_ui_milestone(&mut self, rec: &MilestoneRecord) {
        match &rec.kind {
            MilestoneKind::UiCardEmitted {
                turn_id,
                card_id,
                surface,
                spec,
                blocking,
            } => match spec {
                UiCardSpec::DismissPanel { panel_id } => {
                    self.contextual_panels.remove(panel_id);
                }
                _ => {
                    if let UiSurface::ContextualPanel { panel_id, title } = surface {
                        self.contextual_panels.insert(
                            panel_id.clone(),
                            ContextualPanelView {
                                panel_id: panel_id.clone(),
                                title: title.clone(),
                                card_id: card_id.clone(),
                                spec: spec.clone(),
                                updated_seq: rec.seq,
                            },
                        );
                    }
                    if !self.pending_cards.iter().any(|c| c.card_id == *card_id) {
                        self.pending_cards.push(PendingCardView {
                            card_id: card_id.clone(),
                            turn_id: turn_id.clone(),
                            surface: surface.clone(),
                            spec: spec.clone(),
                            blocking: *blocking,
                            emitted_seq: rec.seq,
                        });
                    }
                }
            },
            MilestoneKind::UiActionResolved { card_id, .. } => {
                self.pending_cards.retain(|c| c.card_id != *card_id);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ai_bot_protocol::{
        Actor, DeltaEvent, NativeDialogSpec, TokenUsage, TurnOutcome, UiActionPayload,
    };

    use super::*;

    #[test]
    fn fold_deduplicates_milestones_and_deltas_across_reconnect() {
        let mut view = SessionView::new(SessionId::home());
        let turn_id = TurnId("t-1".into());

        // Simulate mid-turn reconnect catch-up
        assert!(view.apply(&StreamFrame::ReplayBatch {
            session_id: SessionId::home(),
            milestones: vec![MilestoneRecord {
                session_id: SessionId::home(),
                seq: Seq(1),
                epoch_id: EpochId::INITIAL,
                timestamp_ms: 100,
                kind: MilestoneKind::TurnStarted {
                    turn_id: turn_id.clone(),
                    actor: Actor::User {
                        client_id: "c1".into()
                    },
                    prompt: "Hi".into(),
                    attachments: vec![],
                },
            }],
            active_ui: vec![],
            has_more_before: false,
            watermark_seq: Seq(1),
        }));
        assert!(
            view.apply(&StreamFrame::ActiveTurnCatchUp(ActiveTurnCatchUp {
                session_id: SessionId::home(),
                turn_id: turn_id.clone(),
                epoch_id: EpochId::INITIAL,
                started_seq: Seq(1),
                last_delta_seq: 2,
                text: "Hello ".into(),
                thinking: String::new(),
                tool_outputs: vec![],
            }))
        );
        assert!(view.apply(&StreamFrame::CaughtUp {
            watermark_seq: Seq(1)
        }));

        // Stale delta (delta_seq <= 2) must be ignored
        assert!(!view.apply(&StreamFrame::Delta(DeltaEvent {
            session_id: SessionId::home(),
            turn_id: turn_id.clone(),
            delta_seq: 2,
            kind: DeltaKind::Text {
                chunk: "DUPLICATE".into()
            },
        })));

        // New delta (delta_seq == 3) appends cleanly
        assert!(view.apply(&StreamFrame::Delta(DeltaEvent {
            session_id: SessionId::home(),
            turn_id: turn_id.clone(),
            delta_seq: 3,
            kind: DeltaKind::Text {
                chunk: "world!".into()
            },
        })));
        assert_eq!(
            view.active_turn.as_ref().expect("active").text,
            "Hello world!"
        );

        // Duplicate milestone seq=1 is ignored
        assert!(!view.apply(&StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(1),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 100,
            kind: MilestoneKind::TurnStarted {
                turn_id: turn_id.clone(),
                actor: Actor::User {
                    client_id: "c1".into()
                },
                prompt: "Hi".into(),
                attachments: vec![],
            },
        })));
        assert_eq!(view.milestones.len(), 1);

        // TurnFinished clears active_turn
        assert!(view.apply(&StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(2),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 200,
            kind: MilestoneKind::TurnFinished {
                turn_id,
                outcome: TurnOutcome::Completed,
                error: None,
                total_usage: TokenUsage::default(),
            },
        })));
        assert!(view.active_turn.is_none());
        assert_eq!(view.resume_cursor(), Seq(2));
    }

    #[test]
    fn fold_tracks_pending_ui_cards_and_contextual_panels() {
        let mut view = SessionView::new(SessionId::home());
        let card_id = UiCardId("card-1".into());
        let panel_id = PanelId("ext-review".into());

        view.apply(&StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(1),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 100,
            kind: MilestoneKind::UiCardEmitted {
                turn_id: None,
                card_id: card_id.clone(),
                surface: UiSurface::ContextualPanel {
                    panel_id: panel_id.clone(),
                    title: "Extension Review".into(),
                },
                spec: UiCardSpec::NativeDialog(NativeDialogSpec::Confirm {
                    title: "Approve extension?".into(),
                    message: "Adds /weather tool".into(),
                }),
                blocking: true,
            },
        }));
        assert_eq!(view.pending_cards.len(), 1);
        assert!(view.contextual_panels.contains_key(&panel_id));

        view.apply(&StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(2),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 150,
            kind: MilestoneKind::UiActionResolved {
                card_id,
                action: UiActionPayload::Confirm { accepted: true },
                resolved_by: Actor::User {
                    client_id: "c1".into(),
                },
            },
        }));
        assert!(view.pending_cards.is_empty());

        view.apply(&StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(3),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 160,
            kind: MilestoneKind::UiCardEmitted {
                turn_id: None,
                card_id: UiCardId("dismiss-1".into()),
                surface: UiSurface::ContextualPanel {
                    panel_id: panel_id.clone(),
                    title: String::new(),
                },
                spec: UiCardSpec::DismissPanel {
                    panel_id: panel_id.clone(),
                },
                blocking: false,
            },
        }));
        assert!(!view.contextual_panels.contains_key(&panel_id));
    }
}
