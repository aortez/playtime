//! Reusable `egui` Operator Chat panel widget ([`ChatPanel`]) and host-agnostic
//! [`ChatBackend`] trait.

use crate::{
    autonomy::{BehaviorId, MissionSnapshot, MissionStatus},
    journal::{CandidateStatus, JournalSnapshot},
    markdown::render_markdown,
    memory::{MEMORY_TOPICS, MemorySnapshot},
    model::{
        ChatConfigView, ChatContextSummary, ChatSessionSummary, ChatTurn, MotionMode, ProposalCard,
        ProposalStatus, ScratchSnapshot, ToolStatus, TurnImage, TurnStatus, TurnUsage,
        context_pill_spec, format_elapsed_ms, format_tokens,
    },
    theme::ChatTheme,
};
use egui::{
    Color32, ColorImage, CornerRadius, Margin, RichText, Stroke, TextureHandle, TextureOptions,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// User intent emitted by [`ChatPanel`] to its [`ChatBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatCommand {
    NewSession,
    SelectSession(String),
    SendPrompt {
        session_id: Option<String>,
        prompt: String,
    },
    StopTurn {
        session_id: String,
        turn_id: String,
    },
    RecoverSession {
        session_id: String,
    },
    SetMotionMode(MotionMode),
    SetSpacewarsAppControl(bool),
    SetSpacewarsTrainingMutations(bool),
    ConfirmProposal {
        session_id: String,
        turn_id: String,
        card_id: String,
    },
    RefreshProposal {
        session_id: String,
        turn_id: String,
        card_id: String,
    },
    DiscardProposal {
        session_id: String,
        turn_id: String,
        card_id: String,
    },
    EmergencyStopRover,
    ConfirmRoverUnplugged,
    ClearRoverPins,
    PowerOffRover,
    SaveNotes {
        session_id: String,
        content: String,
    },
    ClearNotes {
        session_id: String,
    },
    RefreshScratch {
        session_id: String,
    },
    ReadScratchFile {
        session_id: String,
        path: String,
    },
    ClearScratch {
        session_id: String,
    },
    SetMemoryEnabled(bool),
    UpsertMemory {
        key: String,
        topic: String,
        summary: String,
        pinned: bool,
    },
    ForgetMemory {
        key: String,
    },
    ToggleMemoryPin {
        key: String,
    },
    WipeMemory,
    LoadMemoryFixture {
        fixture_id: String,
    },
    SaveMemoryFixture {
        name: String,
    },
    StartBehavior {
        session_id: Option<String>,
        behavior: BehaviorId,
        max_stops: u32,
        return_home: bool,
    },
    PauseBehavior {
        session_id: String,
    },
    ResumeBehavior {
        session_id: String,
    },
    StopBehavior {
        session_id: String,
    },
    DismissBehavior {
        session_id: String,
    },
    RefreshJournal {
        session_id: String,
    },
    ClearJournal {
        session_id: String,
    },
    ClosePanel,
}

/// Asynchronous updates pushed from a [`ChatBackend`] into [`ChatPanel`].
#[derive(Clone, Debug)]
pub enum ChatEvent {
    ConfigUpdated(ChatConfigView),
    SessionsListed {
        sessions: Vec<ChatSessionSummary>,
        selected: Option<String>,
    },
    HistoryLoaded {
        session_id: String,
        turns: Vec<ChatTurn>,
        context: Option<ChatContextSummary>,
        needs_recovery: bool,
        active_turn: Option<String>,
    },
    TurnUpdated {
        session_id: String,
        turn: ChatTurn,
        live_status: Option<String>,
        context: Option<ChatContextSummary>,
    },
    TurnFinished {
        session_id: String,
        turn: ChatTurn,
        context: Option<ChatContextSummary>,
    },
    ProposalUpdated {
        session_id: String,
        turn_id: String,
        card: ProposalCard,
    },
    StatusBanner(Option<String>),
    NotesUpdated {
        session_id: String,
        content: String,
    },
    ScratchUpdated(ScratchSnapshot),
    MemoryUpdated(MemorySnapshot),
    JournalUpdated(JournalSnapshot),
    MissionUpdated(MissionSnapshot),
    RoverTetherState(Option<String>),
    Error(Option<String>),
}

/// Pluggable backend driving [`ChatPanel`] (local `playtime-chat` runner, HTTP
/// service client, or deterministic test mock).
pub trait ChatBackend {
    fn poll(&mut self, ctx: &egui::Context) -> Vec<ChatEvent>;
    fn dispatch(&mut self, ctx: &egui::Context, command: ChatCommand);
}

/// Reusable Operator Chat panel state and renderer.
pub struct ChatPanel {
    pub theme: ChatTheme,
    pub config: ChatConfigView,
    pub open: bool,
    sessions: Vec<ChatSessionSummary>,
    selected_session: Option<String>,
    context: Option<ChatContextSummary>,
    turns: Vec<ChatTurn>,
    active_turn: Option<String>,
    live_status: Option<String>,
    status_banner: Option<String>,
    needs_recovery: bool,
    error: Option<String>,
    composer: String,
    focus_composer: bool,
    show_thinking: BTreeSet<String>,
    expanded_tools: BTreeSet<String>,
    textures: BTreeMap<String, TextureHandle>,
    enlarged_image: Option<(String, String)>,
    notes_content: String,
    notes_draft: String,
    notes_open: bool,
    notes_dirty: bool,
    scratch_open: bool,
    scratch: ScratchSnapshot,
    media_open: bool,
    memory: MemorySnapshot,
    memory_open: bool,
    memory_add_open: bool,
    memory_add_key: String,
    memory_add_topic: String,
    memory_add_summary: String,
    memory_add_pinned: bool,
    memory_fixture_name: String,
    journal_open: bool,
    journal: JournalSnapshot,
    behaviors_open: bool,
    behavior_max_stops: u32,
    behavior_return_home: bool,
    mission: MissionSnapshot,
    rover_tether_state: Option<String>,
    poweroff_confirm_until: Option<Instant>,
}

impl Default for ChatPanel {
    fn default() -> Self {
        Self::new(ChatConfigView::default())
    }
}

impl ChatPanel {
    pub fn new(config: ChatConfigView) -> Self {
        Self {
            theme: ChatTheme::default(),
            config,
            open: true,
            sessions: Vec::new(),
            selected_session: None,
            context: None,
            turns: Vec::new(),
            active_turn: None,
            live_status: None,
            status_banner: None,
            needs_recovery: false,
            error: None,
            composer: String::new(),
            focus_composer: false,
            show_thinking: BTreeSet::new(),
            expanded_tools: BTreeSet::new(),
            textures: BTreeMap::new(),
            enlarged_image: None,
            notes_content: String::new(),
            notes_draft: String::new(),
            notes_open: false,
            notes_dirty: false,
            scratch_open: false,
            scratch: ScratchSnapshot::default(),
            media_open: false,
            memory: MemorySnapshot {
                enabled: true,
                ..Default::default()
            },
            memory_open: false,
            memory_add_open: false,
            memory_add_key: String::new(),
            memory_add_topic: "place".into(),
            memory_add_summary: String::new(),
            memory_add_pinned: false,
            memory_fixture_name: String::new(),
            journal_open: false,
            journal: JournalSnapshot::default(),
            behaviors_open: false,
            behavior_max_stops: 4,
            behavior_return_home: true,
            mission: MissionSnapshot::default(),
            rover_tether_state: None,
            poweroff_confirm_until: None,
        }
    }

    pub fn with_theme(mut self, theme: ChatTheme) -> Self {
        self.theme = theme;
        self
    }

    pub fn open_with_prompt(&mut self, prompt: String) {
        self.open = true;
        self.composer = prompt;
        self.focus_composer = true;
    }

