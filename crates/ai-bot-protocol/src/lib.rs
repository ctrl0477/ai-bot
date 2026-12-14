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
}
