//! Shared `egui` Operator Chat panel and `playtime-chat --json` session runner.
//!
//! Designed to serve both:
//! - the standalone `playtime-chat-ui` desktop client across every `playtime-chat`
//!   preset (`mouse`, `spacewars`, `workshop`, `coding-host`, `devbot`), and
//! - host desktop applications (such as Mouse Desktop or Devbot Desktop) that
//!   embed [`panel::ChatPanel`] behind a custom [`panel::ChatBackend`].

pub mod autonomy;
pub mod journal;
pub mod markdown;
pub mod memory;
pub mod model;
pub mod panel;
pub mod runner;
pub mod theme;

pub use autonomy::{
    BehaviorConfig, BehaviorId, MissionPhase, MissionSnapshot, MissionState, MissionStatus,
    StepDecision, StopNode, StopPose,
};
pub use journal::{
    CandidateStatus, JournalCandidate, JournalEntry, JournalImage, JournalImageBlob,
    JournalSnapshot, JournalStore,
};
pub use memory::{DurableMemoryEntry, DurableMemoryStore, MemoryFixtureInfo, MemorySnapshot};
pub use model::{
    ChatConfigView, ChatContextSummary, ChatSessionSummary, ChatTurn, MotionMode,
    MouseSpatialAnnotation, ProposalCard, ProposalStatus, ScratchFileView, ScratchSnapshot,
    SpacewarsAuthority, SurveyStopAnnotation, ToolStatus, ToolTrace, TurnImage, TurnStatus,
    TurnTelemetry, TurnUsage,
};
pub use panel::{ChatBackend, ChatCommand, ChatEvent, ChatPanel};
pub use runner::{
    ChatPreset, EndpointSource, MouseRunnerConfig, PlaytimeRunner, RunnerConfig,
    SpacewarsRunnerConfig, default_state_dir, derive_lock_label, resolve_launcher,
    resolve_playtime_chat_bin,
};
pub use theme::ChatTheme;