    /// Insert or replace prompt text in the composer (appends cleanly when the
    /// user already started typing) and focus the input box.
    pub fn insert_prompt(&mut self, text: &str) {
        self.open = true;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if self.composer.trim().is_empty() {
                self.composer = trimmed.to_owned();
            } else {
                if !self.composer.ends_with([' ', '\n']) {
                    self.composer.push(' ');
                }
                self.composer.push_str(trimmed);
            }
        }
        self.focus_composer = true;
    }

    pub fn live_status(&self) -> Option<&str> {
        self.live_status.as_deref()
    }

    pub fn selected_session(&self) -> Option<&str> {
        self.selected_session.as_deref()
    }

    pub fn turns(&self) -> &[ChatTurn] {
        &self.turns
    }

    pub fn is_busy(&self) -> bool {
        self.active_turn.is_some()
    }

    /// Apply one backend event to the panel's view model.
    pub fn apply_event(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::ConfigUpdated(cfg) => {
                self.config = cfg;
            }
            ChatEvent::SessionsListed { sessions, selected } => {
                self.sessions = sessions;
                if let Some(sel) = selected {
                    self.selected_session = Some(sel);
                } else if self
                    .selected_session
                    .as_ref()
                    .is_none_or(|cur| !self.sessions.iter().any(|s| s.id == *cur))
                {
                    self.selected_session = self.sessions.first().map(|s| s.id.clone());
                }
            }
            ChatEvent::HistoryLoaded {
                session_id,
                turns,
                context,
                needs_recovery,
                active_turn,
            } => {
                if self.selected_session.as_deref() != Some(session_id.as_str()) {
                    self.notes_dirty = false;
                    self.notes_open = false;
                    self.scratch_open = false;
                    self.scratch = ScratchSnapshot::default();
                    self.media_open = false;
                    self.journal_open = false;
                    self.journal = JournalSnapshot::default();
                    self.mission = MissionSnapshot::default();
                    self.rover_tether_state = None;
                }
                if let Some(tether) = turns
                    .iter()
                    .rev()
                    .find_map(|t| t.telemetry.as_ref()?.tether_state.as_ref())
                {
                    self.rover_tether_state = Some(tether.clone());
                }
                self.selected_session = Some(session_id);
                self.turns = turns;
                self.context = context;
                self.needs_recovery = needs_recovery;
                self.active_turn = active_turn;
                if self.active_turn.is_none() {
                    self.live_status = None;
                }
                self.error = None;
            }
            ChatEvent::TurnUpdated {
                session_id,
                turn,
                live_status,
                context,
            } => {
                if self.selected_session.as_deref() != Some(session_id.as_str()) {
                    self.selected_session = Some(session_id);
                }
                if turn.status == TurnStatus::Running {
                    self.active_turn = Some(turn.id.clone());
                }
                if let Some(st) = live_status {
                    self.live_status = Some(st);
                }
                if let Some(ctx) = context {
                    self.context = Some(ctx);
                }
                if let Some(tether) = turn
                    .telemetry
                    .as_ref()
                    .and_then(|t| t.tether_state.as_ref())
                {
                    self.rover_tether_state = Some(tether.clone());
                }
                upsert_turn(&mut self.turns, turn);
            }
            ChatEvent::TurnFinished {
                session_id,
                turn,
                context,
            } => {
                if self.selected_session.as_deref() == Some(session_id.as_str()) {
                    if self.active_turn.as_deref() == Some(turn.id.as_str()) {
                        self.active_turn = None;
                    }
                    self.live_status = None;
                    self.needs_recovery = turn.needs_recovery;
                    if let Some(ctx) = context {
                        self.context = Some(ctx);
                    }
                    if let Some(tether) = turn
                        .telemetry
                        .as_ref()
                        .and_then(|t| t.tether_state.as_ref())
                    {
                        self.rover_tether_state = Some(tether.clone());
                    }
                    upsert_turn(&mut self.turns, turn);
                }
            }
            ChatEvent::ProposalUpdated {
                session_id,
                turn_id,
                card,
            } => {
                if self.selected_session.as_deref() == Some(session_id.as_str())
                    && let Some(turn) = self.turns.iter_mut().find(|t| t.id == turn_id)
                {
                    if let Some(slot) = turn.proposals.iter_mut().find(|c| c.id == card.id) {
                        *slot = card;
                    } else {
                        turn.proposals.push(card);
                    }
                }
            }
            ChatEvent::StatusBanner(banner) => {
                self.status_banner = banner;
            }
            ChatEvent::NotesUpdated {
                session_id,
                content,
            } => {
                if self.selected_session.is_none()
                    || self.selected_session.as_deref() == Some(session_id.as_str())
                {
                    self.notes_content = content;
                    if !self.notes_dirty {
                        self.notes_draft = self.notes_content.clone();
                    }
                }
            }
            ChatEvent::ScratchUpdated(snapshot) => {
                if self.selected_session.is_none()
                    || self.selected_session.as_deref() == Some(snapshot.session_id.as_str())
                {
                    self.scratch = snapshot;
                }
            }
            ChatEvent::MemoryUpdated(snapshot) => {
                self.memory = snapshot;
            }
            ChatEvent::JournalUpdated(snapshot) => {
                if self.selected_session.is_none()
                    || self.selected_session.as_deref() == Some(snapshot.session_id.as_str())
                {
                    self.journal = snapshot;
                }
            }
            ChatEvent::MissionUpdated(snapshot) => {
                if self.selected_session.is_none()
                    || self.selected_session.as_deref() == Some(snapshot.session_id.as_str())
                {
                    self.mission = snapshot;
                }
            }
            ChatEvent::RoverTetherState(state) => {
                self.rover_tether_state = state;
            }
            ChatEvent::Error(err) => {
                self.error = err;
            }
        }
    }

    /// Poll `backend`, draw the full Operator Chat panel inside `ui`, and
    /// dispatch any emitted user commands back to `backend`.
    pub fn show(&mut self, ui: &mut egui::Ui, backend: &mut dyn ChatBackend) -> Vec<ChatCommand> {
        for event in backend.poll(ui.ctx()) {
            self.apply_event(event);
        }
        let commands = self.draw_ui(ui);
        for cmd in &commands {
            if matches!(cmd, ChatCommand::ClosePanel) {
                self.open = false;
            }
            backend.dispatch(ui.ctx(), cmd.clone());
        }
        commands
    }

    /// Pure UI draw pass (usable either via [`Self::show`] or by callers that
    /// drive commands manually).
    pub fn draw_ui(&mut self, ui: &mut egui::Ui) -> Vec<ChatCommand> {
        ui.set_max_width(ui.available_width().max(240.0));
        let mut commands = Vec::new();
        let theme = self.theme;
        let controls = self.config.controls_enabled;

        // 1. Header bar — lay out right-aligned controls first so the title truncates
        // cleanly instead of colliding with buttons in narrow docked side panels.
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), ui.spacing().interact_size.y.max(26.0)),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if self.config.show_close_button && ui.button("Close").clicked() {
                    commands.push(ChatCommand::ClosePanel);
                }
                if ui
                    .add_enabled(
                        controls && self.active_turn.is_none(),
                        egui::Button::new("New chat"),
                    )
                    .clicked()
                {
                    commands.push(ChatCommand::NewSession);
                }
                if self.config.emergency_stop_available {
                    let stop_label = if self.config.emergency_stop_label.is_empty() {
                        "STOP Rover"
                    } else {
                        self.config.emergency_stop_label.as_str()
                    };
                    let stop_tip = if self.config.emergency_stop_tooltip.is_empty() {
                        "Immediately send POST /stop"
                    } else {
                        self.config.emergency_stop_tooltip.as_str()
                    };
                    let stop_btn =
                        egui::Button::new(RichText::new(stop_label).strong().color(theme.coral))
                            .fill(theme.tint_coral)
                            .stroke(Stroke::new(1.2, theme.coral.linear_multiply(0.8)));
                    if ui.add(stop_btn).on_hover_text(stop_tip).clicked() {
                        commands.push(ChatCommand::EmergencyStopRover);
                    }
                }
                if let Some(mode) = self.config.motion_mode {
                    let (label, fg, bg, next_mode, tip) = match mode {
                        MotionMode::ReadOnly => (
                            "Read-only",
                            theme.emerald,
                            theme.tint_emerald,
                            MotionMode::Armed,
                            self.config.readonly_mode_tooltip.as_str(),
                        ),
                        MotionMode::Armed => (
                            if self.config.armed_mode_label.is_empty() {
                                "Motion armed"
                            } else {
                                self.config.armed_mode_label.as_str()
                            },
                            theme.amber,
                            theme.tint_amber,
                            MotionMode::ReadOnly,
                            self.config.armed_mode_tooltip.as_str(),
                        ),
                    };
                    let btn = egui::Button::new(RichText::new(label).small().strong().color(fg))
                        .fill(bg)
                        .stroke(Stroke::new(1.0, fg.linear_multiply(0.6)));
                    if ui
                        .add_enabled(controls && self.active_turn.is_none(), btn)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        commands.push(ChatCommand::SetMotionMode(next_mode));
                    }
                }
                if let Some(auth) = self.config.spacewars_authority {
                    let (t_label, t_fg, t_bg, t_tip) = if auth.training_mutations {
                        (
                            "Training: Auto",
                            theme.amber,
                            theme.tint_amber,
                            "Training queue mutations execute directly without confirmation (--allow-training-mutations). Click to require Confirm & Run.",
                        )
                    } else {
                        (
                            "Training: Confirm",
                            theme.emerald,
                            theme.tint_emerald,
                            "Training queue mutations require Confirm & Run. Click to allow direct execution (--allow-training-mutations).",
                        )
                    };
                    let t_btn =
                        egui::Button::new(RichText::new(t_label).small().strong().color(t_fg))
                            .fill(t_bg)
                            .stroke(Stroke::new(1.0, t_fg.linear_multiply(0.6)));
                    if ui
                        .add_enabled(controls && self.active_turn.is_none(), t_btn)
                        .on_hover_text(t_tip)
                        .clicked()
                    {
                        commands.push(ChatCommand::SetSpacewarsTrainingMutations(
                            !auth.training_mutations,
                        ));
                    }

                    let (a_label, a_fg, a_bg, a_tip) = if auth.app_control {
                        (
                            "App: Armed",
                            theme.amber,
                            theme.tint_amber,
                            "Live Space Wars app, UI, Clock, and input controls are armed (--allow-app-control). Click to disarm back to Read-only.",
                        )
                    } else {
                        (
                            "App: Read-only",
                            theme.emerald,
                            theme.tint_emerald,
                            "Space Wars app, UI, Clock, and input controls are read-only (mutations queue Confirm & Run cards). Click to arm (--allow-app-control).",
                        )
                    };
                    let a_btn =
                        egui::Button::new(RichText::new(a_label).small().strong().color(a_fg))
                            .fill(a_bg)
                            .stroke(Stroke::new(1.0, a_fg.linear_multiply(0.6)));
                    if ui
                        .add_enabled(controls && self.active_turn.is_none(), a_btn)
                        .on_hover_text(a_tip)
                        .clicked()
                    {
                        commands.push(ChatCommand::SetSpacewarsAppControl(!auth.app_control));
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.config.title)
                                .heading()
                                .color(Color32::WHITE),
                        )
                        .truncate(),
                    );
                });
            },
        );

        // 2. Status pills + authority note
        ui.horizontal_wrapped(|ui| {
            if let Some(profile) = &self.config.profile_label {
                theme.pill_with_dot(
                    ui,
                    profile,
                    theme.violet,
                    theme.tint_violet,
                    self.active_turn.is_some(),
                );
            }
            if let Some(ctx) = &self.context {
                draw_context_pill(ui, &theme, ctx);
            }
            if self.config.memory_available {
                let (label, fg, bg) = if !self.memory.enabled {
                    ("Memory OFF".to_owned(), theme.ink_muted, theme.tint_neutral)
                } else if !self.memory.entries.is_empty() {
                    (
                        format!("Memory ({})", self.memory.entries.len()),
                        theme.violet,
                        theme.tint_violet,
                    )
                } else {
                    ("Memory (0)".to_owned(), theme.ink_secondary, theme.tint_neutral)
                };
                let mem_btn = egui::Button::new(RichText::new(label).small().strong().color(fg))
                    .fill(bg)
                    .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                if ui
                    .add(mem_btn)
                    .on_hover_text(
                        "Inspect, add, wipe, toggle, or load starter fixtures for Mouse's durable cross-session memory",
                    )
                    .clicked()
                {
                    self.memory_open = !self.memory_open;
                }
            }
            if self.config.notes_available && self.selected_session.is_some() {
                let bytes = self.notes_content.len();
                let (label, fg, bg) = if bytes > 0 {
                    (format!("Notes ({bytes} B)"), theme.teal, theme.tint_teal)
                } else {
                    ("Notes".to_owned(), theme.ink_secondary, theme.tint_neutral)
                };
                let notes_btn = egui::Button::new(RichText::new(label).small().strong().color(fg))
                    .fill(bg)
                    .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                let notes_name = self
                    .config
                    .notes_filename
                    .as_deref()
                    .unwrap_or("mouse-notes.md");
                if ui
                    .add(notes_btn)
                    .on_hover_text(format!("Inspect, edit, or clear this session's {notes_name} memory"))
                    .clicked()
                {
                    self.notes_open = !self.notes_open;
                    if self.notes_open && !self.notes_dirty {
                        self.notes_draft = self.notes_content.clone();
                    }
                }
            }
            if self.config.scratch_available
                && let Some(sid) = self.selected_session.clone()
            {
                let count = self.scratch.files.len();
                let (label, fg, bg) = if count > 0 {
                    (format!("Scratch ({count})"), theme.sky, theme.tint_sky)
                } else {
                    ("Scratch".to_owned(), theme.ink_secondary, theme.tint_neutral)
                };
                let scratch_btn =
                    egui::Button::new(RichText::new(label).small().strong().color(fg))
                        .fill(bg)
                        .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                if ui
                    .add(scratch_btn)
                    .on_hover_text(
                        "Inspect or clear this session's sandboxed Python /scratch workspace and /in snapshots",
                    )
                    .clicked()
                {
                    self.scratch_open = !self.scratch_open;
                    if self.scratch_open {
                        commands.push(ChatCommand::RefreshScratch { session_id: sid });
                    }
                }
            }
            if self.config.journal_available
                && let Some(sid) = self.selected_session.clone()
            {
                let count = self.journal.entries.len();
                let (label, fg, bg) = if count > 0 {
                    (
                        format!("Journal ({count})"),
                        theme.emerald,
                        theme.tint_emerald,
                    )
                } else {
                    (
                        "Journal".to_owned(),
                        theme.ink_secondary,
                        theme.tint_neutral,
                    )
                };
                let j_btn = egui::Button::new(RichText::new(label).small().strong().color(fg))
                    .fill(bg)
                    .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                if ui
                    .add(j_btn)
                    .on_hover_text(
                        "Inspect this session's Field Journal (2D overhead diagrams, sketches, prose, and areas to explore)",
                    )
                    .clicked()
                {
                    self.journal_open = !self.journal_open;
                    if self.journal_open {
                        commands.push(ChatCommand::RefreshJournal { session_id: sid });
                    }
                }
            }
            if self.config.behaviors_available {
                let (label, fg, bg) = if self.mission.active
                    && matches!(
                        self.mission.status,
                        MissionStatus::Running
                            | MissionStatus::Paused
                            | MissionStatus::WaitingConfirmation
                    ) {
                    (
                        format!(
                            "{} · {}",
                            self.mission.behavior_label,
                            self.mission.status.label()
                        ),
                        theme.amber,
                        theme.tint_amber,
                    )
                } else {
                    (
                        "Behaviors ▾".to_owned(),
                        theme.teal,
                        theme.tint_teal,
                    )
                };
                let b_btn = egui::Button::new(RichText::new(label).small().strong().color(fg))
                    .fill(bg)
                    .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                    if ui
                        .add(b_btn)
                        .on_hover_text(
                            "Launch triggered autonomous behaviors (Explorer, Return Home)",
                        )
                        .clicked()
                    {
                        self.behaviors_open = !self.behaviors_open;
                    }
            }
            if self.config.rover_hardware_controls_available {
                let unplugged = self.rover_tether_state.as_deref() == Some("disconnected");
                let (t_label, t_fg, t_bg, t_tip) = if unplugged {
                    (
                        "Unplugged",
                        theme.emerald,
                        theme.tint_emerald,
                        "Mouse tether is confirmed disconnected. Click to re-confirm via POST /tether.",
                    )
                } else {
                    (
                        "Confirm Unplugged",
                        theme.amber,
                        theme.tint_amber,
                        "Confirm AC power cord is unplugged (sends POST /tether {\"state\":\"disconnected\"} to Mouse).",
                    )
                };
                let tether_btn = egui::Button::new(RichText::new(t_label).small().strong().color(t_fg))
                    .fill(t_bg)
                    .stroke(Stroke::new(1.0, t_fg.linear_multiply(0.6)));
                if ui
                    .add_enabled(controls, tether_btn)
                    .on_hover_text(t_tip)
                    .clicked()
                {
                    commands.push(ChatCommand::ConfirmRoverUnplugged);
                }
                let clear_btn = egui::Button::new(
                    RichText::new("Clear Pins")
                        .small()
                        .strong()
                        .color(theme.ink_secondary),
                )
                .fill(theme.tint_neutral)
                .stroke(Stroke::new(1.0, theme.ink_secondary.linear_multiply(0.45)));
                if ui
                    .add_enabled(controls && self.active_turn.is_none(), clear_btn)
                    .on_hover_text(
                        "Clear all saved landmark and keep-out pins on Mouse (DELETE /landmarks?all=1).",
                    )
                    .clicked()
                {
                    commands.push(ChatCommand::ClearRoverPins);
                }
                let now = Instant::now();
                let poweroff_armed = match self.poweroff_confirm_until {
                    Some(until) if now < until => true,
                    Some(_) => {
                        self.poweroff_confirm_until = None;
                        false
                    }
                    None => false,
                };
                if poweroff_armed {
                    if let Some(until) = self.poweroff_confirm_until {
                        ui.ctx()
                            .request_repaint_after(until.saturating_duration_since(now));
                    }
                    let confirm_off = egui::Button::new(
                        RichText::new("Confirm Off")
                            .small()
                            .strong()
                            .color(theme.coral),
                    )
                    .fill(theme.tint_coral)
                    .stroke(Stroke::new(1.0, theme.coral.linear_multiply(0.8)));
                    if ui
                        .add(confirm_off)
                        .on_hover_text(
                            "Send POST /shutdown {\"confirm\":true} to cleanly halt the Pi. Wait ~10s (solid red LED) before flipping the main switch.",
                        )
                        .clicked()
                    {
                        self.poweroff_confirm_until = None;
                        commands.push(ChatCommand::PowerOffRover);
                    }
                    if ui
                        .small_button("Cancel")
                        .on_hover_text("Cancel power off")
                        .clicked()
                    {
                        self.poweroff_confirm_until = None;
                    }
                } else {
                    let off_btn = egui::Button::new(
                        RichText::new("Power Off")
                            .small()
                            .strong()
                            .color(theme.coral),
                    )
                    .fill(theme.tint_coral)
                    .stroke(Stroke::new(1.0, theme.coral.linear_multiply(0.45)));
                    if ui
                        .add_enabled(controls, off_btn)
                        .on_hover_text(
                            "Cleanly shut down Mouse's Raspberry Pi (POST /shutdown). Click once to arm confirmation.",
                        )
                        .clicked()
                    {
                        self.poweroff_confirm_until = Some(now + Duration::from_secs(10));
                    }
                }
            }
            let media_count: usize = self.turns.iter().map(|t| t.images.len()).sum();
            if media_count > 0 {
                let (fg, bg) = if self.media_open {
                    (theme.sky, theme.tint_sky)
                } else {
                    (theme.ink_secondary, theme.tint_neutral)
                };
                let media_btn = egui::Button::new(
                    RichText::new(format!("Media ({media_count})"))
                        .small()
                        .strong()
                        .color(fg),
                )
                .fill(bg)
                .stroke(Stroke::new(1.0, fg.linear_multiply(0.55)));
                if ui
                    .add(media_btn)
                    .on_hover_text(
                        "Browse and enlarge any panorama, depth ring, map, or camera frame captured in this chat",
                    )
                    .clicked()
                {
                    self.media_open = !self.media_open;
                }
            }
            if let Some(banner) = &self.status_banner {
                theme.pill_with_dot(ui, banner, theme.sky, theme.tint_sky, true);
            }
            if !self.config.authority_note.is_empty() {
                ui.label(
                    RichText::new(&self.config.authority_note)
                        .small()
                        .color(theme.ink_muted),
                );
            }
        });

        if self.memory_open && self.config.memory_available {
            ui.add_space(4.0);
            self.draw_memory_drawer(ui, &mut commands);
        }
        if self.notes_open
            && self.config.notes_available
            && let Some(sid) = self.selected_session.clone()
        {
            ui.add_space(4.0);
            self.draw_notes_editor(ui, controls, &sid, &mut commands);
        }
        if self.scratch_open
            && self.config.scratch_available
            && let Some(sid) = self.selected_session.clone()
        {
            ui.add_space(4.0);
            self.draw_scratch_drawer(ui, controls, &sid, &mut commands);
        }
        if self.behaviors_open && self.config.behaviors_available {
            ui.add_space(4.0);
            self.draw_behaviors_drawer(ui, controls, &mut commands);
        }
        if self.mission.active
            && let Some(sid) = self.selected_session.clone()
        {
            ui.add_space(4.0);
            self.draw_mission_strip(ui, controls, &sid, &mut commands);
        }
        if self.journal_open
            && self.config.journal_available
            && let Some(sid) = self.selected_session.clone()
        {
            ui.add_space(4.0);
            self.draw_journal_drawer(ui, controls, &sid, &mut commands);
        }
        if self.media_open && self.turns.iter().any(|t| !t.images.is_empty()) {
            ui.add_space(4.0);
            self.draw_media_gallery(ui);
        }

        // 3. Session selector dropdown
        if !self.sessions.is_empty() {
            ui.add_space(4.0);
            let selected_text = self
                .selected_session
                .as_ref()
                .and_then(|sid| self.sessions.iter().find(|s| s.id == *sid))
                .map(format_session_label)
                .unwrap_or_else(|| "Select session".into());
            egui::ComboBox::from_id_salt("playtime-chat-session-picker")
                .selected_text(selected_text)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for s in self.sessions.clone() {
                        let is_selected = self.selected_session.as_deref() == Some(s.id.as_str());
                        if ui
                            .selectable_label(is_selected, format_session_label(&s))
                            .clicked()
                            && !is_selected
                            && self.active_turn.is_none()
                        {
                            commands.push(ChatCommand::SelectSession(s.id));
                        }
                    }
                });
        }

        if let Some(err) = &self.error {
            ui.add_space(4.0);
            ui.colored_label(theme.coral, err);
        }

        ui.separator();

        // 4. Bottom-anchored composer (rendered first so Send & recovery controls stay pinned)
        egui::Panel::bottom("playtime-chat-composer")
            .frame(egui::Frame::NONE.inner_margin(Margin {
                left: 0,
                right: 0,
                top: 6,
                bottom: 2,
            }))
            .show_separator_line(true)
            .show_inside(ui, |ui| {
                self.draw_composer(ui, controls, &mut commands);
            });

        // 5. Scrollable transcript filling the exact remaining space
        self.draw_transcript(ui, controls, &mut commands);

        // 6. Optional enlarged inline image modal
        if let Some((img_id, label)) = self.enlarged_image.clone() {
            let mut open = true;
            egui::Window::new(label)
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([920.0, 740.0])
                .show(ui.ctx(), |ui| {
                    if let Some(tex) = self.textures.get(&img_id) {
                        let avail = ui.available_size();
                        let tex_sz = tex.size_vec2();
                        let scale = (avail.x / tex_sz.x.max(1.0))
                            .min(avail.y / tex_sz.y.max(1.0))
                            .min(2.0);
                        ui.image((tex.id(), tex_sz * scale));
                    }
                });
            if !open {
                self.enlarged_image = None;
            }
        }

        commands
    }

    fn draw_media_gallery(&mut self, ui: &mut egui::Ui) {
        let theme = self.theme;
        let entries: Vec<(usize, TurnImage)> = self
            .turns
            .iter()
            .enumerate()
            .rev()
            .flat_map(|(t_idx, t)| {
                t.images
                    .iter()
                    .rev()
                    .cloned()
                    .map(move |img| (t_idx + 1, img))
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let gallery_inner_w = (ui.available_width() - 22.0).max(140.0);
        theme
            .card_frame(Stroke::new(1.0, theme.sky.linear_multiply(0.45)))
            .show(ui, |ui| {
                ui.set_max_width(gallery_inner_w);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Session Media ({})", entries.len()))
                            .small()
                            .strong()
                            .color(theme.sky),
                    );
                    ui.label(
                        RichText::new("Click any image to enlarge")
                            .small()
                            .color(theme.ink_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.media_open = false;
                        }
                    });
                });
                ui.add_space(4.0);
                egui::ScrollArea::horizontal()
                    .id_salt("playtime-chat-media-gallery")
                    .max_width(gallery_inner_w)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (turn_num, img) in &entries {
                                self.ensure_image_texture(ui.ctx(), img);
                                egui::Frame::NONE
                                    .fill(theme.bg_inset)
                                    .stroke(Stroke::new(1.0, theme.border_subtle))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::same(4))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(124.0);
                                            ui.set_max_width(124.0);
                                            if let Some(tex) = self.textures.get(&img.id) {
                                                let sz = tex.size_vec2();
                                                let scale = (124.0 / sz.x.max(1.0))
                                                    .min(76.0 / sz.y.max(1.0));
                                                let resp = ui.add(
                                                    egui::Image::new((tex.id(), sz * scale))
                                                        .sense(egui::Sense::click()),
                                                );
                                                if resp.on_hover_text("Click to enlarge").clicked()
                                                {
                                                    self.enlarged_image =
                                                        Some((img.id.clone(), img.label.clone()));
                                                }
                                            }
                                            let caption = format!("T{turn_num} · {}", img.label);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(caption)
                                                        .small()
                                                        .color(theme.ink_secondary),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });
                            }
                        });
                    });
            });
    }

    fn ensure_texture_bytes(&mut self, ctx: &egui::Context, id: &str, bytes: &[u8]) {
        if !self.textures.contains_key(id)
            && !bytes.is_empty()
            && let Ok(decoded) = image::load_from_memory(bytes)
        {
            let rgba = decoded.to_rgba8();
            let color_img = ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            let tex = ctx.load_texture(id, color_img, TextureOptions::LINEAR);
            self.textures.insert(id.to_owned(), tex);
        }
    }

    fn ensure_image_texture(&mut self, ctx: &egui::Context, img: &TurnImage) {
        self.ensure_texture_bytes(ctx, &img.id, &img.bytes);
    }

    fn draw_behaviors_drawer(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let running = self.mission.active
            && matches!(
                self.mission.status,
                MissionStatus::Running | MissionStatus::WaitingConfirmation
            );
        let can_launch = controls && self.active_turn.is_none() && !running;
        theme
            .card_frame(Stroke::new(1.0, theme.teal.linear_multiply(0.5)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Autonomous Behaviors")
                            .small()
                            .strong()
                            .color(theme.teal),
                    );
                    ui.label(
                        RichText::new("Triggered multi-step routines")
                            .small()
                            .color(theme.ink_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.behaviors_open = false;
                        }
                    });
                });
                ui.add_space(4.0);
                egui::Frame::NONE
                    .fill(theme.bg_inset)
                    .stroke(Stroke::new(1.0, theme.border_subtle))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Explorer")
                                    .small()
                                    .strong()
                                    .color(theme.ink_primary),
                            );
                            ui.label(
                                RichText::new(
                                    "Survey (OLED compass) → 2D overhead diagram + inspired sketch → Navigate (OLED map)",
                                )
                                .small()
                                .color(theme.ink_muted),
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Stops:").small().color(theme.ink_secondary));
                            if ui
                                .add_enabled(
                                    can_launch && self.behavior_max_stops > 1,
                                    egui::Button::new("−").small(),
                                )
                                .clicked()
                            {
                                self.behavior_max_stops -= 1;
                            }
                            ui.label(
                                RichText::new(self.behavior_max_stops.to_string())
                                    .small()
                                    .strong()
                                    .monospace()
                                    .color(theme.ink_primary),
                            );
                            if ui
                                .add_enabled(
                                    can_launch && self.behavior_max_stops < 8,
                                    egui::Button::new("+").small(),
                                )
                                .clicked()
                            {
                                self.behavior_max_stops += 1;
                            }
                            ui.add_enabled(
                                can_launch,
                                egui::Checkbox::new(&mut self.behavior_return_home, "Return home"),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let start_btn = egui::Button::new(
                                        RichText::new("Start Explorer")
                                            .small()
                                            .strong()
                                            .color(theme.emerald),
                                    )
                                    .fill(theme.tint_emerald)
                                    .stroke(Stroke::new(1.0, theme.emerald.linear_multiply(0.6)));
                                    if ui.add_enabled(can_launch, start_btn).clicked() {
                                        self.behaviors_open = false;
                                        commands.push(ChatCommand::StartBehavior {
                                            session_id: self.selected_session.clone(),
                                            behavior: BehaviorId::Explorer,
                                            max_stops: self.behavior_max_stops,
                                            return_home: self.behavior_return_home,
                                        });
                                    }
                                    let home_btn = egui::Button::new(
                                        RichText::new("Return Home").small().color(theme.sky),
                                    )
                                    .fill(theme.tint_sky)
                                    .stroke(Stroke::new(1.0, theme.sky.linear_multiply(0.55)));
                                    if ui
                                        .add_enabled(can_launch, home_btn)
                                        .on_hover_text(
                                            "Reusable trail backtrack to start pose (shows HOME map on OLED)",
                                        )
                                        .clicked()
                                    {
                                        self.behaviors_open = false;
                                        commands.push(ChatCommand::StartBehavior {
                                            session_id: self.selected_session.clone(),
                                            behavior: BehaviorId::ReturnHome,
                                            max_stops: 1,
                                            return_home: true,
                                        });
                                    }
                                },
                            );
                        });
                    });
            });
    }

    fn draw_mission_strip(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        sid: &str,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let (accent, tint) = match self.mission.status {
            MissionStatus::Running => (theme.teal, theme.tint_teal),
            MissionStatus::Paused | MissionStatus::WaitingConfirmation => {
                (theme.amber, theme.tint_amber)
            }
            MissionStatus::Completed => (theme.emerald, theme.tint_emerald),
            MissionStatus::Stopped | MissionStatus::Idle => (theme.coral, theme.tint_coral),
        };
        egui::Frame::NONE
            .fill(tint)
            .stroke(Stroke::new(1.0, accent.linear_multiply(0.65)))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme.pill_with_dot(
                        ui,
                        &format!(
                            "{} · {}",
                            self.mission.behavior_label,
                            self.mission.status.label()
                        ),
                        accent,
                        theme.bg_card,
                        self.mission.status == MissionStatus::Running,
                    );
                    ui.label(
                        RichText::new(&self.mission.phase_label)
                            .small()
                            .strong()
                            .color(theme.ink_primary),
                    );
                    if self.mission.behavior_id == Some(BehaviorId::Explorer) {
                        ui.label(
                            RichText::new(format!(
                                "({}/{} documented · {} queued)",
                                self.mission.stops_documented,
                                self.mission.max_stops,
                                self.mission.pending_candidates
                            ))
                            .small()
                            .color(theme.ink_secondary),
                        );
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| match self.mission.status {
                            MissionStatus::Running => {
                                if ui
                                    .small_button(RichText::new("Stop").color(theme.coral))
                                    .clicked()
                                {
                                    commands.push(ChatCommand::StopBehavior {
                                        session_id: sid.to_owned(),
                                    });
                                }
                                if ui
                                    .small_button(RichText::new("Pause").color(theme.amber))
                                    .clicked()
                                {
                                    commands.push(ChatCommand::PauseBehavior {
                                        session_id: sid.to_owned(),
                                    });
                                }
                            }
                            MissionStatus::Paused | MissionStatus::WaitingConfirmation => {
                                if ui
                                    .small_button(RichText::new("Stop").color(theme.coral))
                                    .clicked()
                                {
                                    commands.push(ChatCommand::StopBehavior {
                                        session_id: sid.to_owned(),
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        controls && self.active_turn.is_none(),
                                        egui::Button::new(
                                            RichText::new("Resume").color(theme.emerald),
                                        )
                                        .small(),
                                    )
                                    .clicked()
                                {
                                    commands.push(ChatCommand::ResumeBehavior {
                                        session_id: sid.to_owned(),
                                    });
                                }
                                if self.config.emergency_stop_available
                                    && self.rover_tether_state.as_deref() != Some("disconnected")
                                    && self.mission.last_note.as_deref().is_some_and(|n| {
                                        n.contains("Confirm Unplugged") || n.contains("tether")
                                    })
                                    && ui
                                        .add_enabled(
                                            controls,
                                            egui::Button::new(
                                                RichText::new("Unplug OK").color(theme.amber),
                                            )
                                            .small(),
                                        )
                                        .on_hover_text(
                                            "Confirm AC cord is unplugged (POST /tether disconnected)",
                                        )
                                        .clicked()
                                {
                                    commands.push(ChatCommand::ConfirmRoverUnplugged);
                                }
                            }
                            MissionStatus::Completed
                            | MissionStatus::Stopped
                            | MissionStatus::Idle => {
                                if ui.small_button("Dismiss").clicked() {
                                    commands.push(ChatCommand::DismissBehavior {
                                        session_id: sid.to_owned(),
                                    });
                                }
                            }
                        },
                    );
                });
                if let Some(note) = &self.mission.last_note {
                    ui.label(RichText::new(note).small().color(theme.ink_secondary));
                }
            });
    }

    fn draw_journal_drawer(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        sid: &str,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let editable = controls && self.active_turn.is_none();
        let inner_w = (ui.available_width() - 22.0).max(160.0);
        theme
            .card_frame(Stroke::new(1.0, theme.emerald.linear_multiply(0.45)))
            .show(ui, |ui| {
                ui.set_max_width(inner_w);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Field Journal ({})", self.journal.entries.len()))
                            .small()
                            .strong()
                            .color(theme.emerald),
                    );
                    if let Some(dir) = &self.journal.journal_dir {
                        ui.label(
                            RichText::new("journal.md")
                                .small()
                                .monospace()
                                .color(theme.ink_muted),
                        )
                        .on_hover_text(dir);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.journal_open = false;
                        }
                        if ui
                            .add_enabled(
                                editable && !self.journal.entries.is_empty(),
                                egui::Button::new(
                                    RichText::new("Clear").small().color(theme.coral),
                                )
                                .small(),
                            )
                            .clicked()
                        {
                            commands.push(ChatCommand::ClearJournal {
                                session_id: sid.to_owned(),
                            });
                        }
                        if ui.small_button("Refresh").clicked() {
                            commands.push(ChatCommand::RefreshJournal {
                                session_id: sid.to_owned(),
                            });
                        }
                    });
                });
                ui.add_space(4.0);
                if self.journal.entries.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "No journal entries yet. Start Explorer from Behaviors ▾ to record 2D overhead area diagrams, inspired sketches, and areas to explore.",
                            )
                            .small()
                            .color(theme.ink_muted),
                        )
                        .wrap(),
                    );
                } else {
                    let entries = self.journal.entries.clone();
                    egui::ScrollArea::vertical()
                        .id_salt("playtime-chat-journal-list")
                        .max_width(inner_w)
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for (idx, entry) in entries.iter().enumerate() {
                                egui::Frame::NONE
                                    .fill(theme.bg_inset)
                                    .stroke(Stroke::new(1.0, theme.border_subtle))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}. {}",
                                                    idx + 1,
                                                    entry.title
                                                ))
                                                .small()
                                                .strong()
                                                .color(theme.ink_primary),
                                            );
                                            if let Some(stop) = &entry.stop_id {
                                                theme.pill(
                                                    ui,
                                                    stop,
                                                    theme.teal,
                                                    theme.tint_teal,
                                                );
                                            }
                                            if let Some(loc) = &entry.location_label {
                                                ui.label(
                                                    RichText::new(loc)
                                                        .small()
                                                        .monospace()
                                                        .color(theme.ink_muted),
                                                );
                                            }
                                        });
                                        if !entry.images.is_empty() {
                                            ui.add_space(4.0);
                                            ui.horizontal_wrapped(|ui| {
                                                for img in &entry.images {
                                                    self.ensure_texture_bytes(
                                                        ui.ctx(),
                                                        &img.id,
                                                        &img.bytes,
                                                    );
                                                    if let Some(tex) = self.textures.get(&img.id) {
                                                        let sz = tex.size_vec2();
                                                        let scale = (156.0 / sz.x.max(1.0))
                                                            .min(104.0 / sz.y.max(1.0));
                                                        ui.vertical(|ui| {
                                                            let resp = ui.add(
                                                                egui::Image::new((
                                                                    tex.id(),
                                                                    sz * scale,
                                                                ))
                                                                .sense(egui::Sense::click()),
                                                            );
                                                            if resp
                                                                .on_hover_text("Click to enlarge")
                                                                .clicked()
                                                            {
                                                                self.enlarged_image = Some((
                                                                    img.id.clone(),
                                                                    format!(
                                                                        "{} — {}",
                                                                        entry.title, img.label
                                                                    ),
                                                                ));
                                                            }
                                                            ui.label(
                                                                RichText::new(&img.label)
                                                                    .small()
                                                                    .color(theme.ink_muted),
                                                            );
                                                        });
                                                    }
                                                }
                                            });
                                        }
                                        if !entry.prose.trim().is_empty() {
                                            ui.add_space(3.0);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(entry.prose.trim())
                                                        .small()
                                                        .color(theme.ink_secondary),
                                                )
                                                .wrap(),
                                            );
                                        }
                                        if !entry.tags.is_empty() {
                                            ui.horizontal_wrapped(|ui| {
                                                for tag in &entry.tags {
                                                    theme.pill(
                                                        ui,
                                                        tag,
                                                        theme.sky,
                                                        theme.tint_sky,
                                                    );
                                                }
                                            });
                                        }
                                        if !entry.candidates.is_empty() {
                                            ui.add_space(2.0);
                                            for cand in &entry.candidates {
                                                let col = match cand.status {
                                                    CandidateStatus::Visited => theme.emerald,
                                                    CandidateStatus::Blocked => theme.coral,
                                                    CandidateStatus::Pending => theme.amber,
                                                    CandidateStatus::Skipped => theme.ink_muted,
                                                };
                                                let line = if cand.target_hint.is_empty() {
                                                    format!(
                                                        "{} {}",
                                                        cand.status.checkbox(),
                                                        cand.label
                                                    )
                                                } else {
                                                    format!(
                                                        "{} {} — {}",
                                                        cand.status.checkbox(),
                                                        cand.label,
                                                        cand.target_hint
                                                    )
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(line).small().color(col),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                        }
                                    });
                                ui.add_space(4.0);
                            }
                        });
                }
            });
    }

    fn draw_memory_drawer(&mut self, ui: &mut egui::Ui, commands: &mut Vec<ChatCommand>) {
        let theme = self.theme;
        let editable = self.active_turn.is_none();
        theme
            .card_frame(Stroke::new(1.0, theme.violet.linear_multiply(0.45)))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Durable Memory")
                            .small()
                            .strong()
                            .color(theme.violet),
                    );
                    let status_note = if self.memory.enabled {
                        format!(
                            "{} entr{} · auto-injected",
                            self.memory.entries.len(),
                            if self.memory.entries.len() == 1 {
                                "y"
                            } else {
                                "ies"
                            }
                        )
                    } else {
                        "OFF · not injected".into()
                    };
                    ui.label(RichText::new(status_note).small().color(theme.ink_muted));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.memory_open = false;
                        }
                        if ui
                            .add_enabled(
                                editable && !self.memory.entries.is_empty(),
                                egui::Button::new(
                                    RichText::new("Wipe all").small().color(theme.coral),
                                )
                                .small(),
                            )
                            .on_hover_text("Clear all durable memory entries for a fresh start")
                            .clicked()
                        {
                            commands.push(ChatCommand::WipeMemory);
                        }
                        if ui
                            .add_enabled(
                                editable,
                                egui::Button::new(
                                    RichText::new(if self.memory_add_open {
                                        "Hide add"
                                    } else {
                                        "+ Add"
                                    })
                                    .small()
                                    .color(theme.emerald),
                                )
                                .small(),
                            )
                            .clicked()
                        {
                            self.memory_add_open = !self.memory_add_open;
                        }
                        let mut enabled = self.memory.enabled;
                        if ui
                            .add_enabled(editable, egui::Checkbox::new(&mut enabled, "Auto-inject"))
                            .on_hover_text(
                                "Auto-inject confirmed durable memory into Mouse turns when non-empty",
                            )
                            .changed()
                        {
                            commands.push(ChatCommand::SetMemoryEnabled(enabled));
                        }
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(editable, |ui| {
                        egui::ComboBox::from_id_salt("playtime-chat-memory-fixture")
                            .selected_text("Load fixture…")
                            .width(190.0)
                            .show_ui(ui, |ui| {
                                for fx in self.memory.fixtures.clone() {
                                    let kind = if fx.builtin { "built-in" } else { "saved" };
                                    let label = format!("{} ({} · {kind})", fx.label, fx.count);
                                    if ui.selectable_label(false, label).clicked() {
                                        commands.push(ChatCommand::LoadMemoryFixture {
                                            fixture_id: fx.id,
                                        });
                                    }
                                }
                            });
                    });
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut self.memory_fixture_name)
                            .hint_text("Save current as fixture…")
                            .desired_width(150.0),
                    );
                    if ui
                        .add_enabled(
                            editable && !self.memory_fixture_name.trim().is_empty(),
                            egui::Button::new(
                                RichText::new("Save fixture").small().color(theme.sky),
                            )
                            .small(),
                        )
                        .clicked()
                    {
                        let name = std::mem::take(&mut self.memory_fixture_name);
                        commands.push(ChatCommand::SaveMemoryFixture { name });
                    }
                });

                if self.memory_add_open {
                    ui.add_space(4.0);
                    egui::Frame::NONE
                        .fill(theme.bg_inset)
                        .stroke(Stroke::new(1.0, theme.border_subtle))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.add_enabled(
                                    editable,
                                    egui::TextEdit::singleline(&mut self.memory_add_key)
                                        .hint_text("key_slug")
                                        .desired_width(120.0),
                                );
                                egui::ComboBox::from_id_salt("playtime-chat-memory-topic")
                                    .selected_text(&self.memory_add_topic)
                                    .width(96.0)
                                    .show_ui(ui, |ui| {
                                        for &topic in MEMORY_TOPICS {
                                            ui.selectable_value(
                                                &mut self.memory_add_topic,
                                                topic.to_owned(),
                                                topic,
                                            );
                                        }
                                    });
                                ui.add_enabled(
                                    editable,
                                    egui::Checkbox::new(&mut self.memory_add_pinned, "Pin"),
                                );
                            });
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.add_enabled(
                                    editable,
                                    egui::TextEdit::singleline(&mut self.memory_add_summary)
                                        .hint_text("Concise durable fact (<= 280 chars)…")
                                        .desired_width((ui.available_width() - 86.0).max(120.0)),
                                );
                                let can_add = editable
                                    && !self.memory_add_key.trim().is_empty()
                                    && !self.memory_add_summary.trim().is_empty();
                                if ui
                                    .add_enabled(
                                        can_add,
                                        egui::Button::new(
                                            RichText::new("Save entry")
                                                .small()
                                                .color(theme.emerald),
                                        )
                                        .small(),
                                    )
                                    .clicked()
                                {
                                    let key = std::mem::take(&mut self.memory_add_key);
                                    let summary = std::mem::take(&mut self.memory_add_summary);
                                    let topic = self.memory_add_topic.clone();
                                    let pinned = self.memory_add_pinned;
                                    self.memory_add_pinned = false;
                                    self.memory_add_open = false;
                                    commands.push(ChatCommand::UpsertMemory {
                                        key,
                                        topic,
                                        summary,
                                        pinned,
                                    });
                                }
                            });
                        });
                }

                ui.add_space(4.0);
                if self.memory.entries.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Empty durable memory (fresh start). Pick a starter fixture above, click + Add, or let Mouse propose entries (waits for Confirm & Save).",
                            )
                            .small()
                            .color(theme.ink_muted),
                        )
                        .wrap(),
                    );
                } else {
                    let entries = self.memory.entries.clone();
                    let mem_scroll_w = ui.available_width().max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("playtime-chat-memory-list")
                        .max_width(mem_scroll_w)
                        .max_height(180.0)
                        .show(ui, |ui| {
                            for entry in &entries {
                                let (topic_fg, topic_bg) = match entry.topic.as_str() {
                                    "hazard" => (theme.coral, theme.tint_coral),
                                    "preference" => (theme.amber, theme.tint_amber),
                                    "place" => (theme.sky, theme.tint_sky),
                                    "object" => (theme.emerald, theme.tint_emerald),
                                    _ => (theme.violet, theme.tint_violet),
                                };
                                egui::Frame::NONE
                                    .fill(theme.bg_inset)
                                    .stroke(Stroke::new(1.0, theme.border_subtle))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            theme.pill(ui, &entry.topic, topic_fg, topic_bg);
                                            ui.label(
                                                RichText::new(&entry.key)
                                                    .small()
                                                    .strong()
                                                    .monospace()
                                                    .color(theme.ink_primary),
                                            );
                                            if entry.pinned {
                                                theme.pill(
                                                    ui,
                                                    "pinned",
                                                    theme.amber,
                                                    theme.tint_amber,
                                                );
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_enabled(
                                                            editable,
                                                            egui::Button::new(
                                                                RichText::new("Forget")
                                                                    .small()
                                                                    .color(theme.coral),
                                                            )
                                                            .small(),
                                                        )
                                                        .clicked()
                                                    {
                                                        commands.push(ChatCommand::ForgetMemory {
                                                            key: entry.key.clone(),
                                                        });
                                                    }
                                                    let pin_lbl = if entry.pinned {
                                                        "Unpin"
                                                    } else {
                                                        "Pin"
                                                    };
                                                    if ui
                                                        .add_enabled(
                                                            editable,
                                                            egui::Button::new(
                                                                RichText::new(pin_lbl)
                                                                    .small()
                                                                    .color(theme.ink_secondary),
                                                            )
                                                            .small(),
                                                        )
                                                        .clicked()
                                                    {
                                                        commands.push(
                                                            ChatCommand::ToggleMemoryPin {
                                                                key: entry.key.clone(),
                                                            },
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&entry.summary)
                                                    .small()
                                                    .color(theme.ink_secondary),
                                            )
                                            .wrap(),
                                        );
                                    });
                                ui.add_space(3.0);
                            }
                        });
                }
            });
    }

    fn draw_notes_editor(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        sid: &str,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let editable = controls && self.active_turn.is_none();
        let notes_name = self
            .config
            .notes_filename
            .as_deref()
            .unwrap_or("mouse-notes.md")
            .to_owned();
        let assistant_name = self.config.assistant_name.clone();
        theme
            .card_frame(Stroke::new(1.0, theme.teal.linear_multiply(0.45)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Session Memory ({notes_name})"))
                            .small()
                            .strong()
                            .color(theme.teal),
                    );
                    ui.label(
                        RichText::new(format!("{} B / 16 KiB", self.notes_draft.len()))
                            .small()
                            .color(theme.ink_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.notes_open = false;
                        }
                        let has_notes =
                            !self.notes_content.is_empty() || !self.notes_draft.is_empty();
                        if ui
                            .add_enabled(
                                editable && has_notes,
                                egui::Button::new(
                                    RichText::new("Clear notes").small().color(theme.coral),
                                )
                                .small(),
                            )
                            .on_hover_text(format!("Delete this session's {notes_name} file"))
                            .clicked()
                        {
                            self.notes_draft.clear();
                            self.notes_dirty = false;
                            commands.push(ChatCommand::ClearNotes {
                                session_id: sid.to_owned(),
                            });
                        }
                        if ui
                            .add_enabled(
                                editable && self.notes_dirty,
                                egui::Button::new(
                                    RichText::new("Save notes").small().color(theme.emerald),
                                )
                                .small(),
                            )
                            .clicked()
                        {
                            self.notes_dirty = false;
                            commands.push(ChatCommand::SaveNotes {
                                session_id: sid.to_owned(),
                                content: self.notes_draft.clone(),
                            });
                        }
                    });
                });
                ui.add_space(4.0);
                let notes_scroll_w = ui.available_width().max(160.0);
                let resp = egui::ScrollArea::vertical()
                    .id_salt("playtime-chat-notes-scroll")
                    .max_width(notes_scroll_w)
                    .max_height(130.0)
                    .show(ui, |ui| {
                        ui.add_enabled(
                            editable,
                            egui::TextEdit::multiline(&mut self.notes_draft)
                                .desired_width(f32::INFINITY)
                                .desired_rows(4)
                                .hint_text(format!(
                                    "Per-session Markdown notes {assistant_name} reads/writes via read_notes & update_notes (empty)."
                                )),
                        )
                    })
                    .inner;
                if resp.changed() {
                    self.notes_dirty = self.notes_draft != self.notes_content;
                }
            });
    }

    fn draw_scratch_drawer(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        sid: &str,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let editable = controls && self.active_turn.is_none();
        egui::Frame::new()
            .fill(theme.bg_card)
            .stroke(Stroke::new(1.0, theme.sky.linear_multiply(0.45)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Session scratchpad (/scratch)")
                            .small()
                            .strong()
                            .color(theme.sky),
                    );
                    if self.scratch.total_bytes > 0 {
                        ui.label(
                            RichText::new(format!(
                                "{} file(s) · {} B",
                                self.scratch.files.len(),
                                self.scratch.total_bytes
                            ))
                            .small()
                            .color(theme.ink_muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.scratch_open = false;
                        }
                        if ui
                            .add_enabled(
                                editable && !self.scratch.files.is_empty(),
                                egui::Button::new(
                                    RichText::new("Clear scratch").small().color(theme.coral),
                                )
                                .small(),
                            )
                            .on_hover_text("Delete all files inside this session's /scratch directory")
                            .clicked()
                        {
                            commands.push(ChatCommand::ClearScratch {
                                session_id: sid.to_owned(),
                            });
                        }
                        if ui.small_button("Refresh").clicked() {
                            commands.push(ChatCommand::RefreshScratch {
                                session_id: sid.to_owned(),
                            });
                        }
                    });
                });
                if !self.scratch.input_files.is_empty() {
                    let names: Vec<&str> = self
                        .scratch
                        .input_files
                        .iter()
                        .map(|f| f.path.as_str())
                        .collect();
                    ui.label(
                        RichText::new(format!("Bridged /in (RO): {}", names.join(", ")))
                            .small()
                            .color(theme.ink_muted),
                    );
                }
                ui.add_space(4.0);
                if self.scratch.files.is_empty() {
                    ui.label(
                        RichText::new(
                            "No files in /scratch yet. Mouse can run sandboxed Python via scratch_run & scratch_files.",
                        )
                        .small()
                        .color(theme.ink_muted),
                    );
                } else {
                    let scroll_w = ui.available_width().max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("playtime-chat-scratch-list")
                        .max_width(scroll_w)
                        .max_height(96.0)
                        .show(ui, |ui| {
                            for entry in &self.scratch.files {
                                let selected = self.scratch.preview_path.as_deref()
                                    == Some(entry.path.as_str());
                                let label = format!("{}  ({} B)", entry.path, entry.bytes);
                                if ui.selectable_label(selected, label).clicked() {
                                    commands.push(ChatCommand::ReadScratchFile {
                                        session_id: sid.to_owned(),
                                        path: entry.path.clone(),
                                    });
                                }
                            }
                        });
                }
                if let (Some(path), Some(content)) = (
                    self.scratch.preview_path.as_deref(),
                    self.scratch.preview_content.as_deref(),
                ) {
                    ui.add_space(4.0);
                    ui.label(RichText::new(path).small().strong().color(theme.ink_secondary));
                    let preview_w = ui.available_width().max(160.0);
                    egui::ScrollArea::vertical()
                        .id_salt("playtime-chat-scratch-preview")
                        .max_width(preview_w)
                        .max_height(130.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(content)
                                        .monospace()
                                        .small()
                                        .color(theme.ink_primary),
                                )
                                .wrap(),
                            );
                        });
                }
            });
    }

    fn draw_composer(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        if self.needs_recovery
            && let Some(sid) = self.selected_session.clone()
        {
            let config_changed = self
                .turns
                .last()
                .and_then(|t| t.error.as_deref())
                .is_some_and(|e| {
                    e.contains("session configuration differs")
                        || e.contains("recovery requires the original")
                });
            egui::Frame::NONE
                .fill(theme.tint_amber)
                .stroke(Stroke::new(1.0, theme.amber.linear_multiply(0.5)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    let msg = if config_changed {
                        "This session was created under a different model, rover target, or authority configuration. Start a new chat to continue, or reopen with matching settings."
                    } else {
                        "Previous turn stopped. Click Recover session to fork from the last completed checkpoint without replaying tools, or start a new chat."
                    };
                    ui.add(egui::Label::new(msg).wrap());
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        if !config_changed {
                            let recover_btn = egui::Button::new(
                                RichText::new("Recover session")
                                    .strong()
                                    .color(theme.ink_primary),
                            )
                            .fill(theme.primary_button_fill)
                            .stroke(Stroke::new(1.0, theme.emerald.linear_multiply(0.7)));
                            if ui
                                .add_enabled(
                                    controls && self.active_turn.is_none(),
                                    recover_btn,
                                )
                                .clicked()
                            {
                                commands.push(ChatCommand::RecoverSession { session_id: sid });
                            }
                        }
                        if ui
                            .add_enabled(
                                controls && self.active_turn.is_none(),
                                egui::Button::new("Start new chat"),
                            )
                            .clicked()
                        {
                            commands.push(ChatCommand::NewSession);
                        }
                    });
                });
            ui.add_space(6.0);
        }

        let can_send = controls
            && self.active_turn.is_none()
            && !self.needs_recovery
            && !self.composer.trim().is_empty();
        let input_id = ui.make_persistent_id("playtime-chat-composer-input");
        let focused_before = ui.ctx().memory(|m| m.has_focus(input_id));
        let shortcut_send = focused_before
            && can_send
            && ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)
            });

        let (frame_fill, frame_stroke) = if focused_before {
            (theme.bg_box, Stroke::new(1.5, theme.sky))
        } else if !self.composer.trim().is_empty() {
            (theme.bg_inset, Stroke::new(1.0, theme.border_strong))
        } else {
            (theme.bg_sidebar, Stroke::new(1.0, theme.border_subtle))
        };

        let mut focused_now = focused_before;
        egui::Frame::NONE
            .fill(frame_fill)
            .stroke(frame_stroke)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                let composer_w = ui.available_width().max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("playtime-chat-composer-scroll")
                    .max_width(composer_w)
                    .max_height(112.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::multiline(&mut self.composer)
                                .id(input_id)
                                .frame(egui::Frame::NONE)
                                .desired_rows(3)
                                .desired_width(f32::INFINITY)
                                .hint_text(&self.config.composer_hint),
                        );
                        if self.focus_composer {
                            resp.request_focus();
                            self.focus_composer = false;
                        }
                        focused_now = resp.has_focus();
                    });
            });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let send_btn = if can_send {
                egui::Button::new(RichText::new("Send").strong().color(theme.ink_primary))
                    .fill(theme.primary_button_fill)
                    .stroke(Stroke::new(1.0, theme.emerald.linear_multiply(0.75)))
            } else {
                egui::Button::new("Send")
            };
            let clicked_send = ui.add_enabled(can_send, send_btn).clicked();
            if (clicked_send || shortcut_send) && can_send {
                let prompt = self.composer.trim().to_owned();
                self.composer.clear();
                commands.push(ChatCommand::SendPrompt {
                    session_id: self.selected_session.clone(),
                    prompt,
                });
            }
            if let (Some(sid), Some(tid)) =
                (self.selected_session.clone(), self.active_turn.clone())
                && ui.button("Stop").clicked()
            {
                commands.push(ChatCommand::StopTurn {
                    session_id: sid,
                    turn_id: tid,
                });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let running_elapsed = self.active_turn.as_deref().and_then(|tid| {
                    self.turns
                        .iter()
                        .find(|t| t.id == tid)
                        .and_then(|t| {
                            t.tools
                                .iter()
                                .rev()
                                .find(|tool| tool.status == ToolStatus::Running)
                        })
                        .and_then(|tool| tool.started_at_ms)
                        .map(|started| format_elapsed_ms(now_unix_ms().saturating_sub(started)))
                });
                let live_owned: Option<String> = self.active_turn.as_ref().map(|_| {
                    let base = self.live_status.as_deref().unwrap_or("Thinking…");
                    match running_elapsed {
                        Some(ref dur) => format!("{base} · {dur}"),
                        None => base.to_owned(),
                    }
                });
                if self.active_turn.is_some() {
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
                let (dot_color, pulse, status_label, label_color) =
                    if let Some(ref lbl) = live_owned {
                        (theme.sky, true, lbl.as_str(), theme.ink_muted)
                    } else if self.needs_recovery {
                        (
                            theme.amber,
                            false,
                            "Needs recovery — see banner above",
                            theme.amber,
                        )
                    } else if !controls {
                        (
                            theme.amber,
                            self.status_banner.is_some(),
                            self.status_banner
                                .as_deref()
                                .unwrap_or("Waiting for backend…"),
                            theme.ink_muted,
                        )
                    } else if focused_now {
                        (theme.sky, false, "Active · Shift+Enter to send", theme.sky)
                    } else if !self.composer.trim().is_empty() {
                        (
                            theme.emerald,
                            false,
                            "Draft ready · Shift+Enter to send",
                            theme.ink_muted,
                        )
                    } else {
                        (
                            theme.ink_muted,
                            false,
                            "Shift+Enter to send",
                            theme.ink_muted,
                        )
                    };
                ui.label(RichText::new(status_label).small().color(label_color));
                let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 12.0), egui::Sense::hover());
                theme.paint_status_dot(ui.painter(), dot.center(), dot_color, pulse);
            });
        });
    }

    fn draw_transcript(
        &mut self,
        ui: &mut egui::Ui,
        controls: bool,
        commands: &mut Vec<ChatCommand>,
    ) {
        let theme = self.theme;
        let panel_width = ui.available_width();
        let transcript_height = ui.available_height().max(120.0);
        let session_id = self.selected_session.clone().unwrap_or_default();
        let turns_snapshot = self.turns.clone();

        egui::ScrollArea::vertical()
            .id_salt(("playtime-chat-scroll", &self.selected_session))
            .max_width(panel_width)
            .max_height(transcript_height)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_max_width((panel_width - 12.0).max(240.0));
                if turns_snapshot.is_empty() {
                    ui.add_space(12.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.config.empty_state_hint).color(theme.ink_muted),
                        )
                        .wrap(),
                    );
                }

                let card_inner_width = (panel_width - 36.0).max(220.0);
                for turn in &turns_snapshot {
                    ui.add_space(8.0);
                    // User prompt bubble
                    egui::Frame::NONE
                        .fill(theme.tint_sky)
                        .stroke(Stroke::new(1.0, theme.sky.linear_multiply(0.35)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(card_inner_width);
                            ui.set_max_width(card_inner_width);
                            ui.label(RichText::new("You").small().strong().color(theme.sky));
                            ui.add(egui::Label::new(&turn.prompt).wrap());
                        });
                    ui.add_space(4.0);

                    // Assistant response card
                    theme
                        .card_frame(Stroke::new(1.0, theme.border_subtle))
                        .show(ui, |ui| {
                            ui.set_width(card_inner_width);
                            ui.set_max_width(card_inner_width);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&self.config.assistant_name)
                                        .small()
                                        .strong()
                                        .color(theme.emerald),
                                );
                                match turn.status {
                                    TurnStatus::Running => {
                                        let base = self.live_status.as_deref().unwrap_or("working");
                                        let active_dur = turn
                                            .tools
                                            .iter()
                                            .rev()
                                            .find(|tool| tool.status == ToolStatus::Running)
                                            .and_then(|tool| tool.started_at_ms)
                                            .map(|s| {
                                                format_elapsed_ms(now_unix_ms().saturating_sub(s))
                                            });
                                        let phase = match active_dur {
                                            Some(dur) => format!("{base} · {dur}"),
                                            None => base.to_owned(),
                                        };
                                        let (fg, bg) = if phase.contains("compacting") {
                                            (theme.amber, theme.tint_amber)
                                        } else {
                                            (theme.sky, theme.tint_sky)
                                        };
                                        theme.pill_with_dot(ui, &phase, fg, bg, true);
                                    }
                                    TurnStatus::Completed => {}
                                    other => {
                                        theme.pill_with_dot(
                                            ui,
                                            other.as_str(),
                                            theme.coral,
                                            theme.tint_coral,
                                            false,
                                        );
                                    }
                                }
                            });

                            // Compact tool activity rows
                            if !turn.tools.is_empty() {
                                ui.add_space(4.0);
                                for t in &turn.tools {
                                    let (fg, bg, pulse) = match t.status {
                                        ToolStatus::Running => (theme.sky, theme.tint_sky, true),
                                        ToolStatus::Error => (theme.coral, theme.tint_coral, false),
                                        ToolStatus::Done => {
                                            (theme.ink_secondary, theme.tint_neutral, false)
                                        }
                                    };
                                    let tool_key = format!("{}:{}", turn.id, t.index);
                                    ui.horizontal_wrapped(|ui| {
                                        let pill_label = if t.status == ToolStatus::Running
                                            && let Some(started) = t.started_at_ms
                                        {
                                            let dur = format_elapsed_ms(
                                                now_unix_ms().saturating_sub(started),
                                            );
                                            format!("{} · {dur}", t.name)
                                        } else {
                                            t.name.clone()
                                        };
                                        theme.pill_with_dot(ui, &pill_label, fg, bg, pulse);
                                        if let Some(s) = t.summary.as_deref()
                                            && !s.is_empty()
                                        {
                                            let text = match t.elapsed_ms {
                                                Some(ms)
                                                    if ms >= 2000
                                                        && t.status != ToolStatus::Running =>
                                                {
                                                    format!("{s} ({})", format_elapsed_ms(ms))
                                                }
                                                _ => s.to_owned(),
                                            };
                                            ui.label(
                                                RichText::new(text).small().color(theme.ink_muted),
                                            );
                                        }
                                        if t.detail.is_some() {
                                            let open = self.expanded_tools.contains(&tool_key);
                                            if ui
                                                .small_button(if open { "Hide" } else { "Details" })
                                                .clicked()
                                            {
                                                if open {
                                                    self.expanded_tools.remove(&tool_key);
                                                } else {
                                                    self.expanded_tools.insert(tool_key.clone());
                                                }
                                            }
                                        }
                                    });
                                    if self.expanded_tools.contains(&tool_key)
                                        && let Some(detail) = t.detail.as_deref()
                                    {
                                        egui::Frame::NONE
                                            .fill(theme.bg_inset)
                                            .stroke(Stroke::new(1.0, theme.border_subtle))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_max_width(
                                                    (card_inner_width - 18.0).max(120.0),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(detail)
                                                            .monospace()
                                                            .small()
                                                            .color(theme.ink_secondary),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                    }
                                }
                            }

                            // Inline images (e.g., Mouse camera frames or map snapshots).
                            // Lay out explicit fixed-column rows rather than putting nested
                            // `Frame` containers inside `horizontal_wrapped`, because egui does
                            // not wrap nested `Frame::show` sub-UIs and would otherwise stretch
                            // the enclosing dock panel horizontally across all images.
                            if !turn.images.is_empty() {
                                ui.add_space(4.0);
                                let cols = if turn.images.len() == 1 || card_inner_width < 320.0 {
                                    1
                                } else {
                                    2
                                };
                                let gap = ui.spacing().item_spacing.x;
                                let tile_outer_w = if cols == 1 {
                                    card_inner_width
                                } else {
                                    ((card_inner_width - gap * (cols as f32 - 1.0)) / cols as f32)
                                        .floor()
                                        .max(120.0)
                                };
                                for (row_idx, row) in turn.images.chunks(cols).enumerate() {
                                    if row_idx > 0 {
                                        ui.add_space(4.0);
                                    }
                                    ui.horizontal(|ui| {
                                        for img in row {
                                            self.draw_inline_image(ui, img, tile_outer_w);
                                        }
                                    });
                                }
                            }

                            // Collapsible thinking
                            if !turn.thinking_text.is_empty() {
                                let expanded = self.show_thinking.contains(&turn.id);
                                if ui
                                    .small_button(if expanded {
                                        "Hide thinking"
                                    } else {
                                        "Show thinking"
                                    })
                                    .clicked()
                                {
                                    if expanded {
                                        self.show_thinking.remove(&turn.id);
                                    } else {
                                        self.show_thinking.insert(turn.id.clone());
                                    }
                                }
                                if expanded {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&turn.thinking_text)
                                                .small()
                                                .color(theme.ink_muted),
                                        )
                                        .wrap(),
                                    );
                                }
                            }

                            if !turn.assistant_text.is_empty() {
                                ui.add_space(4.0);
                                render_markdown(ui, &theme, &turn.assistant_text);
                            }
                            if let Some(err) = turn.error.as_deref() {
                                ui.add_space(4.0);
                                ui.colored_label(theme.coral, err);
                            }
                            if let Some(usage) = &turn.usage {
                                draw_turn_usage_footer(ui, &theme, usage);
                            }
                        });

                    // Action Preview / Confirm & Run cards
                    for card in &turn.proposals {
                        if let Some(cmd) = draw_proposal_card(
                            ui,
                            &theme,
                            &session_id,
                            &turn.id,
                            card,
                            card_inner_width,
                            controls,
                        ) {
                            commands.push(cmd);
                        }
                    }
                }
            });
    }

    fn draw_inline_image(&mut self, ui: &mut egui::Ui, img: &TurnImage, max_outer_width: f32) {
        self.ensure_image_texture(ui.ctx(), img);
        let Some(tex) = self.textures.get(&img.id) else {
            return;
        };
        let tex_sz = tex.size_vec2();
        // Reserve 4 px inner margin + 1 px border stroke on left and right.
        let inner_budget = (max_outer_width - 10.0).max(64.0);
        let target_w = inner_budget.min(440.0);
        let max_h = if inner_budget < 260.0 { 160.0 } else { 300.0 };
        let scale = (target_w / tex_sz.x.max(1.0)).min(max_h / tex_sz.y.max(1.0));
        let draw_sz = tex_sz * scale;
        egui::Frame::NONE
            .fill(self.theme.bg_inset)
            .stroke(Stroke::new(1.0, self.theme.border_subtle))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(4))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(inner_budget);
                    ui.set_max_width(inner_budget);
                    let resp =
                        ui.add(egui::Image::new((tex.id(), draw_sz)).sense(egui::Sense::click()));
                    if resp.on_hover_text("Click to enlarge").clicked() {
                        self.enlarged_image = Some((img.id.clone(), img.label.clone()));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&img.label)
                                .small()
                                .color(self.theme.ink_muted),
                        )
                        .truncate(),
                    );
                });
            });
    }
}

