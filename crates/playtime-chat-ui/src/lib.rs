//! Shared `egui` Operator Chat panel and `playtime-chat --json` session runner.
//!
//! Designed to serve both:
//! - the standalone `playtime-chat-ui` desktop client across every `playtime-chat`
//!   preset (`mouse`, `workshop`, `coding-host`, `devbot`), and
//! - host desktop applications (such as Mouse Desktop or Devbot Desktop) that
//!   embed [`panel::ChatPanel`] behind a custom [`panel::ChatBackend`].

pub mod markdown;
pub mod model;
pub mod panel;
pub mod runner;
pub mod theme;

pub use model::{
    ChatConfigView, ChatContextSummary, ChatSessionSummary, ChatTurn, MotionMode, ProposalCard,
    ProposalStatus, ToolStatus, ToolTrace, TurnImage, TurnStatus, TurnUsage,
};
pub use panel::{ChatBackend, ChatCommand, ChatEvent, ChatPanel};
pub use runner::{ChatPreset, MouseRunnerConfig, PlaytimeRunner, RunnerConfig};
pub use theme::ChatTheme;
