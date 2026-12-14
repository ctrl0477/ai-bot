//! Canonical wire protocol, durable Milestone types, declarative SDUI AST,
//! and semantic `ThemeToken` keys shared across `ai-bot-daemon`, `ai-bot-client`,
//! `ai-bot-desktop`, and TypeScript extensions (via `ts-rs`).

pub mod ids;
pub mod theme;
pub mod ui;
pub mod wire;

pub use ids::*;
pub use theme::*;
pub use ui::*;
pub use wire::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_command_and_stream_frame() {
        let env = CommandEnvelope {
            id: CommandId("cmd-1".into()),
            actor: Actor::User {
                client_id: "desktop-1".into(),
            },
            command: Command::SubmitTurn {
                session_id: SessionId::home(),
                text: "Hello Home Stream".into(),
                attachments: vec![],
            },
        };
        let raw = serde_json::to_string(&env).expect("serialize command");
        let parsed: CommandEnvelope = serde_json::from_str(&raw).expect("deserialize command");
        assert_eq!(env, parsed);

        let ui_card = StreamFrame::Milestone(MilestoneRecord {
            session_id: SessionId::home(),
            seq: Seq(1),
            epoch_id: EpochId::INITIAL,
            timestamp_ms: 1_700_000_000_000,
            kind: MilestoneKind::UiCardEmitted {
                turn_id: Some(TurnId("t-1".into())),
                card_id: UiCardId("card-1".into()),
                surface: UiSurface::InlineCard,
                spec: UiCardSpec::Declarative {
                    schema_version: 1,
                    title: Some("Extension Proposal".into()),
                    root: UiNode::Stack {
                        direction: StackDirection::Column,
                        gap: 8,
                        children: vec![
                            UiNode::Badge {
                                label: "Pending Approval".into(),
                                tone: ThemeToken::StatusWarn,
                            },
                            UiNode::Button {
                                action_id: "approve".into(),
                                label: "Approve & Reload".into(),
                                tone: ButtonTone::Primary,
                                disabled: false,
                            },
                        ],
                    },
                },
                blocking: true,
            },
        });
        let raw_frame = serde_json::to_string(&ui_card).expect("serialize frame");
        let parsed_frame: StreamFrame = serde_json::from_str(&raw_frame).expect("deserialize");
        assert_eq!(ui_card, parsed_frame);
    }

    #[test]
    fn theme_token_all_covers_unique_tokens() {
        let mut seen = std::collections::BTreeSet::new();
        for token in ThemeToken::ALL {
            assert!(
                seen.insert(*token),
                "duplicate ThemeToken in ALL: {token:?}"
            );
        }
        assert_eq!(seen.len(), ThemeToken::ALL.len());
    }

    #[test]
    fn legacy_epoch_cutoff_deserializes_with_defaults() {
        let legacy_json =
            r#"{"kind":"epoch_cutoff","new_epoch":2,"previous_epoch":1,"label":"Fresh topic"}"#;
        let parsed: MilestoneKind =
            serde_json::from_str(legacy_json).expect("deserialize legacy epoch_cutoff");
        assert_eq!(
            parsed,
            MilestoneKind::EpochCutoff {
                new_epoch: EpochId(2),
                previous_epoch: EpochId(1),
                label: Some("Fresh topic".into()),
                reason: CutoffReason::Manual,
                summary: None,
                tokens_before: None,
                tokens_after: None,
            }
        );
    }

    #[test]
    fn compaction_epoch_cutoff_and_memory_queries_roundtrip() {
        let cutoff = MilestoneKind::EpochCutoff {
            new_epoch: EpochId(3),
            previous_epoch: EpochId(2),
            label: Some("Auto-compaction".into()),
            reason: CutoffReason::CompactionThreshold,
            summary: Some("## Goal\nShip M4".into()),
            tokens_before: Some(148_000),
            tokens_after: Some(24_000),
        };
        let raw = serde_json::to_string(&cutoff).expect("serialize");
        let back: MilestoneKind = serde_json::from_str(&raw).expect("deserialize");
        assert_eq!(cutoff, back);

        let cmd = Command::CompactSession {
            session_id: SessionId::home(),
            instructions: Some("Preserve active tasks".into()),
        };
        let cmd_raw = serde_json::to_string(&cmd).expect("serialize compact cmd");
        let cmd_back: Command = serde_json::from_str(&cmd_raw).expect("deserialize compact cmd");
        assert_eq!(cmd, cmd_back);

        let q = ReadQuery::MemoryTopic {
            slug: "preferences".into(),
        };
        let q_raw = serde_json::to_string(&q).expect("serialize memory query");
        let q_back: ReadQuery = serde_json::from_str(&q_raw).expect("deserialize memory query");
        assert_eq!(q, q_back);
    }
}