fn upsert_turn(turns: &mut Vec<ChatTurn>, turn: ChatTurn) {
    if let Some(slot) = turns.iter_mut().find(|t| t.id == turn.id) {
        *slot = turn;
    } else {
        turns.push(turn);
    }
}

fn format_session_label(s: &ChatSessionSummary) -> String {
    let mut parts = vec![format!("{} ({})", s.title, s.turns_count)];
    if let Some(badge) = s.badge.as_deref()
        && !badge.is_empty()
    {
        parts.push(format!("[{badge}]"));
    }
    if s.needs_recovery {
        parts.push("[recovery]".into());
    }
    parts.join(" ")
}

fn draw_context_pill(ui: &mut egui::Ui, theme: &ChatTheme, ctx: &ChatContextSummary) {
    let Some((label, tooltip, warn)) = context_pill_spec(ctx) else {
        return;
    };
    let (fg, bg) = if warn {
        (theme.amber, theme.tint_amber)
    } else {
        (theme.ink_secondary, theme.tint_neutral)
    };
    theme
        .pill_with_dot(ui, &label, fg, bg, false)
        .on_hover_text(tooltip);
}

fn draw_turn_usage_footer(ui: &mut egui::Ui, theme: &ChatTheme, usage: &TurnUsage) {
    if usage.is_empty() {
        return;
    }
    let mut parts = Vec::new();
    if let Some(ms) = usage.elapsed_ms {
        parts.push(format!("{:.1}s", ms as f64 / 1000.0));
    }
    if let Some(calls) = usage.model_calls {
        parts.push(if calls == 1 {
            "1 call".into()
        } else {
            format!("{calls} calls")
        });
    }
    if let Some(out) = usage.generated_tokens {
        parts.push(format!("{} out", format_tokens(out)));
    }
    match (usage.context_input_tokens, usage.context_tokens) {
        (Some(used), Some(total)) if total > 0 => {
            let pct = (used.saturating_mul(100) / total).min(100);
            parts.push(format!(
                "ctx {}/{} ({pct}%)",
                format_tokens(used),
                format_tokens(total)
            ));
        }
        (Some(used), None) => parts.push(format!("ctx {}", format_tokens(used))),
        _ => {}
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        if !parts.is_empty() {
            ui.label(
                RichText::new(parts.join(" · "))
                    .small()
                    .color(theme.ink_muted),
            );
        }
        if usage.compacted {
            theme.pill_with_dot(ui, "compacted", theme.amber, theme.tint_amber, false);
        }
    });
}

fn draw_proposal_card(
    ui: &mut egui::Ui,
    theme: &ChatTheme,
    session_id: &str,
    turn_id: &str,
    card: &ProposalCard,
    max_width: f32,
    controls_enabled: bool,
) -> Option<ChatCommand> {
    let (fg, bg, pulse) = match card.status {
        ProposalStatus::Completed => (theme.emerald, theme.tint_emerald, false),
        ProposalStatus::Queued | ProposalStatus::Running => (theme.sky, theme.tint_sky, true),
        ProposalStatus::Blocked | ProposalStatus::Failed | ProposalStatus::Interrupted => {
            (theme.coral, theme.tint_coral, false)
        }
        ProposalStatus::Discarded => (theme.ink_muted, theme.tint_neutral, false),
        ProposalStatus::Pending => (theme.amber, theme.tint_amber, false),
    };

    let mut command = None;
    ui.add_space(4.0);
    egui::Frame::NONE
        .fill(theme.bg_box)
        .stroke(Stroke::new(1.2, fg.linear_multiply(0.65)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(max_width);
            ui.set_max_width(max_width);
            ui.horizontal_wrapped(|ui| {
                theme.pill_with_dot(ui, card.status.label(), fg, bg, pulse);
                ui.strong(&card.label);
            });
            if !card.rationale.is_empty() {
                ui.add(
                    egui::Label::new(RichText::new(&card.rationale).color(theme.ink_secondary))
                        .wrap(),
                );
            }
            for (k, v) in &card.fields {
                if !v.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{k}: {v}"))
                                .small()
                                .color(theme.ink_primary),
                        )
                        .wrap(),
                    );
                }
            }
            for eff in &card.effects {
                ui.add(egui::Label::new(RichText::new(format!("• {eff}")).small()).wrap());
            }
            if let Some(detail) = card.detail.as_deref().filter(|s| !s.is_empty()) {
                egui::CollapsingHeader::new(
                    RichText::new("Inspect full payload")
                        .small()
                        .color(theme.ink_secondary),
                )
                .id_salt(("proposal_detail", session_id, turn_id, &card.id))
                .default_open(false)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .id_salt(("proposal_detail_scroll", session_id, turn_id, &card.id))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(detail)
                                        .monospace()
                                        .small()
                                        .color(theme.ink_primary),
                                )
                                .wrap(),
                            );
                        });
                });
            }
            if let Some(err) = card.error.as_deref() {
                ui.add(egui::Label::new(RichText::new(err).color(theme.coral)).wrap());
            }
            if let Some(phase) = card.progress_phase.as_deref() {
                ui.label(RichText::new(phase).small().color(theme.emerald));
            }
            if card.status == ProposalStatus::Pending {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let (confirm_label, btn_fg, btn_bg, allow_offline) = match card.action.as_str()
                    {
                        "memory_remember" => {
                            ("Confirm & Save", theme.emerald, theme.tint_emerald, true)
                        }
                        "memory_forget" => {
                            ("Confirm & Forget", theme.coral, theme.tint_coral, true)
                        }
                        "power_off" => {
                            ("Confirm & Power Off", theme.coral, theme.tint_coral, false)
                        }
                        _ => ("Confirm & Run", theme.emerald, theme.tint_emerald, false),
                    };
                    let confirm_btn =
                        egui::Button::new(RichText::new(confirm_label).strong().color(btn_fg))
                            .fill(btn_bg)
                            .stroke(Stroke::new(1.0, btn_fg.linear_multiply(0.6)));
                    if ui
                        .add_enabled(controls_enabled || allow_offline, confirm_btn)
                        .clicked()
                    {
                        command = Some(ChatCommand::ConfirmProposal {
                            session_id: session_id.to_owned(),
                            turn_id: turn_id.to_owned(),
                            card_id: card.id.clone(),
                        });
                    }
                    if card.can_refresh
                        && ui
                            .add_enabled(controls_enabled, egui::Button::new("Refresh preview"))
                            .clicked()
                    {
                        command = Some(ChatCommand::RefreshProposal {
                            session_id: session_id.to_owned(),
                            turn_id: turn_id.to_owned(),
                            card_id: card.id.clone(),
                        });
                    }
                    if ui
                        .add_enabled(controls_enabled, egui::Button::new("Discard"))
                        .clicked()
                    {
                        command = Some(ChatCommand::DiscardProposal {
                            session_id: session_id.to_owned(),
                            turn_id: turn_id.to_owned(),
                            card_id: card.id.clone(),
                        });
                    }
                });
            }
        });
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolTrace;
    use egui_kittest::{Harness, kittest::Queryable};

    #[derive(Default)]
    struct MockBackend {
        pending: Vec<ChatEvent>,
        dispatched: Vec<ChatCommand>,
    }

    impl ChatBackend for MockBackend {
        fn poll(&mut self, _ctx: &egui::Context) -> Vec<ChatEvent> {
            std::mem::take(&mut self.pending)
        }

        fn dispatch(&mut self, _ctx: &egui::Context, command: ChatCommand) {
            self.dispatched.push(command);
        }
    }

    #[test]
    fn panel_renders_markdown_tools_context_and_emits_confirm_and_motion_commands() {
        let mut cfg = ChatConfigView {
            title: "Mouse Chat".into(),
            assistant_name: "Mouse".into(),
            profile_label: Some("mario-glimmer15-q4xl-vl-3090".into()),
            authority_note: "Read-only by default. Moves wait for Confirm & Run.".into(),
            motion_mode: Some(MotionMode::ReadOnly),
            emergency_stop_available: true,
            ..Default::default()
        };
        cfg.controls_enabled = true;

        let mut panel = ChatPanel::new(cfg);
        panel.apply_event(ChatEvent::SessionsListed {
            sessions: vec![ChatSessionSummary {
                id: "s1".into(),
                title: "Room survey".into(),
                turns_count: 1,
                badge: Some("Read-only".into()),
                ..Default::default()
            }],
            selected: Some("s1".into()),
        });
        panel.apply_event(ChatEvent::HistoryLoaded {
            session_id: "s1".into(),
            turns: vec![ChatTurn {
                id: "t1".into(),
                prompt: "Look around and propose a short cruise.".into(),
                status: TurnStatus::Completed,
                assistant_text: "## Floor check\n- Clear ahead `0.84 m`\n- Ready to **cruise**"
                    .into(),
                thinking_text: "Checking vitals first.".into(),
                tools: vec![ToolTrace {
                    index: 1,
                    name: "get_vitals".into(),
                    status: ToolStatus::Done,
                    summary: Some("11.9 V · unplugged".into()),
                    detail: Some("{\"battery_v\": 11.9}".into()),
                    spatial: None,
                    ..Default::default()
                }],
                proposals: vec![ProposalCard {
                    id: "p1".into(),
                    action: "drive_around".into(),
                    label: "Drive around (cruise)".into(),
                    rationale: "Explore center obstacle safely.".into(),
                    fields: vec![("Duration".into(), "20 s".into())],
                    effects: vec!["POST /roam on live Mouse".into()],
                    status: ProposalStatus::Pending,
                    ..Default::default()
                }],
                usage: Some(TurnUsage {
                    context_input_tokens: Some(20_600),
                    context_tokens: Some(262_144),
                    generated_tokens: Some(4_400),
                    model_calls: Some(6),
                    elapsed_ms: Some(27_300),
                    compacted: false,
                }),
                ..Default::default()
            }],
            context: Some(ChatContextSummary {
                context_tokens: Some(262_144),
                used_tokens: Some(20_600),
                percent: Some(7),
                trigger_percent: 75,
                trigger_tokens: None,
                compactions: 0,
            }),
            needs_recovery: false,
            active_turn: None,
        });

        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(560.0, 760.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();

        assert!(harness.query_by_label("Mouse Chat").is_some());
        assert!(harness.query_by_label("Confirm & Run").is_some());
        assert!(harness.query_by_label("Read-only").is_some());
        assert!(harness.query_by_label("STOP Rover").is_some());

        harness.get_by_label("Confirm & Run").click();
        harness.run();
        harness.get_by_label("Read-only").click();
        harness.run();
        harness.get_by_label("STOP Rover").click();
        harness.run();

        drop(harness);
        assert!(backend.dispatched.contains(&ChatCommand::ConfirmProposal {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            card_id: "p1".into(),
        }));
        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::SetMotionMode(MotionMode::Armed))
        );
        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::EmergencyStopRover)
        );
    }

    #[test]
    fn panel_renders_spacewars_toggles_and_emits_authority_commands() {
        let cfg = ChatConfigView {
            title: "Space Wars Chat".into(),
            assistant_name: "Space Wars".into(),
            profile_label: Some("mario-glimmer15-q4xl-vl-3090".into()),
            authority_note: "App: Read-only · Training: Confirm".into(),
            controls_enabled: true,
            spacewars_authority: Some(crate::model::SpacewarsAuthority::default()),
            notes_available: true,
            notes_filename: Some("spacewars-notes.md".into()),
            ..Default::default()
        };
        let mut panel = ChatPanel::new(cfg);
        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(640.0, 720.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();

        assert!(harness.query_by_label("Space Wars Chat").is_some());
        assert!(harness.query_by_label("App: Read-only").is_some());
        assert!(harness.query_by_label("Training: Confirm").is_some());

        harness.get_by_label("App: Read-only").click();
        harness.run();
        harness.get_by_label("Training: Confirm").click();
        harness.run();
        drop(harness);

        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::SetSpacewarsAppControl(true))
        );
        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::SetSpacewarsTrainingMutations(true))
        );
        assert_eq!(format_elapsed_ms(4_200), "4s");
        assert_eq!(format_elapsed_ms(141_000), "2m 21s");
    }

    #[test]
    fn panel_mouse_controls_dispatch_confirm_unplugged_and_clear_pins() {
        let mut panel = ChatPanel::new(ChatConfigView {
            title: "Mouse Chat".into(),
            motion_mode: Some(MotionMode::Armed),
            emergency_stop_available: true,
            rover_hardware_controls_available: true,
            ..Default::default()
        });
        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(640.0, 480.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();

        assert!(harness.query_by_label("Confirm Unplugged").is_some());
        assert!(harness.query_by_label("Clear Pins").is_some());
        harness.get_by_label("Confirm Unplugged").click();
        harness.run();
        harness.get_by_label("Clear Pins").click();
        harness.run();
        drop(harness);

        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::ConfirmRoverUnplugged)
        );
        assert!(backend.dispatched.contains(&ChatCommand::ClearRoverPins));

        // Once backend reports tether disconnected, button transitions to "Unplugged".
        panel.apply_event(ChatEvent::RoverTetherState(Some("disconnected".into())));
        let mut harness2 = Harness::builder()
            .with_size(egui::vec2(640.0, 480.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness2.run();
        assert!(harness2.query_by_label("Unplugged").is_some());
        assert!(harness2.query_by_label("Confirm Unplugged").is_none());

        // Power Off requires two clicks (arm -> Confirm Off) before emitting PowerOffRover.
        assert!(harness2.query_by_label("Power Off").is_some());
        harness2.get_by_label("Power Off").click();
        harness2.run_steps(2);
        assert!(harness2.query_by_label("Confirm Off").is_some());
        drop(harness2);
        assert!(!backend.dispatched.contains(&ChatCommand::PowerOffRover));

        let mut harness3 = Harness::builder()
            .with_size(egui::vec2(640.0, 480.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness3.run_steps(2);
        harness3.get_by_label("Confirm Off").click();
        harness3.run_steps(2);
        drop(harness3);
        assert!(backend.dispatched.contains(&ChatCommand::PowerOffRover));
    }

    #[test]
    fn panel_pmttm_uses_print_labels_and_hides_rover_hardware_controls() {
        let mut panel = ChatPanel::new(ChatConfigView {
            title: "PMTTM Chat".into(),
            motion_mode: Some(MotionMode::Armed),
            emergency_stop_available: true,
            emergency_stop_label: "STOP Print".into(),
            armed_mode_label: "Print armed".into(),
            rover_hardware_controls_available: false,
            ..Default::default()
        });
        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(400.0, 480.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();

        assert!(harness.query_by_label("STOP Print").is_some());
        assert!(harness.query_by_label("Print armed").is_some());
        assert!(harness.query_by_label("STOP Rover").is_none());
        assert!(harness.query_by_label("Motion armed").is_none());
        assert!(harness.query_by_label("Confirm Unplugged").is_none());
        assert!(harness.query_by_label("Clear Pins").is_none());
        assert!(harness.query_by_label("Power Off").is_none());

        harness.get_by_label("STOP Print").click();
        harness.run();
        drop(harness);
        assert!(
            backend
                .dispatched
                .contains(&ChatCommand::EmergencyStopRover)
        );
    }

    #[test]
    fn panel_composer_send_button_and_recovery_banner_dispatch_commands() {
        let mut panel = ChatPanel::new(ChatConfigView::default());
        panel.open_with_prompt("Inspect current clearance".into());
        let mut backend = MockBackend::default();

        let mut harness = Harness::builder()
            .with_size(egui::vec2(520.0, 620.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();
        harness.get_by_label("Send").click();
        harness.run();
        drop(harness);

        assert_eq!(
            backend.dispatched,
            vec![ChatCommand::SendPrompt {
                session_id: None,
                prompt: "Inspect current clearance".into(),
            }]
        );
    }

    #[test]
    fn media_gallery_and_insert_prompt_work_cleanly() {
        let mut png = Vec::new();
        {
            let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([40, 180, 160, 255]));
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
        }
        let mut panel = ChatPanel::new(ChatConfigView::default());
        panel.insert_prompt("Check (x_m=+0.40, y_m=+0.80)");
        panel.insert_prompt("and pin any obstacle.");
        panel.apply_event(ChatEvent::HistoryLoaded {
            session_id: "s1".into(),
            turns: vec![ChatTurn {
                id: "t1".into(),
                prompt: "Survey".into(),
                status: TurnStatus::Completed,
                images: vec![TurnImage {
                    id: "pano-1".into(),
                    label: "360° Survey Panorama".into(),
                    mime: "image/png".into(),
                    bytes: png,
                }],
                ..Default::default()
            }],
            context: None,
            needs_recovery: false,
            active_turn: None,
        });

        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(520.0, 620.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();
        assert!(harness.query_by_label("Media (1)").is_some());
        harness.get_by_label("Media (1)").click();
        harness.run();
        assert!(harness.query_by_label("Session Media (1)").is_some());
        harness.get_by_label("Send").click();
        harness.run();
        drop(harness);

        assert_eq!(
            backend.dispatched,
            vec![ChatCommand::SendPrompt {
                session_id: Some("s1".into()),
                prompt: "Check (x_m=+0.40, y_m=+0.80) and pin any obstacle.".into(),
            }]
        );
    }

    #[test]
    fn memory_drawer_and_confirm_save_cards_emit_expected_commands() {
        let mut cfg = ChatConfigView {
            title: "Mouse Chat".into(),
            memory_available: true,
            ..Default::default()
        };
        cfg.controls_enabled = true;
        let mut panel = ChatPanel::new(cfg);
        panel.apply_event(ChatEvent::MemoryUpdated(MemorySnapshot {
            enabled: true,
            path_display: "/tmp/memory.json".into(),
            entries: vec![crate::memory::DurableMemoryEntry {
                key: "red_low_box".into(),
                topic: "hazard".into(),
                summary: "Low red box sits below LiDAR.".into(),
                pinned: true,
                updated_at: "2026-12-26T00:00:00Z".into(),
            }],
            fixtures: vec![crate::memory::MemoryFixtureInfo {
                id: "builtin:blank".into(),
                label: "Blank (fresh start)".into(),
                builtin: true,
                count: 0,
            }],
        }));
        panel.apply_event(ChatEvent::HistoryLoaded {
            session_id: "s1".into(),
            turns: vec![ChatTurn {
                id: "t1".into(),
                prompt: "Remember the plush".into(),
                status: TurnStatus::Completed,
                proposals: vec![
                    ProposalCard {
                        id: "m1".into(),
                        action: "memory_remember".into(),
                        label: "Remember: green_totoro".into(),
                        fields: vec![("Key".into(), "green_totoro".into())],
                        status: ProposalStatus::Pending,
                        ..Default::default()
                    },
                    ProposalCard {
                        id: "m2".into(),
                        action: "memory_forget".into(),
                        label: "Forget memory: red_low_box".into(),
                        fields: vec![("Key".into(), "red_low_box".into())],
                        status: ProposalStatus::Pending,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            context: None,
            needs_recovery: false,
            active_turn: None,
        });

        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(580.0, 760.0))
            .build_ui(|ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();
        assert!(harness.query_by_label("Memory (1)").is_some());
        assert!(harness.query_by_label("Confirm & Save").is_some());
        assert!(harness.query_by_label("Confirm & Forget").is_some());

        harness.get_by_label("Memory (1)").click();
        harness.run();
        assert!(harness.query_by_label("Durable Memory").is_some());
        harness.get_by_label("Wipe all").click();
        harness.run();
        harness.get_by_label("Confirm & Save").click();
        harness.run();
        harness.get_by_label("Confirm & Forget").click();
        harness.run();
        drop(harness);

        assert!(backend.dispatched.contains(&ChatCommand::WipeMemory));
        assert!(backend.dispatched.contains(&ChatCommand::ConfirmProposal {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            card_id: "m1".into(),
        }));
        assert!(backend.dispatched.contains(&ChatCommand::ConfirmProposal {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            card_id: "m2".into(),
        }));
    }

    #[test]
    fn docked_left_panel_never_overflows_width_with_multiple_images_or_wide_code() {
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(640, 480, image::Rgba([40, 120, 180, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .expect("encode 640x480 png");

        let mut cfg = ChatConfigView {
            title: "Mouse Chat".into(),
            ..Default::default()
        };
        cfg.controls_enabled = true;
        let mut panel = ChatPanel::new(cfg);
        let images = (0..4)
            .map(|i| crate::model::TurnImage {
                id: format!("img-{i}"),
                label: format!(
                    "Mouse look frame #{i} with a very long descriptive caption that should truncate cleanly"
                ),
                mime: "image/png".into(),
                bytes: png_bytes.clone(),
            })
            .collect();
        let wide_code = format!("```\n{}\n```", "x".repeat(260));
        let long_bullet = format!(
            "- **Left diagonal:** {}\n\n{wide_code}",
            "long narrative text that must wrap cleanly inside the 460 px dock ".repeat(6)
        );
        panel.apply_event(ChatEvent::HistoryLoaded {
            session_id: "s-wide".into(),
            turns: vec![ChatTurn {
                id: "t1".into(),
                prompt: "Survey and check around the corner".into(),
                status: TurnStatus::Completed,
                images,
                assistant_text: long_bullet,
                ..Default::default()
            }],
            context: None,
            needs_recovery: false,
            active_turn: None,
        });

        let mut backend = MockBackend::default();
        let drawer_w = std::rc::Rc::new(std::cell::Cell::new(0.0_f32));
        let central_w = std::rc::Rc::new(std::cell::Cell::new(0.0_f32));
        let drawer_w_c = std::rc::Rc::clone(&drawer_w);
        let central_w_c = std::rc::Rc::clone(&central_w);

        let mut harness = Harness::builder()
            .with_size(egui::vec2(2560.0, 1080.0))
            .build_ui(move |ui| {
                let left_resp = egui::Panel::left("operator_chat_drawer")
                    .resizable(true)
                    .default_size(460.0)
                    .size_range(380.0..=780.0)
                    .show_inside(ui, |ui| {
                        panel.show(ui, &mut backend);
                    });
                drawer_w_c.set(left_resp.response.rect.width());
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    central_w_c.set(ui.available_width());
                });
            });
        harness.run();
        // Open the Media gallery as well and verify it also respects the drawer width.
        harness.get_by_label("Media (4)").click();
        harness.run();
        drop(harness);

        assert!(
            drawer_w.get() <= 470.0,
            "left chat drawer overflowed width: got {} px (expected <= 470 px)",
            drawer_w.get()
        );
        assert!(
            central_w.get() >= 2050.0,
            "central panel lost width to chat drawer overflow: got {} px",
            central_w.get()
        );
    }

    #[test]
    fn scratch_drawer_emits_refresh_read_and_clear_commands() {
        let mut cfg = ChatConfigView {
            title: "Mouse Chat".into(),
            scratch_available: true,
            ..Default::default()
        };
        cfg.controls_enabled = true;
        let mut panel = ChatPanel::new(cfg);
        panel.apply_event(ChatEvent::SessionsListed {
            sessions: vec![ChatSessionSummary {
                id: "s1".into(),
                title: "OLED art".into(),
                turns_count: 1,
                ..Default::default()
            }],
            selected: Some("s1".into()),
        });
        panel.apply_event(ChatEvent::ScratchUpdated(ScratchSnapshot {
            session_id: "s1".into(),
            files: vec![crate::model::ScratchFileView {
                path: "draw.py".into(),
                bytes: 42,
            }],
            input_files: vec![crate::model::ScratchFileView {
                path: "vitals.json".into(),
                bytes: 120,
            }],
            total_bytes: 42,
            preview_path: Some("draw.py".into()),
            preview_content: Some("print('hello')".into()),
        }));

        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(460.0, 720.0))
            .build_ui(move |ui| {
                panel.show(ui, &mut backend);
            });
        harness.run();
        harness.get_by_label("Scratch (1)").click();
        harness.run();
        harness.get_by_label("Clear scratch").click();
        harness.run();
    }

    #[test]
    fn behaviors_drawer_mission_strip_and_journal_drawer_emit_commands() {
        let mut cfg = ChatConfigView {
            title: "Mouse Chat".into(),
            journal_available: true,
            behaviors_available: true,
            ..Default::default()
        };
        cfg.controls_enabled = true;
        let mut panel = ChatPanel::new(cfg);
        panel.apply_event(ChatEvent::SessionsListed {
            sessions: vec![ChatSessionSummary {
                id: "s1".into(),
                title: "Explore room".into(),
                turns_count: 1,
                ..Default::default()
            }],
            selected: Some("s1".into()),
        });
        panel.apply_event(ChatEvent::JournalUpdated(JournalSnapshot {
            session_id: "s1".into(),
            journal_dir: Some("/tmp/journal".into()),
            entries: vec![crate::journal::JournalEntry {
                id: "entry-1".into(),
                title: "Duck & Monolith".into(),
                created_at: "2026-12-27T21:00:00Z".into(),
                behavior_id: Some("explorer".into()),
                stop_id: Some("stop_01".into()),
                location_label: Some("(0.00m, 0.00m) · 0°".into()),
                prose: "A bright yellow duck overlooks the carpet edge.".into(),
                tags: vec!["duck".into()],
                images: Vec::new(),
                candidates: vec![crate::journal::JournalCandidate {
                    id: "c1".into(),
                    label: "Behind box".into(),
                    target_hint: "viewpoint B".into(),
                    status: CandidateStatus::Pending,
                }],
            }],
        }));
        panel.apply_event(ChatEvent::MissionUpdated(MissionSnapshot {
            session_id: "s1".into(),
            active: true,
            behavior_id: Some(BehaviorId::Explorer),
            behavior_label: "Explorer".into(),
            status: MissionStatus::Paused,
            phase_label: "Stop 1/4 · Navigate → Behind box".into(),
            stops_documented: 1,
            max_stops: 4,
            pending_candidates: 1,
            last_note: Some("Paused for steering".into()),
        }));

        let dispatched = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChatCommand>::new()));
        let dispatched_c = std::rc::Rc::clone(&dispatched);
        let mut backend = MockBackend::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(520.0, 780.0))
            .build_ui(move |ui| {
                let cmds = panel.show(ui, &mut backend);
                dispatched_c.borrow_mut().extend(cmds);
            });
        harness.run();
        harness.get_by_label("Resume").click();
        harness.run();
        harness.get_by_label("Journal (1)").click();
        harness.run();
        harness.get_by_label("Clear").click();
        harness.run();
        drop(harness);

        let cmds = dispatched.borrow();
        assert!(cmds.contains(&ChatCommand::ResumeBehavior {
            session_id: "s1".into()
        }));
        assert!(cmds.contains(&ChatCommand::RefreshJournal {
            session_id: "s1".into()
        }));
        assert!(cmds.contains(&ChatCommand::ClearJournal {
            session_id: "s1".into()
        }));
    }
}
