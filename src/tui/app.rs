//! Application state: owns the snapshot, dispatches messages to the active
//! view or modal, and applies the `Action`s they return. The read-only contextual
//! help layer owns input above ordinary surfaces; the terminal popup takes all
//! input first. Terminal close defers its fresh scan until existing writes/tasks
//! finish, so it cannot publish a mid-write inventory or clear their read cache.
//! Constructors never enable local view-state I/O. Only the main TUI opts in;
//! Library and Agents preference changes save locally at dispatch/action boundaries,
//! without Library mutations, metadata writes or automatic sync scheduling.

use super::event::{Msg, Task, TaskOutput, WriteWork, spawn_sync_status, spawn_task, spawn_write};
use super::keymap;
use super::modal::{MessageKind, Modal};
use super::settings::{LayoutScope, RuntimeSettings, SessionSettings};
use super::sync_coordinator::{ProbeReason, SyncCoordinator};
use super::theme::Theme;
use super::toast::Toasts;
use super::views::{
    View, agents::AgentsView, health::HealthView, presets::PresetsView, repos::ReposView,
    router::RouterView, search::SearchView, tags::TagsView,
};
use super::widgets::{SPINNER, dim_inactive, fit, width};
use crate::tui::components::command_palette::{
    Command as AppCommand, CommandPalette, Event as PaletteEvent,
};
use crate::tui::components::context_menu::{ContextMenu, MenuEvent};
use anyhow::Result;
#[cfg(test)]
use crossterm::event::KeyModifiers;
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use skills::Workspace;
#[cfg(test)]
use skills::config::Config;
use skills::history::{self, History, Plan};
use skills::ops::{MutationScope, deploy};
use skills::reconcile::Snapshot;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::mpsc::Sender;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Search,
    Tags,
    Presets,
    Agents,
    Repos,
    Health,
    Router,
}

#[cfg(test)]
#[path = "verification_tests.rs"]
mod verification_tests;

#[cfg(test)]
#[path = "library_view_tests.rs"]
mod library_view_tests;

#[cfg(test)]
#[path = "removal_confirmation_tests.rs"]
mod removal_confirmation_tests;

#[cfg(test)]
#[path = "terminal_acceptance_tests.rs"]
mod terminal_acceptance_tests;

#[cfg(test)]
#[path = "terminal_app_tests.rs"]
mod terminal_app_tests;

#[cfg(test)]
#[path = "context_menu_key_tests.rs"]
mod context_menu_key_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppFocus {
    Tabs,
    Page,
}

impl Tab {
    // Router comes last so the number keys of the older tabs stay put.
    pub const ALL: [Tab; 7] = [
        Tab::Search,
        Tab::Tags,
        Tab::Presets,
        Tab::Agents,
        Tab::Repos,
        Tab::Health,
        Tab::Router,
    ];
    pub fn visible(tags_enabled: bool) -> Vec<Tab> {
        Self::ALL
            .into_iter()
            .filter(|t| tags_enabled || *t != Tab::Tags)
            .collect()
    }
    pub fn title(self) -> &'static str {
        match self {
            Tab::Search => "Library",
            Tab::Tags => "Tags",
            Tab::Presets => "Presets",
            Tab::Agents => "Agents",
            Tab::Health => "Health",
            Tab::Repos => "Repos",
            Tab::Router => "Router",
        }
    }
}

/// A write to perform on the workspace; returns the toast text.
pub type WriteFn = Box<dyn FnOnce(&Workspace) -> Result<String> + Send>;

/// A metadata write: the toast text, plus what it changed so the log can take
/// it back. The values are read inside the write, since only there is the state
/// it replaced still on disk.
pub type MetaFn = Box<dyn FnOnce(&Workspace) -> Result<(String, Option<history::Intent>)> + Send>;

/// Requests a view or modal hands back to the app.
pub enum Action {
    SetLayout {
        scope: LayoutScope,
        layout: skills::config::UiLayout,
    },
    SelectAgentSkills {
        keys: Vec<String>,
        title: String,
        checked: Option<String>,
        agent: String,
    },
    BackToParent,
    Quit,
    SelectSkills {
        keys: Vec<String>,
        title: String,
        checked: Option<String>,
    },
    Toast(String),
    Error(String),
    /// Re-scan in the background.
    Rescan,
    /// Automatic refresh reuses unchanged inputs; Rescan explicitly bypasses them.
    RefreshInventory,
    /// Verify repository content against recorded baselines.
    VerifyContent {
        explicit: bool,
    },
    /// Refresh cached root backup status without blocking interaction.
    RefreshSyncStatus {
        remote: bool,
        reason: ProbeReason,
    },
    /// Re-scan after a successful Library mutation and schedule root sync.
    LibraryChanged,
    /// Mark a nested mutation as Agent-only; it must not schedule root sync.
    Deployment(Box<Action>),
    Spawn(Task),
    OpenModal(Box<Modal>),
    CloseModal,
    /// Keep the input and cursor until validation and synchronous writes succeed.
    SubmitInput(Vec<Action>),
    SwitchTab(Tab),
    /// Land on a preset by name once the list next reloads: after creating
    /// or renaming one, the card to look at is the one that has just changed.
    SelectPreset(String),
    SelectTag(String),
    /// Jump to the search tab with this query; `focus_list` selects the list pane.
    Search {
        query: String,
        focus_list: bool,
    },
    /// Open the note of a skill in $EDITOR.
    EditNote(String),
    /// Open one read-only Library selection in an embedded PTY.
    OpenTerminal(String),
    /// Apply planned link actions immediately (used for small toggles).
    ApplyLinks {
        title: String,
        actions: Vec<deploy::Action>,
    },
    /// Ask before applying.
    ConfirmLinks {
        title: String,
        actions: Vec<deploy::Action>,
    },
    /// Run a write, toast its result, rescan.
    Write(WriteFn),
    /// Run a write that can be taken back, and log what it changed.
    WriteMeta(MetaFn),
    BatchMeta(MetaFn, Vec<String>),
    BackgroundWrite {
        title: String,
        write: MetaFn,
        keys: Vec<String>,
    },
    BatchLinks {
        title: String,
        actions: Vec<deploy::Action>,
        keys: Vec<String>,
    },
    /// Log something that has already happened.
    Record(history::Intent),
    /// Move the history after a confirmed undo or redo went through.
    Step(Step),
}

impl Action {
    pub fn deployment(action: Action) -> Self {
        Self::Deployment(Box::new(action))
    }

    #[cfg(test)]
    pub fn into_scoped(self) -> (MutationScope, Action) {
        match self {
            Self::Deployment(action) => (MutationScope::Deployment, *action),
            action => (MutationScope::Library, action),
        }
    }
}

/// Which way the history moves once a confirmed change has been applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Undo,
    Redo,
}

/// Work that must run outside the alternate screen.
#[derive(Debug, Clone)]
pub enum External {
    EditNote { skill: String, initial: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Error,
}

fn auto_sync_failure_action(
    disposition: skills::ops::sync::AutoSyncDisposition,
    conflict: bool,
    detail: &str,
) -> Action {
    match disposition {
        skills::ops::sync::AutoSyncDisposition::Transient => Action::Error(
            "Root sync will retry after the next status check; local changes retained".into(),
        ),
        skills::ops::sync::AutoSyncDisposition::Fatal if conflict => Action::Error(
            "Root sync conflict; local backup retained. Resolve with Git, then retry".into(),
        ),
        skills::ops::sync::AutoSyncDisposition::Fatal => {
            Action::Error(format!("Root sync stopped: {detail}"))
        }
        skills::ops::sync::AutoSyncDisposition::WorkingTreeChanged => {
            Action::Toast("Library changed; automatic sync will recheck the latest state".into())
        }
    }
}

/// Read-only context handed to views while drawing and handling input.
pub struct Ctx<'a> {
    pub ws: &'a Workspace,
    pub snap: &'a Snapshot,
    pub settings: &'a RuntimeSettings,
}

pub struct App {
    pub ws: Workspace,
    pub snap: Snapshot,
    pub settings: RuntimeSettings,
    session_settings: SessionSettings,
    view_state: Option<super::view_state::Store>,
    view_state_error_reported: bool,
    preference_dispatch: bool,
    pub tab: Tab,
    pub search: SearchView,
    pub tags: TagsView,
    pub presets: PresetsView,
    pub agents: AgentsView,
    agents_dirty: bool,
    pub health: HealthView,
    pub repos: ReposView,
    pub router: RouterView,
    repos_dirty: bool,
    pub modal: Option<Modal>,
    context_menu: Option<ContextMenu>,
    command_palette: Option<CommandPalette>,
    context_help: Option<super::footer::ContextHelp>,
    footer_message_rect: Rect,
    pending_task_ui: VecDeque<Action>,
    pending_writes: VecDeque<WriteWork>,
    single_write_running: bool,
    batch_running: bool,
    batch_modal_owned: bool,
    batch_origin: Tab,
    pub toasts: Toasts,
    pub history: History,
    tasks_running: usize,
    root_tasks_running: BTreeSet<u64>,
    sync: SyncCoordinator,
    next_task_id: u64,
    latest_scan_task: Option<u64>,
    verification_task: Option<u64>,
    verification_explicit: bool,
    verification_attempted: bool,
    verification_queued: bool,
    verification_queued_explicit: bool,
    repository_refresh_tasks: BTreeMap<String, u64>,
    spinner: usize,
    last_root_poll: std::time::Instant,
    last_user_activity: Instant,
    root_stamp: Option<skills::reconcile::watch::Stamp>,
    tx: Sender<Msg>,
    external: Option<External>,
    pub(crate) terminal_shell: Option<std::ffi::OsString>,
    terminal: Option<super::terminal::Terminal>,
    terminal_refresh_pending: bool,
    terminal_area: Rect,
    focus: AppFocus,
    quit: bool,
    quit_prompt: Option<QuitPrompt>,
    tab_rects: Vec<(Rect, Tab)>,
    sync_button: Rect,
    body: Rect,
}

/// Kept separate from the editing modal so cancelling quit preserves its input.
#[derive(Default)]
struct QuitPrompt {
    force_exit_selected: bool,
    sync_in_progress: bool,
    area: Rect,
    force_exit_button: Rect,
    cancel_button: Rect,
}

impl QuitPrompt {
    fn for_sync() -> Self {
        Self {
            sync_in_progress: true,
            ..Self::default()
        }
    }

    fn draw(&mut self, f: &mut Frame, outer: Rect, th: &Theme, tasks: Vec<String>) {
        use super::widgets::{ButtonIntent, ButtonSpec, PopupSurface, draw_button_row, fit};
        let w = outer.width.saturating_sub(2).min(86);
        let h = if self.sync_in_progress {
            outer.height.saturating_sub(2).clamp(1, 6)
        } else {
            outer
                .height
                .saturating_sub(2)
                .min(tasks.len() as u16 + 6)
                .max(1)
        };
        self.area = Rect::new(
            outer.x + (outer.width - w) / 2,
            outer.y + (outer.height - h) / 2,
            w,
            h,
        );
        f.render_widget(PopupSurface, self.area);
        let block = th.block(" quit ", true);
        let inner = block.inner(self.area);
        f.render_widget(block, self.area);
        let lines = if self.sync_in_progress {
            vec![Line::raw(fit(
                "Root sync is still in progress.",
                inner.width as usize,
            ))]
        } else {
            let available = inner.height.saturating_sub(3) as usize;
            let total = tasks.len();
            let mut lines: Vec<Line> = tasks
                .into_iter()
                .take(available)
                .map(|task| Line::raw(fit(&task, inner.width as usize)))
                .collect();
            if total == 0 {
                lines.push(Line::raw("Background work has finished. Quit now?"));
            } else {
                if total > available
                    && let Some(last) = lines.last_mut()
                {
                    *last = Line::raw(format!("… {} more tasks running", total - available + 1));
                }
                lines.push(Line::raw(fit(
                    "Quit now and abandon running work?",
                    inner.width as usize,
                )));
            }
            lines
        };
        f.render_widget(Paragraph::new(lines), inner);
        let rects = draw_button_row(
            f,
            inner,
            &[
                ButtonSpec {
                    label: if self.sync_in_progress {
                        "Force exit"
                    } else {
                        "Quit"
                    },
                    enabled: true,
                    intent: ButtonIntent::Danger,
                },
                ButtonSpec::new("Cancel"),
            ],
            Some(usize::from(!self.force_exit_selected)),
            th,
        );
        self.force_exit_button = rects[0];
        self.cancel_button = rects[1];
    }
}

impl App {
    #[cfg(test)]
    pub(super) fn benchmark_apply(&mut self, action: Action) {
        self.apply(action);
    }

    #[cfg(test)]
    pub(super) fn benchmark_drain(&mut self, rx: &std::sync::mpsc::Receiver<Msg>) {
        while self.tasks_running > 0 {
            self.handle(rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap());
        }
    }

    #[cfg(test)]
    pub fn new(ws: Workspace, tx: Sender<Msg>) -> Result<Self> {
        Self::new_with_launch_directory(ws, tx, None)
    }

    pub fn new_with_launch_directory(
        mut ws: Workspace,
        tx: Sender<Msg>,
        start: Option<&std::path::Path>,
    ) -> Result<Self> {
        if let Some(start) = start {
            ws.inventory_project = Some(start.to_path_buf());
        }
        Self::discover_local_agents(&mut ws)?;
        let local_project = ws
            .inventory_project
            .clone()
            .or_else(|| ws.project.clone())
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        let mut agents = AgentsView::default();
        agents.discover(&local_project)?;
        let root_stamp = skills::reconcile::watch::stamp(&ws.root, &ws.config).ok();
        let snap = ws.inventory()?;
        let settings = RuntimeSettings::new(&ws.config);
        let mut app = Self {
            ws,
            snap,
            toasts: Toasts::new(settings.interaction),
            settings,
            session_settings: SessionSettings::default(),
            view_state: None,
            view_state_error_reported: false,
            preference_dispatch: false,
            tab: Tab::Search,
            search: SearchView::default(),
            tags: TagsView::default(),
            presets: PresetsView::default(),
            agents,
            agents_dirty: true,
            health: HealthView::default(),
            repos: ReposView::default(),
            router: RouterView::default(),
            repos_dirty: true,
            modal: None,
            context_menu: None,
            command_palette: None,
            context_help: None,
            footer_message_rect: Rect::default(),
            pending_task_ui: VecDeque::new(),
            pending_writes: VecDeque::new(),
            single_write_running: false,
            batch_running: false,
            batch_modal_owned: false,
            batch_origin: Tab::Search,
            history: History::default(),
            tasks_running: 0,
            root_tasks_running: BTreeSet::new(),
            sync: SyncCoordinator::default(),
            next_task_id: 0,
            latest_scan_task: None,
            verification_task: None,
            verification_explicit: false,
            verification_attempted: false,
            verification_queued: false,
            verification_queued_explicit: false,
            repository_refresh_tasks: BTreeMap::new(),
            spinner: 0,
            last_root_poll: std::time::Instant::now(),
            last_user_activity: Instant::now(),
            root_stamp,
            tx,
            external: None,
            terminal_shell: None,
            terminal: None,
            terminal_refresh_pending: false,
            terminal_area: Rect::default(),
            focus: AppFocus::Page,
            quit: false,
            quit_prompt: None,
            tab_rects: Vec::new(),
            sync_button: Rect::default(),
            body: Rect::default(),
        };
        app.on_snapshot();
        app.refresh_sync_status(true, ProbeReason::Startup);
        if let Some(report) = &app.ws.migration {
            app.modal = Some(Modal::migration_recovery(report));
        }
        Ok(app)
    }

    fn discover_local_agents(ws: &mut Workspace) -> Result<()> {
        let project = ws
            .inventory_project
            .clone()
            .or_else(|| ws.project.clone())
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        skills::ops::targets::discover(ws, &project)
    }

    pub(crate) fn enable_view_state(&mut self, store: super::view_state::Store) {
        match store.load() {
            Ok((library, agents)) => {
                self.session_settings.restore_library_layout(library.layout);
                self.session_settings.restore_agents_layout(agents.layout);
                self.settings
                    .reload(&self.ws.config, &self.session_settings);
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                self.search.restore_preferences(&library, &ctx);
                self.agents.restore_preferences(&agents, &ctx);
            }
            Err(error) => self.report_view_state_error(error),
        }
        self.view_state = Some(store);
    }

    fn library_preferences(&self) -> super::view_state::Preferences {
        self.search
            .preferences(self.session_settings.library_layout())
    }

    fn view_preferences(
        &self,
    ) -> (
        super::view_state::Preferences,
        super::view_state::Preferences,
    ) {
        (
            self.library_preferences(),
            self.agents
                .preferences(self.session_settings.agents_layout()),
        )
    }

    fn report_view_state_error(&mut self, error: anyhow::Error) {
        if !self.view_state_error_reported {
            self.toast(
                format!("Local view preferences unavailable: {error:#}"),
                Level::Info,
            );
            self.view_state_error_reported = true;
        }
    }

    fn save_view_preferences(
        &mut self,
        before: (
            super::view_state::Preferences,
            super::view_state::Preferences,
        ),
    ) {
        let after = self.view_preferences();
        if before != after
            && let Some(store) = &self.view_state
        {
            match store.save(&after.0, &after.1) {
                Ok(()) => self.view_state_error_reported = false,
                Err(error) => self.report_view_state_error(error),
            }
        }
    }

    pub fn should_quit(&self) -> bool {
        self.quit
    }

    fn on_snapshot(&mut self) {
        if self.context_help.is_none() {
            self.context_menu = None;
            self.command_palette = None;
        }
        self.settings
            .reload(&self.ws.config, &self.session_settings);
        self.sync.set_quiet_window(self.settings.sync.quiet_window);
        if !self.settings.tags_enabled && self.tab == Tab::Tags {
            self.tab = Tab::Search;
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        self.search.refresh(&ctx);
        self.tags.refresh(&ctx);
        self.presets.refresh(&ctx);
        self.agents_dirty = true;
        if self.tab == Tab::Agents {
            self.agents.refresh(&ctx);
            self.agents_dirty = false;
        }
        self.health.refresh(&ctx);
        self.repos.invalidate_snapshot();
        self.repos_dirty = true;
        if self.tab == Tab::Repos {
            self.repos.refresh(&ctx);
            self.repos_dirty = false;
        }
        self.router.refresh(&ctx);
        if let Some(m) = self.modal.as_mut() {
            m.refresh(&ctx);
        }
    }

    pub fn toast(&mut self, text: impl Into<String>, level: Level) {
        self.toasts.push(text, level);
    }

    // ---- external ---------------------------------------------------------

    pub fn has_external(&self) -> bool {
        self.external.is_some()
    }

    pub fn take_external(&mut self) -> Option<External> {
        self.external.take()
    }

    pub fn run_external(&mut self, req: External) -> Result<(String, Option<String>)> {
        match req {
            External::EditNote { skill, initial } => {
                let text = crate::cli::edit_in_editor(&initial)?;
                Ok((skill, text))
            }
        }
    }

    pub fn finish_external(&mut self, outcome: Result<(String, Option<String>)>) {
        match outcome {
            Ok((skill, None)) => {
                self.toast(format!("note unchanged on {skill}"), Level::Info);
            }
            Ok((skill, Some(text))) => {
                self.spawn_write(
                    MutationScope::Library,
                    Box::new(move |ws| history::note_edit(ws, &skill, Some(&text))),
                    None,
                    vec![],
                    Some("note failed".into()),
                );
            }
            Err(e) => {
                self.toast(format!("editor: {e:#}"), Level::Error);
                self.rescan();
            }
        }
    }

    // ---- messages ---------------------------------------------------------

    pub fn handle(&mut self, msg: Msg) {
        let before = self.view_state.as_ref().map(|_| self.view_preferences());
        self.preference_dispatch = true;
        self.handle_message(msg);
        self.preference_dispatch = false;
        if let Some(before) = before {
            self.save_view_preferences(before);
        }
    }

    fn handle_message(&mut self, msg: Msg) {
        if matches!(
            &msg,
            Msg::Key(_) | Msg::Paste(_) | Msg::Mouse(_) | Msg::Resize
        ) {
            self.last_user_activity = Instant::now();
        }
        if let Some(terminal) = self.terminal.as_mut() {
            terminal.session.flush();
        }
        let service_terminal = !matches!(&msg, Msg::TerminalOutput(id)
            if !self.terminal.as_ref().is_some_and(|terminal| terminal.session.id == *id));
        let background = matches!(&msg, Msg::Task(..));
        let actions = match msg {
            Msg::TerminalOutput(_) => Vec::new(),
            Msg::Tick => {
                self.spinner = (self.spinner + 1) % SPINNER.len();
                self.toasts.expire();
                let now = Instant::now();
                if self
                    .sync
                    .stability_probe_due(now, self.settings.interaction.root_poll_interval)
                {
                    self.refresh_sync_status(false, ProbeReason::Stability);
                }
                if self.sync.probe_due(now) {
                    self.refresh_sync_status(true, ProbeReason::Periodic);
                }
                if self.tasks_running == 0
                    && !self.task_ui_blocked()
                    && self.last_root_poll.elapsed() >= self.settings.interaction.root_poll_interval
                {
                    self.last_root_poll = std::time::Instant::now();
                    self.spawn(Task::PollRoot);
                }
                Vec::new()
            }
            Msg::Resize => {
                self.footer_message_rect = Rect::default();
                if self.context_help.is_none() {
                    self.context_menu = None;
                    self.command_palette = None;
                }
                Vec::new()
            }
            Msg::SyncPublishing => {
                self.sync.start_publishing();
                Vec::new()
            }
            Msg::Progress(id, detail) => {
                self.toasts.progress(id, detail);
                Vec::new()
            }
            Msg::FileBrowser(output) => {
                let modal_accepts = self
                    .modal
                    .as_mut()
                    .is_some_and(|modal| modal.accepts_file_browser(&output));
                if modal_accepts {
                    for request in self
                        .modal
                        .as_mut()
                        .expect("accepting modal")
                        .apply_file_browser(output)
                    {
                        super::event::spawn_file_browser(request, self.tx.clone());
                    }
                } else {
                    let mut views: [&mut dyn View; 6] = [
                        &mut self.search,
                        &mut self.tags,
                        &mut self.presets,
                        &mut self.agents,
                        &mut self.health,
                        &mut self.repos,
                    ];
                    let index = views
                        .iter_mut()
                        .position(|view| view.accepts_file_browser(&output));
                    if let Some(index) = index {
                        for request in views[index].apply_file_browser(output) {
                            super::event::spawn_file_browser(request, self.tx.clone());
                        }
                    }
                }
                Vec::new()
            }
            Msg::SyncStatus(id, result) => {
                let displayed = result.as_ref().ok().cloned();
                let error = result.as_ref().err().map(|error| format!("{error:#}"));
                let outcome = self.sync.finish_probe(id, result);
                if outcome.accepted {
                    if let Some(status) = displayed {
                        if let Some(Modal::Sync(picker)) = self.modal.as_mut() {
                            picker.set_status(Some(status), self.sync.presentation(), None);
                        }
                    } else if let Some(message) = error
                        && let Some(Modal::Sync(picker)) = self.modal.as_mut()
                    {
                        picker.set_status(None, self.sync.presentation(), Some(message.clone()));
                    }
                }
                if let Some(reason) = outcome.follow_up {
                    self.refresh_sync_status(reason == ProbeReason::AfterRun, reason);
                }
                Vec::new()
            }
            Msg::Task(id, out) => {
                self.toasts.finish(id);
                self.tasks_running = self.tasks_running.saturating_sub(1);
                self.root_tasks_running.remove(&id);
                self.on_task(id, *out)
            }
            Msg::Paste(text) => self.on_paste(&text),
            Msg::Key(k) => self.on_key(k),
            Msg::Mouse(m) => self.on_mouse(m),
        };
        let mut browser_requests = self
            .modal
            .as_mut()
            .map(Modal::take_file_browser_requests)
            .unwrap_or_default();
        browser_requests.extend(self.active_view_mut().take_file_browser_requests());
        for request in browser_requests {
            super::event::spawn_file_browser(request, self.tx.clone());
        }
        let mut queued = false;
        for action in actions {
            if background
                && matches!(action, Action::OpenModal(_) | Action::Search { .. })
                && (self.task_ui_blocked() || !self.pending_task_ui.is_empty())
            {
                self.pending_task_ui.push_back(action);
                queued = true;
            } else {
                self.apply(action);
            }
        }
        if queued {
            self.toast("task ready — waiting for the current dialog", Level::Info);
        }
        // Handle input before detecting exit: a final Ctrl-C must never escape
        // a just-exited popup and become the application's global quit command.
        if service_terminal {
            self.service_terminal();
        }
        self.finish_terminal_refresh();
        // Drain only after the whole event, so CloseModal + OpenModal transitions
        // and failed input submissions cannot expose a queued dialog in between.
        while !self.quit && !self.task_ui_blocked() {
            let Some(action) = self.pending_task_ui.pop_front() else {
                break;
            };
            self.apply(action);
        }
        if !self.quit {
            self.sync_if_ready();
        }
    }

    pub fn sync_if_ready(&mut self) {
        self.sync.set_quiet_window(self.settings.sync.quiet_window);
        let safe = self.last_user_activity.elapsed() >= self.settings.sync.tui_idle_window
            && self.tasks_running == 0
            && !self.batch_running
            && !self.library_edit_active()
            && !self.manual_sync_review_active()
            && self.external.is_none()
            && self.terminal.is_none()
            && !self.terminal_refresh_pending;
        if let Some(request) = self.sync.take_auto_sync(safe) {
            self.spawn(Task::AutoSync(request.expected));
        }
    }

    fn refresh_sync_status(&mut self, remote: bool, reason: ProbeReason) {
        let Some(request) = self.sync.request_probe(remote, reason) else {
            return;
        };
        if let Some(Modal::Sync(picker)) = self.modal.as_mut() {
            picker.set_checking(true);
        }
        spawn_sync_status(self.ws.clone(), remote, request.id, self.tx.clone());
    }

    fn open_sync(&mut self, check_remote: bool) -> Vec<Action> {
        if self.sync.syncing() || !self.root_tasks_running.is_empty() {
            return vec![Action::Toast(
                "Root backup is busy; open backup settings again when it finishes.".into(),
            )];
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        match super::sync_picker::SyncPicker::with_status(
            &ctx,
            self.sync.status.clone(),
            self.sync.presentation(),
            self.sync.probing(),
            self.sync.error.clone(),
        ) {
            Ok(picker) => vec![
                Action::OpenModal(Box::new(Modal::Sync(Box::new(picker)))),
                Action::RefreshSyncStatus {
                    remote: check_remote,
                    reason: ProbeReason::Manual,
                },
            ],
            Err(error) => vec![Action::Error(format!("{error:#}"))],
        }
    }

    fn task_ui_blocked(&self) -> bool {
        self.terminal.is_some()
            || self.context_help.is_some()
            || self.quit_prompt.is_some()
            || self.modal.is_some()
            || self.context_menu.is_some()
            || self.command_palette.is_some()
            || (self.tab == Tab::Agents && self.agents.view_menu_open())
            || (self.tab == Tab::Tags && self.tags.input_focused())
    }

    fn library_edit_active(&self) -> bool {
        self.modal.as_ref().is_some_and(Modal::library_edit_active)
            || (self.tab == Tab::Tags && self.tags.input_focused())
    }

    fn manual_sync_review_active(&self) -> bool {
        matches!(self.modal, Some(Modal::Sync(_)))
            || self
                .pending_task_ui
                .iter()
                .any(|action| matches!(action, Action::OpenModal(modal) if matches!(modal.as_ref(), Modal::Sync(_))))
    }

    fn on_task(&mut self, id: u64, out: TaskOutput) -> Vec<Action> {
        match out {
            TaskOutput::Failed { error, sync, batch } => {
                if sync {
                    self.sync.finish_manual_sync(false);
                    self.quit_prompt = None;
                }
                if batch {
                    self.batch_running = false;
                }
                if self.latest_scan_task == Some(id) {
                    self.latest_scan_task = None;
                }
                if self.verification_task == Some(id) {
                    self.verification_task = None;
                    self.health.set_verifying(false);
                    self.health.set_verification_error(Some(error.clone()));
                }
                if let Some(alias) = self
                    .repository_refresh_tasks
                    .iter()
                    .find_map(|(alias, task)| (*task == id).then(|| alias.clone()))
                {
                    self.repository_refresh_tasks.remove(&alias);
                    self.repos
                        .inventory_result(&alias, &Err(anyhow::anyhow!(error.clone())));
                }
                vec![Action::Error(error)]
            }
            TaskOutput::RepairPlan(options, result, skipped) => match result {
                Ok(plan) => vec![Action::OpenModal(Box::new(Modal::HealthRepair(Box::new(
                    super::views::health::RepairDialog::preview(options, plan)
                        .with_skipped(skipped),
                ))))],
                Err(e) => vec![Action::Error(format!("Repair preview: {e:#}"))],
            },
            TaskOutput::RepairApplied(result) => {
                self.batch_running = false;
                match result {
                    Ok(report) => vec![
                        Action::Rescan,
                        Action::OpenModal(Box::new(Modal::repair_results(report.lines()))),
                    ],
                    Err(e) => vec![
                        Action::Rescan,
                        Action::Error(format!(
                            "Repair: {e:#}; inspect status; earlier actions may have completed"
                        )),
                    ],
                }
            }
            TaskOutput::SyncConfigured(result) => {
                self.batch_running = false;
                match result {
                    Ok(()) => vec![
                        Action::Rescan,
                        Action::RefreshSyncStatus {
                            remote: false,
                            reason: ProbeReason::Configuration,
                        },
                        Action::Toast("Root auto-sync enabled".into()),
                    ],
                    Err(e) => vec![Action::Error(format!("Root sync setup: {e:#}"))],
                }
            }
            TaskOutput::SyncEnabled(result) => {
                self.batch_running = false;
                match result {
                    Ok(()) => vec![
                        Action::RefreshSyncStatus {
                            remote: false,
                            reason: ProbeReason::Configuration,
                        },
                        Action::Toast("Automatic root sync enabled".into()),
                    ],
                    Err(e) => vec![Action::Error(format!("Enable root sync: {e:#}"))],
                }
            }
            TaskOutput::SyncDisabled(result) => {
                self.batch_running = false;
                match result {
                    Ok(()) => {
                        self.sync.disable();
                        vec![
                            Action::RefreshSyncStatus {
                                remote: false,
                                reason: ProbeReason::Configuration,
                            },
                            Action::Toast(
                                "Automatic root sync disabled; Git history retained".into(),
                            ),
                        ]
                    }
                    Err(e) => vec![Action::Error(format!("Disable root sync: {e:#}"))],
                }
            }
            TaskOutput::Sync(request, result) => {
                if self
                    .quit_prompt
                    .as_ref()
                    .is_some_and(|prompt| prompt.sync_in_progress)
                {
                    self.quit_prompt = None;
                    if result.is_ok() {
                        if self.tasks_running == 0 && self.pending_writes.is_empty() {
                            self.quit = true;
                        } else {
                            self.quit_prompt = Some(QuitPrompt::default());
                        }
                    }
                }
                match result {
                    Ok(report) if request.dry_run => {
                        let ctx = Ctx {
                            ws: &self.ws,
                            snap: &self.snap,
                            settings: &self.settings,
                        };
                        match super::sync_picker::SyncPicker::with_status(
                            &ctx,
                            self.sync.status.clone(),
                            self.sync.presentation(),
                            self.sync.probing(),
                            self.sync.error.clone(),
                        )
                        .map(|p| p.into_preview(request, report))
                        {
                            Ok(p) => vec![Action::OpenModal(Box::new(Modal::Sync(Box::new(p))))],
                            Err(e) => vec![Action::Error(format!("{e:#}"))],
                        }
                    }
                    Err(error) if request.dry_run => {
                        vec![Action::Error(format!("Root sync preview: {error:#}"))]
                    }
                    result => {
                        self.rescan();
                        match result {
                            Ok(report) => {
                                self.sync.finish_manual_sync(true);
                                if report.pulled {
                                    self.history = History::default();
                                }
                                vec![
                                    Action::RefreshSyncStatus {
                                        remote: true,
                                        reason: ProbeReason::AfterRun,
                                    },
                                    Action::Toast(format!(
                                        "Root synced: backup {}, pull {}, push {}",
                                        report.committed, report.pulled, report.pushed
                                    )),
                                ]
                            }
                            Err(e) => {
                                self.sync.finish_manual_sync(false);
                                vec![
                                    Action::RefreshSyncStatus {
                                        remote: true,
                                        reason: ProbeReason::AfterRun,
                                    },
                                    Action::Error(format!(
                                        "Root sync pending: {e:#}; local changes retained"
                                    )),
                                ]
                            }
                        }
                    }
                }
            }
            TaskOutput::AutoSync(result) => {
                if self
                    .quit_prompt
                    .as_ref()
                    .is_some_and(|prompt| prompt.sync_in_progress)
                {
                    self.quit_prompt = None;
                    if result.is_ok() {
                        if self.tasks_running == 0 && self.pending_writes.is_empty() {
                            self.quit = true;
                        } else {
                            self.quit_prompt = Some(QuitPrompt::default());
                        }
                    }
                }
                self.rescan();
                match result {
                    Ok(report) => {
                        self.sync.finish_auto_sync(Ok(()));
                        if report.pulled {
                            self.history = History::default();
                        }
                        vec![
                            Action::RefreshSyncStatus {
                                remote: true,
                                reason: ProbeReason::AfterRun,
                            },
                            Action::Toast(format!(
                                "Root synced: backup {}, pull {}, push {}",
                                report.committed, report.pulled, report.pushed
                            )),
                        ]
                    }
                    Err(error) => {
                        let disposition = error.disposition;
                        self.sync.finish_auto_sync(Err(disposition));
                        let message = auto_sync_failure_action(
                            disposition,
                            error.is_conflict(),
                            &error.to_string(),
                        );
                        vec![
                            Action::RefreshSyncStatus {
                                remote: true,
                                reason: ProbeReason::AfterRun,
                            },
                            message,
                        ]
                    }
                }
            }
            TaskOutput::Write(outcome) => {
                let actions = match outcome.result {
                    Ok((message, intent)) => {
                        if let Some(intent) = intent {
                            self.history.record(intent);
                        }
                        self.toast(message, Level::Ok);
                        self.mutation_finished(outcome.scope);
                        for action in outcome.then {
                            self.apply_scoped(action, outcome.scope);
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        let actions = if let Some(pending) =
                            error.downcast_ref::<skills::ops::name_choices::Pending>()
                        {
                            vec![Action::OpenModal(Box::new(Modal::DeploymentChoices(
                                Box::new(super::name_choices::NameChoices::new(pending.clone())),
                            )))]
                        } else {
                            let detail = format!("{error:#}");
                            let mut actions = vec![Action::Error(
                                outcome
                                    .error_prefix
                                    .map(|prefix| format!("{prefix}: {detail}"))
                                    .unwrap_or(detail),
                            )];
                            if let Some(prompt) = outcome.prompt {
                                actions.push(Action::OpenModal(prompt));
                            }
                            actions
                        };
                        self.rescan();
                        actions
                    }
                };
                self.single_write_running = false;
                self.batch_running = false;
                self.start_next_write();
                actions
            }
            TaskOutput::Batch(outcome) => {
                self.batch_running = false;
                let changed_scope = outcome.changed_scope;
                let return_to = if self.batch_modal_owned
                    && matches!(self.modal, Some(Modal::Batch(_) | Modal::PresetSkills(_)))
                {
                    if let Some(Modal::Batch(batch)) = self.modal.as_mut() {
                        batch.set_busy(false);
                    }
                    self.modal.take().map(Box::new)
                } else {
                    None
                };
                self.batch_modal_owned = false;
                if let Some(pending) = outcome.conflict {
                    return vec![Action::OpenModal(Box::new(Modal::DeploymentChoices(
                        Box::new(super::name_choices::NameChoices::new(pending)),
                    )))];
                }
                if let Some(intent) = outcome.intent {
                    self.history.record(intent);
                }
                match self.batch_origin {
                    Tab::Search => self.search.batch_finished(&outcome.failed),
                    Tab::Tags => self.tags.batch_finished(&outcome.failed),
                    Tab::Presets => self.presets.batch_finished(&outcome.failed),
                    Tab::Repos => self.repos.batch_finished(&outcome.failed),
                    _ => {}
                }
                if outcome.errors.is_empty() {
                    self.toast(outcome.message, Level::Ok);
                } else {
                    self.toast(
                        format!("{}; errors: {}", outcome.message, outcome.errors.len()),
                        Level::Error,
                    );
                }
                if let Some(scope) = changed_scope {
                    self.mutation_finished(scope);
                } else {
                    self.rescan();
                }
                if outcome.errors.is_empty() {
                    vec![]
                } else {
                    vec![Action::OpenModal(Box::new(Modal::Message {
                        kind: MessageKind::Normal,
                        title: "Operation needs attention".into(),
                        lines: outcome.errors,
                        scroll: 0,
                        return_to,
                        rect: Rect::default(),
                    }))]
                }
            }

            TaskOutput::RepositoryFetched(_, Ok(fetched)) => {
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                vec![Action::OpenModal(Box::new(Modal::Repository(Box::new(
                    super::repository_picker::RepositoryPicker::new(fetched, &ctx),
                ))))]
            }
            TaskOutput::RepositoryFetched(reference, Err(e)) => {
                vec![Action::Error(format!("discover {reference}: {e:#}"))]
            }
            TaskOutput::RepositoryRefreshed(alias, result) => {
                if self.repository_refresh_tasks.get(&alias) != Some(&id) {
                    return Vec::new();
                }
                self.repository_refresh_tasks.remove(&alias);
                if !self.repos.inventory_result(&alias, &result) {
                    return Vec::new();
                }
                match result {
                    Ok(inventory) => {
                        let mut updates = 0;
                        let mut attention = 0;
                        for entry in inventory.entries {
                            match entry.state {
                                skills::repository::RepositoryInventoryState::Update { .. } => {
                                    updates += 1
                                }
                                skills::repository::RepositoryInventoryState::Changed {
                                    ..
                                }
                                | skills::repository::RepositoryInventoryState::MissingUpstream {
                                    ..
                                }
                                | skills::repository::RepositoryInventoryState::PossibleMove {
                                    ..
                                }
                                | skills::repository::RepositoryInventoryState::Invalid {
                                    key: Some(_),
                                    ..
                                } => attention += 1,
                                _ => {}
                            }
                        }
                        let message = match (updates, attention) {
                            (0, 0) => format!("{alias} is current"),
                            (updates, 0) => format!("{alias} · {updates} updates"),
                            (0, attention) => format!("{alias} · {attention} attention"),
                            (updates, attention) => {
                                format!("{alias} · {updates} updates · {attention} attention")
                            }
                        };
                        vec![Action::Toast(message)]
                    }
                    Err(error) => vec![Action::Error(format!("refresh {alias}: {error:#}"))],
                }
            }
            TaskOutput::RepositoryRemovalReviewed {
                alias,
                name,
                result,
            } => match result {
                Ok(summary) => vec![Action::OpenModal(Box::new(Modal::remove_source(
                    &alias, &name, &summary,
                )))],
                Err(error) => vec![Action::Error(format!("remove source {alias}: {error:#}"))],
            },
            TaskOutput::RepositoryInstalled(selection, result) => match result {
                Ok(keys) => {
                    let aliases: Vec<_> = selection
                        .names
                        .iter()
                        .filter(|(path, name)| **name != selection.fetched.local_name(path))
                        .map(|(path, name)| format!("{path} → {name}"))
                        .collect();
                    selection.fetched.cleanup();
                    if keys.is_empty() {
                        return vec![Action::Toast(
                            "Already installed; skipped without changes".into(),
                        )];
                    }

                    let mut actions: Vec<Action> = keys
                        .iter()
                        .map(|key| Action::Record(history::Intent::Install { skill: key.clone() }))
                        .collect();
                    let message = format!(
                        "Installed {} skills{}.",
                        keys.len(),
                        if aliases.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "; warning: folder aliases {} (declared names unchanged)",
                                aliases.join(", ")
                            )
                        }
                    );
                    actions.extend([
                        Action::LibraryChanged,
                        Action::Search {
                            query: skills::search::source_query_token(
                                &selection.fetched.repository.display_name(),
                            ),
                            focus_list: true,
                        },
                        Action::OpenModal(Box::new(Modal::install_complete(keys, message))),
                    ]);
                    actions
                }
                Err(e) => vec![
                    Action::Error(format!("install: {e:#}")),
                    Action::OpenModal(Box::new(Modal::Repository(Box::new(
                        super::repository_picker::RepositoryPicker::restore(*selection),
                    )))),
                ],
            },

            TaskOutput::RootStamp(Ok(stamp)) => {
                let changed = self.root_stamp.as_ref() != Some(&stamp);
                if !self.task_ui_blocked() && self.tasks_running == 0 {
                    self.root_stamp = Some(stamp);
                    if changed {
                        self.sync.external_changed();
                        self.refresh_sync_status(false, ProbeReason::ObservedChange);
                        return vec![Action::RefreshInventory];
                    }
                }
                Vec::new()
            }
            // A move can temporarily remove a directory while it is being polled.
            // Keep the last good snapshot and retry; explicit rescans report errors.
            TaskOutput::RootStamp(Err(_)) => Vec::new(),
            TaskOutput::Verified(outcome) => {
                let owns_marker = self.verification_task == Some(id);
                if owns_marker {
                    self.verification_task = None;
                    self.verification_explicit = false;
                    self.health.set_verifying(false);
                }
                if self.latest_scan_task != Some(id) {
                    return self.queued_verification_action();
                }
                self.latest_scan_task = None;
                let mut actions: Vec<_> = outcome.warnings.into_iter().map(Action::Error).collect();
                self.ws.config = outcome.config;
                match outcome.snapshot {
                    Ok(snapshot) => {
                        self.health.set_verification_error(None);
                        self.root_stamp = outcome.stamp;
                        self.snap = snapshot;
                        self.ws.inventory_products = outcome.inventory_products;
                        self.ws.inventory_configured_agents = outcome.inventory_configured_agents;
                        self.verification_attempted = true;
                        self.on_snapshot();
                    }
                    Err(error) => {
                        let error = format!("{error:#}");
                        self.root_stamp = None;
                        self.verification_attempted = true;
                        self.health.set_verification_error(Some(error.clone()));
                        actions.push(Action::Error(format!(
                            "content verification failed: {error}"
                        )));
                    }
                }
                actions.extend(self.queued_verification_action());
                actions
            }
            TaskOutput::Scan(outcome) if self.latest_scan_task == Some(id) => {
                self.latest_scan_task = None;
                let mut actions: Vec<_> = outcome.warnings.into_iter().map(Action::Error).collect();
                self.ws.config = outcome.config;
                let scan_succeeded = match outcome.snapshot {
                    Ok(snapshot) => {
                        self.health.set_verification_error(None);
                        self.root_stamp = outcome.stamp;
                        self.snap = snapshot;
                        self.verification_attempted = false;
                        self.ws.inventory_products = outcome.inventory_products;
                        self.ws.inventory_configured_agents = outcome.inventory_configured_agents;
                        if !self.single_write_running
                            && self.pending_writes.is_empty()
                            && let Some(Modal::Batch(batch)) = self.modal.as_mut()
                        {
                            batch.reconcile_tags();
                        }
                        true
                    }
                    Err(error) => {
                        self.root_stamp = None;
                        actions.push(Action::Error(format!("scan failed: {error:#}")));
                        false
                    }
                };
                self.on_snapshot();
                let queued = if scan_succeeded || self.verification_queued_explicit {
                    self.queued_verification_action()
                } else {
                    self.verification_queued = false;
                    Vec::new()
                };
                if scan_succeeded
                    && queued.is_empty()
                    && !self.verification_queued
                    && self.tab == Tab::Health
                    && self.needs_content_verification()
                    && self.verification_task.is_none()
                {
                    actions.push(Action::VerifyContent { explicit: false });
                }
                actions.extend(queued);
                actions
            }
            TaskOutput::Scan(..) => Vec::new(),
            TaskOutput::Check(results) => {
                let results: Vec<_> = results
                    .into_iter()
                    .filter(|output| {
                        self.snap
                            .get(&output.key)
                            .is_some_and(|record| output.matches(record))
                    })
                    .map(|output| (output.key, output.result))
                    .collect();
                if results.is_empty() {
                    return Vec::new();
                }
                self.search.remember_checks(&results);
                self.repos.remember_checks(&results);
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                // Health records every result. Its summary reports a batch
                // and anything checked while Health is open; a single skill
                // checked elsewhere is reported by name instead.
                let summary = self.health.on_check(&results, &ctx);
                if self.tab == Tab::Health || results.len() > 1 {
                    summary
                } else {
                    self.search.on_check(&results, &ctx)
                }
            }
            TaskOutput::Prepared(key, Ok(prepared)) => {
                if prepared.from_revision.as_deref() == Some(prepared.to_revision.as_str())
                    && !prepared.needs_resolution()
                {
                    prepared.cleanup();
                    return vec![Action::Toast(format!("{key} is up to date"))];
                }
                vec![Action::OpenModal(Box::new(Modal::resolve(prepared)))]
            }
            TaskOutput::Prepared(key, Err(e)) => {
                vec![Action::Error(format!("update {key}: {e:#}"))]
            }
            // Land on the new skill and let deployment remain an explicit next step.
            TaskOutput::Installed(_, Ok(key)) => vec![
                Action::Record(history::Intent::Install { skill: key.clone() }),
                Action::LibraryChanged,
                Action::Search {
                    query: key.clone(),
                    focus_list: true,
                },
                Action::OpenModal(Box::new(Modal::install_complete(
                    vec![key.clone()],
                    format!("Installed {key}."),
                ))),
            ],
            // Multi-skill sources use the same repository picker as direct discovery.
            TaskOutput::Installed(reference, Err(e)) => {
                match e.downcast_ref::<skills::ops::install::NotOneSkill>() {
                    Some(_) => match skills::ops::install::parse_ref(&reference, None, None) {
                        Ok(parsed) => vec![Action::Spawn(Task::DiscoverRepository {
                            label: reference,
                            reference: parsed,
                        })],
                        Err(error) => {
                            vec![Action::Error(format!("discover {reference}: {error:#}"))]
                        }
                    },
                    None => vec![Action::Error(format!("install {reference}: {e:#}"))],
                }
            }
        }
    }

    fn on_paste(&mut self, text: &str) -> Vec<Action> {
        if let Some(terminal) = self.terminal.as_mut() {
            terminal.on_paste(text);
            return vec![];
        }
        if self.context_help.is_some() || self.context_menu.is_some() {
            return vec![];
        }
        if let Some(palette) = self.command_palette.as_mut() {
            return palette
                .paste(text)
                .err()
                .map_or_else(Vec::new, |error| vec![Action::Error(error)]);
        }
        if self.focus == AppFocus::Tabs
            && self.modal.is_none()
            && !self.active_view().overlay_open()
        {
            return vec![];
        }

        if self.quit_prompt.is_some() || (self.batch_running && self.batch_modal_owned) {
            return vec![];
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        if let Some(modal) = self.modal.as_mut() {
            return modal.paste(text, &ctx);
        }
        match self.tab {
            Tab::Search => self.search.paste(text, &ctx),
            Tab::Tags => self.tags.paste(text, &ctx),
            Tab::Presets => self.presets.paste(text, &ctx),
            Tab::Health => self.health.paste(text, &ctx),
            Tab::Repos => self.repos.paste(text, &ctx),
            Tab::Router => self.router.paste(text, &ctx),
            Tab::Agents => self.agents.paste(text, &ctx),
        }
    }

    fn on_key(&mut self, k: KeyEvent) -> Vec<Action> {
        if let Some(terminal) = self.terminal.as_mut() {
            if terminal.on_key(k) {
                self.close_terminal("Terminal closed; refreshing Library".into());
            }
            return vec![];
        }
        if k.code == KeyCode::F(1) && k.modifiers.is_empty() {
            self.toggle_context_help();
            return vec![];
        }
        if let Some(help) = self.context_help.as_mut() {
            if help.key(k) {
                self.context_help = None;
            }
            return vec![];
        }
        if let Some(prompt) = self.quit_prompt.as_mut() {
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => self.quit_prompt = None,
                KeyCode::Left | KeyCode::Right => {
                    prompt.force_exit_selected = !prompt.force_exit_selected;
                }
                KeyCode::Enter => {
                    self.quit = prompt.force_exit_selected;
                    self.quit_prompt = None;
                }
                _ => {}
            }
            return vec![];
        }
        if keymap::control(k, 'c') {
            return vec![Action::Quit];
        }
        if let Some(menu) = self.context_menu.as_mut() {
            let event = menu.key(k);
            return self.context_event(event);
        }
        if let Some(palette) = self.command_palette.as_mut() {
            let event = palette.key(k);
            return self.palette_event(event);
        }
        if self.batch_running && self.batch_modal_owned {
            return vec![];
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        if let Some(m) = self.modal.as_mut() {
            return m.handle_key(k, &ctx);
        }
        if self.active_view().overlay_open() {
            return match self.tab {
                Tab::Search => self.search.handle_key(k, &ctx),
                Tab::Tags => self.tags.handle_key(k, &ctx),
                Tab::Presets => self.presets.handle_key(k, &ctx),
                Tab::Agents => self.agents.handle_key(k, &ctx),
                Tab::Health => self.health.handle_key(k, &ctx),
                Tab::Repos => self.repos.handle_key(k, &ctx),
                Tab::Router => self.router.handle_key(k, &ctx),
            };
        }
        // Library and Agents View are available from the tab strip too. Keep App focus at
        // its origin: the page overlay owns input/footer until it closes.
        if self.tab == Tab::Search && k.code == KeyCode::F(2) && k.modifiers.is_empty() {
            return self.search.handle_key(k, &ctx);
        }
        if self.tab == Tab::Agents && k.code == KeyCode::F(2) && k.modifiers.is_empty() {
            return self.agents.handle_key(k, &ctx);
        }
        match k.code {
            KeyCode::Char('r') if keymap::control(k, 'r') => {
                return if self.tab == Tab::Health {
                    vec![
                        Action::VerifyContent { explicit: true },
                        Action::Toast("checking local content".into()),
                    ]
                } else {
                    vec![Action::Rescan, Action::Toast("rescanning".into())]
                };
            }
            KeyCode::Char('o') if keymap::control(k, 'o') => {
                let enabled = !self.settings.tags_enabled;
                return vec![Action::OpenModal(Box::new(Modal::confirm_write(
                    "Settings · Tags".into(),
                    vec![format!("Tags: {} → {}", !enabled, enabled), "Hide or show tag classification throughout the interface. Existing data and preset membership are preserved.".into()],
                    Box::new(move |ws| { skills::config::Config::set_tags_enabled(&ws.root, enabled)?; Ok(format!("Tags {}", if enabled { "enabled" } else { "disabled" })) })
                )))];
            }
            KeyCode::Char('g') if keymap::control(k, 'g') => {
                return vec![Action::OpenModal(Box::new(Modal::help()))];
            }
            KeyCode::Char('z') if keymap::control(k, 'z') => return self.step(Step::Undo),
            KeyCode::Char('y') if keymap::control(k, 'y') => return self.step(Step::Redo),
            _ => {}
        }
        let in_search_input = self.text_input_focused();
        if in_search_input && !matches!(k.code, KeyCode::Tab | KeyCode::BackTab) {
            return match self.tab {
                Tab::Search => self.search.handle_key(k, &ctx),
                Tab::Tags => self.tags.handle_key(k, &ctx),
                Tab::Presets => self.presets.handle_key(k, &ctx),
                Tab::Agents => self.agents.handle_key(k, &ctx),
                Tab::Health => self.health.handle_key(k, &ctx),
                Tab::Repos => self.repos.handle_key(k, &ctx),
                Tab::Router => self.router.handle_key(k, &ctx),
            };
        }
        if !keymap::plain(k) {
            if self.focus == AppFocus::Tabs {
                return vec![];
            }
            return match self.tab {
                Tab::Search => self.search.handle_control_key(k, &ctx),
                Tab::Tags => self.tags.handle_control_key(k, &ctx),
                Tab::Presets => self.presets.handle_control_key(k, &ctx),
                Tab::Agents => self.agents.handle_control_key(k, &ctx),
                Tab::Health => self.health.handle_control_key(k, &ctx),
                Tab::Repos => self.repos.handle_control_key(k, &ctx),
                Tab::Router => self.router.handle_control_key(k, &ctx),
            };
        }
        if keymap::character(k, ':') {
            self.command_palette = Some(CommandPalette::default());
            return vec![];
        }
        let actions_menu = if self.focus == AppFocus::Page && keymap::character(k, 'a') {
            match self.tab {
                Tab::Search => self.search.actions_menu(&ctx),
                Tab::Tags => self.tags.actions_menu(&ctx),
                Tab::Presets => self.presets.actions_menu(&ctx),
                Tab::Agents => self.agents.actions_menu(&ctx),
                Tab::Health => self.health.actions_menu(&ctx),
                Tab::Repos => self.repos.actions_menu(&ctx),
                Tab::Router => self.router.actions_menu(&ctx),
            }
        } else {
            None
        };
        if let Some(mut request) = actions_menu {
            request.title = format!("Actions · {}", request.title);
            self.context_menu = Some(ContextMenu::keyboard(request));
            return vec![];
        }
        if keymap::character(k, 'a') {
            return vec![];
        }
        if self.focus == AppFocus::Tabs {
            let tabs = Tab::visible(self.settings.tags_enabled);
            let index = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => return vec![Action::Quit],
                KeyCode::Enter | KeyCode::Down => {
                    self.enter_page();
                    if k.code == KeyCode::Down {
                        match self.tab {
                            Tab::Search => self.search.focus_input(),
                            Tab::Tags => self.tags.focus_from_above(),
                            Tab::Presets => self.presets.focus_from_above(),
                            Tab::Repos => self.repos.focus_from_above(),
                            Tab::Router => self.router.focus_from_above(),
                            Tab::Health => self.health.focus_input(),
                            _ => {}
                        }
                    }
                    return vec![];
                }
                KeyCode::Left | KeyCode::BackTab => {
                    return vec![Action::SwitchTab(
                        tabs[(index + tabs.len() - 1) % tabs.len()],
                    )];
                }
                KeyCode::Right | KeyCode::Tab => {
                    return vec![Action::SwitchTab(tabs[(index + 1) % tabs.len()])];
                }
                KeyCode::Char(c @ '1'..='7') if keymap::plain(k) => {
                    return tabs
                        .get((c as u8 - b'1') as usize)
                        .map(|t| vec![Action::SwitchTab(*t)])
                        .unwrap_or_default();
                }
                KeyCode::Char('?') if keymap::plain(k) => {
                    return vec![Action::OpenModal(Box::new(Modal::help()))];
                }
                // The Router page advertises its keys in an otherwise empty
                // pane, so a letter typed from the tab strip goes to the page.
                KeyCode::Char(_) if self.tab == Tab::Router && keymap::plain(k) => {
                    self.focus = AppFocus::Page;
                    self.router.focus_root();
                }
                _ => return vec![],
            }
        }
        if self.tab == Tab::Agents && self.agents.group_popup_open() {
            return self.agents.handle_key(k, &ctx);
        }
        if matches!(k.code, KeyCode::Tab | KeyCode::BackTab) {
            if self.tab == Tab::Tags && self.tags.dialog_open() {
                return vec![];
            }
            let tabs = Tab::visible(self.settings.tags_enabled);
            let index = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);
            let delta = if k.code == KeyCode::Tab {
                1
            } else {
                tabs.len() - 1
            };
            return vec![Action::SwitchTab(tabs[(index + delta) % tabs.len()])];
        }
        if self.tab == Tab::Agents
            && let Some(actions) = self.agents.handle_matrix_key(k, &ctx)
        {
            return actions;
        }
        // Any text field that holds the keyboard keeps its digits and slashes;
        // the Tags page has one of its own for colours and merge targets.
        if self.modal.is_none()
            && self.tab == Tab::Agents
            && (self.agents.editing() || k.code == KeyCode::Char('/'))
        {
            return self.agents.handle_key(
                k,
                &Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                },
            );
        }
        match k.code {
            KeyCode::Char('R') if keymap::plain(k) => {
                return vec![Action::OpenModal(Box::new(Modal::repositories(&ctx)))];
            }
            KeyCode::Char('?') if keymap::plain(k) => {
                return vec![Action::OpenModal(Box::new(Modal::help()))];
            }
            KeyCode::Char(c @ '1'..='7') if keymap::plain(k) => {
                return Tab::visible(self.settings.tags_enabled)
                    .get((c as u8 - b'1') as usize)
                    .map(|t| vec![Action::SwitchTab(*t)])
                    .unwrap_or_default();
            }
            _ => {}
        }
        match self.tab {
            Tab::Search => self.search.handle_key(k, &ctx),
            Tab::Tags => self.tags.handle_key(k, &ctx),
            Tab::Presets => self.presets.handle_key(k, &ctx),
            Tab::Agents => self.agents.handle_key(k, &ctx),
            Tab::Health => self.health.handle_key(k, &ctx),
            Tab::Repos => self.repos.handle_key(k, &ctx),
            Tab::Router => self.router.handle_key(k, &ctx),
        }
    }

    fn palette_event(&mut self, event: PaletteEvent) -> Vec<Action> {
        match event {
            PaletteEvent::Stay => vec![],
            PaletteEvent::Close => {
                self.command_palette = None;
                vec![]
            }
            PaletteEvent::Execute(command) => {
                self.command_palette = None;
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                match command {
                    AppCommand::Rescan => vec![Action::Rescan, Action::Toast("rescanning".into())],
                    AppCommand::VerifyContent => {
                        vec![Action::VerifyContent { explicit: true }]
                    }
                    AppCommand::Install => vec![Action::OpenModal(Box::new(Modal::install()))],
                    AppCommand::Repositories => {
                        vec![Action::OpenModal(Box::new(Modal::repositories(&ctx)))]
                    }
                    AppCommand::Repair => vec![Action::OpenModal(Box::new(Modal::HealthRepair(
                        Box::default(),
                    )))],
                    AppCommand::MigrationReport => {
                        if let Some(report) = &self.ws.migration {
                            vec![Action::OpenModal(Box::new(Modal::migration_recovery(
                                report,
                            )))]
                        } else {
                            self.toast(
                                "No metadata migration ran when this library was opened.",
                                Level::Info,
                            );
                            vec![]
                        }
                    }
                    AppCommand::RootSync => self.open_sync(true),
                    AppCommand::ToggleTags => {
                        let enabled = !self.settings.tags_enabled;
                        vec![Action::OpenModal(Box::new(Modal::confirm_write(
                            "Settings · Tags".into(),
                            vec![format!("Tags: {} → {}", !enabled, enabled), "Hide or show tag classification throughout the interface. Existing data and preset membership are preserved.".into()],
                            Box::new(move |ws| { skills::config::Config::set_tags_enabled(&ws.root, enabled)?; Ok(format!("Tags {}", if enabled { "enabled" } else { "disabled" })) })
                        )))]
                    }
                    AppCommand::Undo => self.step(Step::Undo),
                    AppCommand::Redo => self.step(Step::Redo),
                    AppCommand::Help => vec![Action::OpenModal(Box::new(Modal::help()))],
                }
            }
        }
    }

    fn text_input_focused(&self) -> bool {
        self.focus == AppFocus::Page
            && ((self.tab == Tab::Search && self.search.input_focused())
                || (self.tab == Tab::Tags && self.tags.input_focused())
                || (self.tab == Tab::Presets && self.presets.input_focused())
                || (self.tab == Tab::Health && self.health.input_focused())
                || (self.tab == Tab::Repos && self.repos.input_focused())
                || (self.tab == Tab::Router && self.router.input_focused())
                || (self.tab == Tab::Agents && self.agents.editing()))
    }

    fn actions_available(&self) -> bool {
        if self.focus != AppFocus::Page || self.text_input_focused() {
            return false;
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        match self.tab {
            Tab::Search => self.search.actions_menu(&ctx),
            Tab::Tags => self.tags.actions_menu(&ctx),
            Tab::Presets => self.presets.actions_menu(&ctx),
            Tab::Agents => self.agents.actions_menu(&ctx),
            Tab::Health => self.health.actions_menu(&ctx),
            Tab::Repos => self.repos.actions_menu(&ctx),
            Tab::Router => self.router.actions_menu(&ctx),
        }
        .is_some()
    }

    fn active_view(&self) -> &dyn View {
        match self.tab {
            Tab::Search => &self.search,
            Tab::Tags => &self.tags,
            Tab::Presets => &self.presets,
            Tab::Agents => &self.agents,
            Tab::Health => &self.health,
            Tab::Repos => &self.repos,
            Tab::Router => &self.router,
        }
    }

    fn active_view_mut(&mut self) -> &mut dyn View {
        match self.tab {
            Tab::Search => &mut self.search,
            Tab::Tags => &mut self.tags,
            Tab::Presets => &mut self.presets,
            Tab::Agents => &mut self.agents,
            Tab::Health => &mut self.health,
            Tab::Repos => &mut self.repos,
            Tab::Router => &mut self.router,
        }
    }

    fn global_hints_visible(&self) -> bool {
        self.context_help.is_none()
            && self.modal.is_none()
            && self.quit_prompt.is_none()
            && self.context_menu.is_none()
            && self.command_palette.is_none()
            && !self.text_input_focused()
            && !self.active_view().overlay_open()
    }

    fn context_event(&mut self, event: MenuEvent) -> Vec<Action> {
        match event {
            MenuEvent::Stay => vec![],
            MenuEvent::Close => {
                self.context_menu = None;
                vec![]
            }
            MenuEvent::Execute(command) => {
                let Some(menu) = self.context_menu.take() else {
                    return vec![];
                };
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                let target = &menu.request.target;
                match self.tab {
                    Tab::Search => self.search.context_execute(target, command, &ctx),
                    Tab::Tags => self.tags.context_execute(target, command, &ctx),
                    Tab::Presets => self.presets.context_execute(target, command, &ctx),
                    Tab::Repos => self.repos.context_execute(target, command, &ctx),
                    Tab::Router => self.router.context_execute(target, command, &ctx),
                    Tab::Agents => self.agents.context_execute(target, command, &ctx),
                    Tab::Health => self.health.context_execute(target, command, &ctx),
                }
            }
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) -> Vec<Action> {
        if let Some(terminal) = self.terminal.as_mut() {
            terminal.on_mouse(m);
            return vec![];
        }
        if let Some(help) = self.context_help.as_mut() {
            if help.mouse(m, self.settings.interaction.wheel_rows) {
                self.context_help = None;
            }
            return vec![];
        }
        if m.kind == MouseEventKind::Down(MouseButton::Left)
            && self.footer_message_rect.contains((m.column, m.row).into())
        {
            self.toggle_context_help();
            return vec![];
        }
        if let Some(prompt) = self.quit_prompt.as_ref() {
            if super::widgets::popup_mouse(m, prompt.area)
                == super::widgets::PopupMouse::OutsidePress
            {
                self.quit_prompt = None;
                return vec![];
            }
            if m.kind == MouseEventKind::Down(MouseButton::Left) {
                let point = (m.column, m.row).into();
                if prompt.force_exit_button.contains(point) {
                    self.quit = true;
                    self.quit_prompt = None;
                } else if prompt.cancel_button.contains(point) || !prompt.area.contains(point) {
                    self.quit_prompt = None;
                }
            }
            return vec![];
        }
        if let Some(menu) = self.context_menu.as_mut() {
            let event = menu.mouse(m);
            return self.context_event(event);
        }
        if let Some(palette) = self.command_palette.as_mut() {
            let event = palette.mouse(m);
            return self.palette_event(event);
        }
        if self.batch_running && self.batch_modal_owned {
            return vec![];
        }
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        if let Some(modal) = self.modal.as_mut() {
            return modal.handle_mouse(m, &ctx);
        }
        // Every page-owned overlay receives pointer events before background
        // tabs, sync controls or split panes can change keyboard focus.
        if self.active_view().mouse_overlay_open() {
            return match self.tab {
                Tab::Search => self.search.handle_mouse(m, &ctx),
                Tab::Tags => self.tags.handle_mouse(m, &ctx),
                Tab::Presets => self.presets.handle_mouse(m, &ctx),
                Tab::Agents => self.agents.handle_mouse(m, &ctx),
                Tab::Health => self.health.handle_mouse(m, &ctx),
                Tab::Repos => self.repos.handle_mouse(m, &ctx),
                Tab::Router => self.router.handle_mouse(m, &ctx),
            };
        }
        if m.kind == MouseEventKind::Down(MouseButton::Left)
            && self.modal.is_none()
            && self.context_menu.is_none()
            && self.command_palette.is_none()
            && self.sync_button.contains((m.column, m.row).into())
        {
            return self.open_sync(true);
        }
        if m.kind == MouseEventKind::Down(MouseButton::Right) {
            let request = match self.tab {
                Tab::Search => self.search.context_menu(m.column, m.row, &ctx),
                Tab::Tags => self.tags.context_menu(m.column, m.row, &ctx),
                Tab::Presets => self.presets.context_menu(m.column, m.row, &ctx),
                Tab::Repos => self.repos.context_menu(m.column, m.row, &ctx),
                Tab::Router => self.router.context_menu(m.column, m.row, &ctx),
                Tab::Agents => self.agents.context_menu(m.column, m.row, &ctx),
                Tab::Health => self.health.context_menu(m.column, m.row, &ctx),
            };
            if let Some(request) = request {
                self.focus = AppFocus::Page;
                self.context_menu = Some(ContextMenu::new(request, m.column, m.row));
            }
            return vec![];
        }
        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && let Some((_, tab)) = self
                .tab_rects
                .iter()
                .find(|(r, _)| r.contains((m.column, m.row).into()))
        {
            let tab = *tab;
            self.switch_tab(tab);
            self.focus = AppFocus::Page;
            if tab == Tab::Health && self.needs_content_verification() {
                self.verify_content(false);
            }
            return vec![];
        }
        if !self.body.contains((m.column, m.row).into()) {
            return Vec::new();
        }
        if matches!(m.kind, MouseEventKind::Down(_)) {
            self.focus = AppFocus::Page;
        } else if self.focus == AppFocus::Tabs {
            return vec![];
        }
        match self.tab {
            Tab::Search => self.search.handle_mouse(m, &ctx),
            Tab::Tags => self.tags.handle_mouse(m, &ctx),
            Tab::Presets => self.presets.handle_mouse(m, &ctx),
            Tab::Agents => self.agents.handle_mouse(m, &ctx),
            Tab::Health => self.health.handle_mouse(m, &ctx),
            Tab::Repos => self.repos.handle_mouse(m, &ctx),
            Tab::Router => self.router.handle_mouse(m, &ctx),
        }
    }

    fn apply(&mut self, action: Action) {
        self.apply_scoped(action, MutationScope::Library);
    }

    fn apply_scoped(&mut self, action: Action, scope: MutationScope) {
        if self.preference_dispatch || self.view_state.is_none() {
            self.apply_scoped_inner(action, scope);
            return;
        }
        let before = self.view_preferences();
        self.preference_dispatch = true;
        self.apply_scoped_inner(action, scope);
        self.preference_dispatch = false;
        self.save_view_preferences(before);
    }

    fn apply_scoped_inner(&mut self, action: Action, scope: MutationScope) {
        if let Action::Deployment(action) = action {
            self.apply_scoped(*action, MutationScope::Deployment);
            return;
        }
        let writes = matches!(
            &action,
            Action::Write(_)
                | Action::Spawn(_)
                | Action::EditNote(_)
                | Action::WriteMeta(_)
                | Action::SubmitInput(_)
                | Action::ApplyLinks { .. }
                | Action::ConfirmLinks { .. }
                | Action::BatchMeta(..)
                | Action::BatchLinks { .. }
                | Action::BackgroundWrite { .. }
        );
        let single_write = matches!(
            &action,
            Action::Write(_)
                | Action::WriteMeta(_)
                | Action::SubmitInput(_)
                | Action::ApplyLinks { .. }
        );
        if writes
            && ((self.batch_running && !(self.single_write_running && single_write))
                || (self.sync.switching() && scope == MutationScope::Library))
        {
            self.toast(
                "An operation is still running; retry when it finishes",
                Level::Info,
            );
            return;
        }

        match action {
            Action::SetLayout { scope, layout } => {
                if scope == LayoutScope::Library && self.search.set_scoped_layout(layout) {
                    return;
                }
                self.session_settings.set_layout(scope, layout);
                self.settings
                    .reload(&self.ws.config, &self.session_settings);
            }
            Action::SelectAgentSkills {
                keys,
                title,
                checked,
                agent,
            } => {
                self.apply(Action::SelectSkills {
                    keys,
                    title,
                    checked,
                });
                self.search.restrict_agent(agent);
            }
            Action::Quit => {
                self.sync_if_ready();
                if self.tasks_running == 0 {
                    self.quit = true;
                } else if self.sync.syncing() {
                    self.quit_prompt = Some(QuitPrompt::for_sync());
                } else {
                    self.quit_prompt = Some(QuitPrompt::default());
                }
            }
            Action::SelectSkills {
                keys,
                title,
                checked,
            } => {
                self.switch_tab(Tab::Search);
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                self.search.select_scope(keys, title, checked, &ctx);
            }
            Action::Toast(t) => self.toast(t, Level::Ok),
            Action::Error(t) => self.toast(t, Level::Error),
            Action::Rescan => {
                self.ws.reads.clear();
                self.rescan();
            }
            Action::RefreshInventory => self.rescan(),
            Action::VerifyContent { explicit } => self.verify_content(explicit),
            Action::RefreshSyncStatus { remote, reason } => {
                self.refresh_sync_status(remote, reason)
            }
            Action::LibraryChanged => self.library_changed(),
            Action::Deployment(_) => unreachable!("deployment actions are unwrapped above"),
            Action::Spawn(task) => self.spawn(task),
            Action::OpenModal(m) => {
                self.context_menu = None;
                self.command_palette = None;
                self.modal = Some(*m);
            }
            Action::CloseModal => {
                self.modal = match self.modal.take() {
                    Some(Modal::Message { return_to, .. }) => return_to.map(|modal| *modal),
                    _ => None,
                };
            }
            Action::SubmitInput(mut actions) => {
                let prompt = self.modal.take();
                if actions.is_empty() {
                    return;
                }
                let first = actions.remove(0);
                let (scope, first) = match first {
                    Action::Deployment(action) => (MutationScope::Deployment, *action),
                    action => (scope, action),
                };
                match first {
                    Action::Error(error) => {
                        self.modal = prompt;
                        self.toast(error, Level::Error);
                    }
                    Action::Write(write) => self.spawn_write(
                        scope,
                        Box::new(move |ws| write(ws).map(|message| (message, None))),
                        prompt,
                        actions,
                        None,
                    ),
                    Action::WriteMeta(write) => {
                        self.spawn_write(scope, write, prompt, actions, None)
                    }
                    other => {
                        self.apply_scoped(other, scope);
                        for action in actions {
                            self.apply_scoped(action, scope);
                        }
                    }
                }
            }
            Action::BackToParent => self.focus = AppFocus::Tabs,
            Action::SwitchTab(t) => {
                self.switch_tab(t);
                self.focus = AppFocus::Tabs;
                if t == Tab::Health && self.needs_content_verification() {
                    self.verify_content(false);
                }
            }
            Action::SelectPreset(name) => self.presets.select(&name),
            Action::SelectTag(name) => self.tags.select(&name, &self.snap),
            Action::Search { query, focus_list } => {
                self.focus = AppFocus::Page;
                self.switch_tab(Tab::Search);
                let ctx = Ctx {
                    ws: &self.ws,
                    snap: &self.snap,
                    settings: &self.settings,
                };
                self.search.set_query(&query, &ctx);
                if focus_list {
                    self.search.focus_list();
                } else {
                    self.search.focus_input();
                }
            }
            Action::OpenTerminal(skill) => self.open_terminal(skill),
            Action::EditNote(skill) => {
                let initial = self
                    .snap
                    .get(&skill)
                    .and_then(|r| r.note.clone())
                    .unwrap_or_default();
                self.external = Some(External::EditNote { skill, initial });
            }
            Action::ApplyLinks { title, actions } => {
                if !deploy::name_conflicts(&self.snap, &actions).is_empty() {
                    match skills::ops::name_choices::Pending::for_actions(
                        &self.ws, &self.snap, &actions,
                    ) {
                        Ok(Some(pending)) => {
                            self.modal = Some(Modal::DeploymentChoices(Box::new(
                                super::name_choices::NameChoices::new(pending),
                            )))
                        }
                        Err(error) => self.toast(format!("{error:#}"), Level::Error),
                        Ok(None) => {}
                    }
                    return;
                }
                if !actions.iter().any(|a| a.is_change()) {
                    let reason = actions.iter().find_map(|a| match a {
                        deploy::Action::Skip { reason, .. } => Some(reason.clone()),
                        _ => None,
                    });
                    self.toast(
                        reason.unwrap_or_else(|| "nothing to do".into()),
                        Level::Info,
                    );
                    return;
                }
                if self.single_write_running || !self.pending_writes.is_empty() {
                    let message = deploy::summarize(&actions);
                    self.spawn_write(
                        MutationScope::Deployment,
                        Box::new(move |_| {
                            deploy::apply(&actions)?;
                            Ok((message, history::Intent::from_actions(&actions)))
                        }),
                        None,
                        vec![],
                        Some(format!("{title} failed")),
                    );
                } else {
                    match deploy::apply(&actions) {
                        Ok(_) => {
                            self.toast(deploy::summarize(&actions), Level::Ok);
                            if let Some(intent) = history::Intent::from_actions(&actions) {
                                self.history.record(intent);
                            }
                        }
                        Err(e) => self.toast(format!("{title} failed: {e:#}"), Level::Error),
                    }
                    self.rescan();
                }
            }
            Action::ConfirmLinks { title, actions } => {
                match skills::ops::name_choices::Pending::for_actions(
                    &self.ws, &self.snap, &actions,
                ) {
                    Ok(Some(pending)) => {
                        self.modal = Some(Modal::DeploymentChoices(Box::new(
                            super::name_choices::NameChoices::new(pending),
                        )))
                    }
                    Ok(None) => self.modal = Some(Modal::confirm(title, actions)),
                    Err(error) => self.toast(format!("{error:#}"), Level::Error),
                }
            }

            Action::Record(intent) => self.history.record(intent),
            Action::Step(Step::Undo) => self.history.commit_undo(),
            Action::Step(Step::Redo) => self.history.commit_redo(),
            Action::Write(write) => self.spawn_write(
                scope,
                Box::new(move |ws| write(ws).map(|message| (message, None))),
                None,
                vec![],
                None,
            ),
            Action::BackgroundWrite { title, write, keys } => {
                self.spawn_batch(super::event::BatchWork::Metadata(scope, write, keys), title);
            }
            Action::BatchMeta(write, keys) => {
                self.spawn_batch(
                    super::event::BatchWork::Metadata(scope, write, keys.clone()),
                    format!("Applying metadata to {} skills…", keys.len()),
                );
            }
            Action::BatchLinks {
                title,
                actions,
                keys,
            } => {
                self.spawn_batch(super::event::BatchWork::Links(actions, keys), title);
            }
            Action::WriteMeta(write) => self.spawn_write(scope, write, None, vec![], None),
        }
    }

    fn enter_page(&mut self) {
        self.focus = AppFocus::Page;
        let view: &mut dyn View = match self.tab {
            Tab::Search => &mut self.search,
            Tab::Tags => &mut self.tags,
            Tab::Presets => &mut self.presets,
            Tab::Agents => &mut self.agents,
            Tab::Repos => &mut self.repos,
            Tab::Router => &mut self.router,
            Tab::Health => &mut self.health,
        };
        view.focus_root();
    }

    /// Make `t` the active tab. The view is told only when the tab actually
    /// changes: a key for the tab already showing is not a return to it, and
    /// must not throw away a focus the user has just set.
    fn switch_tab(&mut self, t: Tab) {
        self.context_menu = None;
        self.command_palette = None;
        let t = if t == Tab::Tags && !self.settings.tags_enabled {
            Tab::Search
        } else {
            t
        };
        if t == self.tab {
            return;
        }
        self.search.clear_selection();
        self.search.restore_results(&Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        });
        self.tab = t;
        if t == Tab::Agents && self.agents_dirty {
            self.agents.refresh(&Ctx {
                ws: &self.ws,
                snap: &self.snap,
                settings: &self.settings,
            });
            self.agents_dirty = false;
        }
        if t == Tab::Repos && self.repos_dirty {
            self.repos.refresh(&Ctx {
                ws: &self.ws,
                snap: &self.snap,
                settings: &self.settings,
            });
            self.repos_dirty = false;
        }
        let view: &mut dyn View = match t {
            Tab::Search => &mut self.search,
            Tab::Tags => &mut self.tags,
            Tab::Presets => &mut self.presets,
            Tab::Agents => &mut self.agents,
            Tab::Health => &mut self.health,
            Tab::Repos => &mut self.repos,
            Tab::Router => &mut self.router,
        };
        view.enter();
    }

    /// Take one step back or forward. The plan is worked out against the tree
    /// as it stands, so anything changed since is skipped rather than forced.
    fn step(&mut self, dir: Step) -> Vec<Action> {
        if self.batch_running {
            return vec![Action::Toast(
                "An operation is still running; retry when it finishes".into(),
            )];
        }

        let entry = match dir {
            Step::Undo => self.history.last(),
            Step::Redo => self.history.next_redo(),
        };
        let Some(entry) = entry else {
            return vec![Action::Toast(match dir {
                Step::Undo => "nothing to undo".into(),
                Step::Redo => "nothing to redo".into(),
            })];
        };
        let intent = entry.intent.clone();
        let what = intent.describe();
        // Time has passed since the step was taken, so plan against the tree as
        // it is now rather than the snapshot on screen.
        let snap = match self.ws.scan_for_links() {
            Ok(s) => s,
            Err(e) => return vec![Action::Error(format!("scan failed: {e:#}"))],
        };
        let plan = match dir {
            Step::Undo => history::undo_plan(&self.ws, &snap, &intent),
            Step::Redo => history::redo_plan(&self.ws, &snap, &intent),
        };
        match plan {
            Ok(Plan::Links(actions)) => {
                let verb = if dir == Step::Undo { "undo" } else { "redo" };
                self.modal = Some(Modal::confirm_then(
                    format!("{verb}: {what}"),
                    actions,
                    Some(dir),
                ));
                vec![]
            }
            Ok(Plan::Write { describe, apply }) => {
                self.modal = Some(Modal::undo_write(describe, apply, dir));
                vec![]
            }
            // Nothing left for this step to do, either because someone already
            // put things where it would leave them or because they went
            // somewhere else entirely. Drop the entry rather than offer a
            // change with nothing in it, and say which it was.
            Ok(Plan::Nothing(why)) if why.starts_with("blocked: ") => vec![Action::Error(why)],
            Ok(Plan::Nothing(why)) => {
                match dir {
                    Step::Undo => self.history.commit_undo(),
                    Step::Redo => self.history.commit_redo(),
                }
                vec![Action::Toast(why)]
            }
            Err(e) => vec![Action::Error(format!("{e:#}"))],
        }
    }

    fn spawn_write(
        &mut self,
        scope: MutationScope,
        write: MetaFn,
        prompt: Option<Modal>,
        then: Vec<Action>,
        error_prefix: Option<String>,
    ) {
        let work = WriteWork {
            scope,
            write,
            prompt: prompt.map(Box::new),
            then,
            error_prefix,
        };
        if self.single_write_running {
            self.pending_writes.push_back(work);
        } else {
            self.start_write(work);
        }
    }

    fn start_next_write(&mut self) {
        if let Some(work) = self.pending_writes.pop_front() {
            self.start_write(work);
        }
    }

    fn start_write(&mut self, work: WriteWork) {
        self.single_write_running = true;
        self.batch_running = true;
        self.next_task_id += 1;
        let id = self.next_task_id;
        self.tasks_running += 1;
        self.toasts.start(id, "Applying change…".into());
        if let Err(failure) = spawn_write(self.ws.clone(), work, id, self.tx.clone()) {
            self.single_write_running = false;
            self.batch_running = false;
            self.tasks_running = self.tasks_running.saturating_sub(1);
            self.toasts.finish(id);
            if let Some(prompt) = failure.prompt {
                self.modal = Some(*prompt);
            }
            self.toast(
                format!("Cannot start write: {}", failure.error),
                Level::Error,
            );
            self.start_next_write();
        }
    }

    fn spawn_batch(&mut self, work: super::event::BatchWork, title: String) {
        if self.batch_running {
            return;
        }
        self.batch_running = true;
        self.batch_origin = self.tab;
        self.batch_modal_owned =
            matches!(self.modal, Some(Modal::Batch(_) | Modal::PresetSkills(_)));
        self.next_task_id += 1;
        let id = self.next_task_id;
        self.tasks_running += 1;
        self.toasts.start(id, title);
        if let Some(Modal::Batch(batch)) = self.modal.as_mut() {
            batch.set_busy(true);
        }
        if let Err(e) = super::event::spawn_batch(self.ws.clone(), work, id, self.tx.clone()) {
            self.batch_running = false;
            self.tasks_running = self.tasks_running.saturating_sub(1);
            self.toasts.finish(id);
            if let Some(Modal::Batch(batch)) = self.modal.as_mut() {
                batch.set_busy(false);
            }
            self.toast(format!("Cannot start batch: {e}"), Level::Error);
        }
    }

    fn spawn(&mut self, task: Task) {
        if self.sync.switching() && task.writes_library() {
            self.toast(
                "Root sync is updating the Library; retry when it finishes",
                Level::Info,
            );
            return;
        }
        if task.is_root_operation() {
            if self.tasks_running > 0 {
                self.toast(
                    "Wait for the current operation before changing root backup",
                    Level::Info,
                );
                return;
            }
            if task.is_root_sync() {
                if let Task::Sync(request) = &task
                    && !request.dry_run
                    && !self.sync.syncing()
                {
                    self.sync.start_manual_sync();
                }
            } else {
                self.batch_running = true;
            }
        }
        if matches!(task, Task::RepairApply(_)) {
            self.batch_running = true;
        }
        if task.is_root_operation() && matches!(self.modal, Some(Modal::Sync(_))) {
            self.modal = None;
        }
        self.tasks_running += 1;
        self.next_task_id += 1;
        let id = self.next_task_id;
        if task.is_root_operation() {
            self.root_tasks_running.insert(id);
        }
        match &task {
            Task::Scan => {
                self.latest_scan_task = Some(id);
                self.verification_attempted = false;
                if self.verification_task.is_some()
                    && (self.verification_explicit || self.tab == Tab::Health)
                {
                    self.verification_queued = true;
                    self.verification_queued_explicit |= self.verification_explicit;
                }
            }
            Task::Verify => {
                self.latest_scan_task = Some(id);
                self.verification_task = Some(id);
                self.health.set_verification_error(None);
                self.health.set_verifying(true);
            }
            Task::RefreshRepository(alias) => {
                self.repository_refresh_tasks.insert(alias.clone(), id);
                self.repos.refreshing(alias);
            }
            _ => {}
        }
        let label = task.label();
        if let Some(label) = label {
            self.toasts.start(id, label);
        }
        spawn_task(self.ws.clone(), task, id, self.tx.clone());
    }

    fn open_terminal(&mut self, key: String) {
        if self.terminal.is_some() {
            return;
        }
        let program = super::terminal::shell(self.terminal_shell.as_deref()).to_os_string();
        let result = super::terminal::skill_directory(&self.ws, &key).and_then(|cwd| {
            super::terminal::Terminal::open(&program, key, cwd, self.terminal_area, self.tx.clone())
        });
        match result {
            Ok(terminal) => {
                self.context_help = None;
                self.context_menu = None;
                self.command_palette = None;
                self.terminal = Some(terminal);
            }
            Err(error) => self.toast(
                format!(
                    "Cannot open terminal ({}): {error:#}",
                    program.to_string_lossy()
                ),
                Level::Error,
            ),
        }
    }

    fn service_terminal(&mut self) {
        let Some(terminal) = self.terminal.as_mut() else {
            return;
        };
        let result = terminal.service();
        let overflow = terminal.session.take_overflow();
        if overflow {
            self.toast(
                "Terminal input buffer full; excess input discarded",
                Level::Info,
            );
        }
        match result {
            Ok(Some(status)) => {
                use std::os::unix::process::ExitStatusExt;
                let message = if let Some(signal) = status.signal() {
                    format!("Shell terminated by signal {signal}; refreshing Library")
                } else if status.success() {
                    "Terminal closed; refreshing Library".into()
                } else {
                    format!(
                        "Shell exited with status {}; refreshing Library",
                        status.code().unwrap_or(1)
                    )
                };
                self.close_terminal(message);
            }
            Err(error) => {
                self.close_terminal(format!("Terminal failed: {error}; refreshing Library"))
            }
            Ok(None) => {}
        }
    }

    fn close_terminal(&mut self, message: String) {
        self.terminal.take();
        self.terminal_refresh_pending = true;
        self.toast(message, Level::Info);
        self.finish_terminal_refresh();
    }

    fn finish_terminal_refresh(&mut self) {
        if !self.terminal_refresh_pending
            || self.tasks_running > 0
            || self.batch_running
            || self.single_write_running
            || !self.pending_writes.is_empty()
        {
            return;
        }
        self.terminal_refresh_pending = false;
        self.latest_scan_task = None;
        self.root_stamp = None;
        self.ws.reads.clear();
        self.sync.external_changed();
        self.rescan();
    }

    pub fn terminal_cursor_hidden(&self) -> bool {
        self.terminal
            .as_ref()
            .is_some_and(|terminal| !terminal.cursor_visible())
    }

    pub fn rescan(&mut self) {
        // Configuration and discovered local agents belong to the same coherent
        // inventory as the replacement snapshot, so load all three in the worker.
        self.spawn(Task::Scan);
    }

    fn needs_content_verification(&self) -> bool {
        !self.verification_attempted
            && self.snap.skills.iter().any(|record| {
                matches!(record.status, skills::reconcile::SkillStatus::Unchecked)
                    || (matches!(record.status, skills::reconcile::SkillStatus::Missing)
                        && record.baseline_hash.is_some())
            })
    }

    fn verify_content(&mut self, explicit: bool) {
        if explicit {
            self.ws.reads.clear();
        }
        if let Some(verification) = self.verification_task {
            if self.latest_scan_task != Some(verification) {
                self.verification_queued = true;
                self.verification_queued_explicit |= explicit || self.verification_explicit;
            }
            return;
        }
        if self.latest_scan_task.is_some() {
            self.verification_queued = true;
            self.verification_queued_explicit |= explicit;
            return;
        }
        if !explicit && !self.needs_content_verification() {
            return;
        }
        self.verification_explicit = explicit;
        self.spawn(Task::Verify);
    }

    fn queued_verification_action(&mut self) -> Vec<Action> {
        if !self.verification_queued
            || self.latest_scan_task.is_some()
            || self.verification_task.is_some()
        {
            return Vec::new();
        }
        let explicit = self.verification_queued_explicit;
        self.verification_queued = false;
        self.verification_queued_explicit = false;
        if explicit || (self.tab == Tab::Health && self.needs_content_verification()) {
            vec![Action::VerifyContent { explicit }]
        } else {
            Vec::new()
        }
    }

    fn library_changed(&mut self) {
        self.sync.library_changed();
        // A running read may have captured the tree before this mutation.
        // Retire it and replace it without joining either worker.
        self.refresh_sync_status(false, ProbeReason::Mutation);
        self.rescan();
    }

    fn mutation_finished(&mut self, scope: MutationScope) {
        match scope {
            MutationScope::Library => self.library_changed(),
            MutationScope::Deployment => self.rescan(),
        }
    }

    // ---- drawing ----------------------------------------------------------

    pub fn draw(&mut self, f: &mut Frame) {
        if self.modal.is_some() || self.quit_prompt.is_some() {
            self.context_menu = None;
            self.command_palette = None;
        }
        let area = f.area();
        // The final row belongs to the footer even when the whole terminal
        // has only one row; the header yields before the active controls do.
        let footer_height = u16::from(area.height > 0);
        let header_height = u16::from(area.height > 1);
        let rows = [
            Rect::new(area.x, area.y, area.width, header_height),
            Rect::new(
                area.x,
                area.y + header_height,
                area.width,
                area.height.saturating_sub(header_height + footer_height),
            ),
            Rect::new(
                area.x,
                area.bottom().saturating_sub(footer_height),
                area.width,
                footer_height,
            ),
        ];
        self.draw_header(f, rows[0]);
        self.body = rows[1];
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        match self.tab {
            Tab::Search => self.search.draw(f, rows[1], &ctx),
            Tab::Tags => self.tags.draw(f, rows[1], &ctx),
            Tab::Presets => self.presets.draw(f, rows[1], &ctx),
            Tab::Agents => self.agents.draw(f, rows[1], &ctx),
            Tab::Health => self.health.draw(f, rows[1], &ctx),
            Tab::Repos => self.repos.draw(f, rows[1], &ctx),
            Tab::Router => self.router.draw(f, rows[1], &ctx),
        }
        if self.focus == AppFocus::Tabs && !self.active_view().overlay_open() {
            dim_inactive(rows[1], f.buffer_mut());
            if let Some((rect, _)) = self.tab_rects.iter().find(|(_, t)| *t == self.tab) {
                f.set_cursor_position((rect.x, rect.y));
            }
        }
        // All popups stop above the fixed app-owned footer row.
        let overlay_area = Rect {
            height: rows[2].y.saturating_sub(area.y),
            ..area
        };
        self.terminal_area = overlay_area;
        if !overlay_area.is_empty() {
            if let Some(m) = self.modal.as_mut() {
                m.draw(f, overlay_area, &ctx);
            }
            if let Some(menu) = self.context_menu.as_mut() {
                menu.draw(f, overlay_area, &self.settings.theme);
            }
            if let Some(palette) = self.command_palette.as_mut() {
                palette.draw(f, overlay_area, &ctx);
            }
            if let Some(terminal) = self.terminal.as_mut() {
                terminal.draw(f, overlay_area, &self.settings.theme);
            }
            // Above everything: a notification should be readable over a dialog.
            self.toasts.draw(f, overlay_area, &self.settings.theme);
            if let Some(prompt) = self.quit_prompt.as_mut() {
                let mut tasks = self.toasts.running_details();
                let scans = self.tasks_running.saturating_sub(tasks.len());
                if scans > 0 {
                    tasks.push(format!("Scan skills: {scans} running"));
                }
                if !self.pending_writes.is_empty() {
                    tasks.push(format!("Queued changes: {}", self.pending_writes.len()));
                }
                prompt.draw(f, overlay_area, &self.settings.theme, tasks);
            }
            if let Some(help) = self.context_help.as_mut() {
                help.draw(f, overlay_area, &self.settings.theme);
            }
        }
        self.draw_footer(f, rows[2]);
    }

    fn draw_header(&mut self, f: &mut Frame, area: Rect) {
        let th = &self.settings.theme;
        self.tab_rects.clear();
        self.sync_button = Rect::default();
        let (button, button_style) = self.sync_button_label(area.width >= 72);
        let button_width = (width(&button) as u16).min(area.width);
        let slot_width = width(&button).max(Self::sync_button_slot_width(area.width >= 72));
        if button_width > 0 {
            self.sync_button = Rect::new(area.right() - button_width, area.y, button_width, 1);
        }
        let left_area = Rect::new(
            area.x,
            area.y,
            area.width.saturating_sub(slot_width as u16),
            area.height,
        );
        if left_area.width < self.settings.layout.narrow_header_width {
            let title = format!(" {} ", self.tab.title());
            self.tab_rects.push((
                Rect::new(
                    area.x,
                    area.y,
                    (width(&title) as u16).min(left_area.width),
                    1,
                ),
                self.tab,
            ));
            f.render_widget(
                Paragraph::new(Span::styled(title, th.selected())),
                left_area,
            );
            f.render_widget(Paragraph::new(button).style(button_style), self.sync_button);
            return;
        }
        let compact = left_area.width < self.settings.layout.compact_header_width;
        let mut spans: Vec<Span> = if compact {
            vec![]
        } else {
            vec![Span::styled(" skills ", th.bold().fg(th.accent))]
        };
        let mut x = area.x + if compact { 0 } else { width(" skills ") as u16 };
        for t in Tab::visible(self.settings.tags_enabled).iter() {
            let label = format!(" {} ", t.title());
            let style = if *t == self.tab {
                th.selected()
            } else {
                th.dim()
            };
            let w = width(&label) as u16;
            self.tab_rects.push((Rect::new(x, area.y, w, 1), *t));
            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));
            x += w + 1;
        }
        let used = (x - area.x) as usize;
        let right = format!(
            "{}{}  ",
            if self.ws.project.is_some() {
                "local: "
            } else {
                ""
            },
            skills::paths::contract_tilde(&self.snap.root)
        );
        let mut spinner_x = left_area.right().checked_sub(3);
        if used + width(&right) < left_area.width as usize {
            let pad = left_area.width as usize - used - width(&right);
            spinner_x = (area.x + used as u16 + pad as u16).checked_sub(2);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(right, th.dim()));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), left_area);
        if self.tasks_running > 0
            && !self.sync.syncing()
            && let Some(x) = spinner_x.filter(|x| *x >= area.x + used as u16)
        {
            f.render_widget(
                Paragraph::new(SPINNER[self.spinner]).style(th.dim()),
                Rect::new(x, area.y, 1, 1),
            );
        }
        f.render_widget(Paragraph::new(button).style(button_style), self.sync_button);
    }

    const SYNC_BUTTON_LABELS: [(&'static str, &'static str); 7] = [
        (SPINNER[0], "Syncing…"),
        (SPINNER[0], "Checking…"),
        ("×", "× Check failed"),
        ("○", "○ Set up backup"),
        ("✓", "✓ Backed up"),
        ("○", "○ Backup ready"),
        ("○", "○ Backup"),
    ];

    fn format_sync_button(compact: &str, text: &str, expanded: bool) -> String {
        if !expanded {
            format!("[{compact}]")
        } else if text.starts_with(compact)
            || (compact == Self::SYNC_BOTH_DIRECTIONS && text.starts_with('↑'))
        {
            format!("[{text}]")
        } else {
            format!("[{compact} {text}]")
        }
    }

    const SYNC_BOTH_DIRECTIONS: &str = "↑↓";

    fn sync_button_slot_width(expanded: bool) -> usize {
        Self::SYNC_BUTTON_LABELS
            .iter()
            .map(|(glyph, text)| width(&Self::format_sync_button(glyph, text, expanded)))
            .chain(std::iter::once(width(&Self::format_sync_button(
                Self::SYNC_BOTH_DIRECTIONS,
                "",
                false,
            ))))
            .max()
            .unwrap()
    }

    fn sync_button_label(&self, expanded: bool) -> (String, Style) {
        let th = &self.settings.theme;
        let [syncing, checking, failed, setup, backed_up, ready, unknown] =
            Self::SYNC_BUTTON_LABELS;
        let (compact, text, style): (String, String, Style) = if self.sync.syncing() {
            (SPINNER[self.spinner].into(), syncing.1.into(), th.accent())
        } else if self.sync.probing() {
            (SPINNER[self.spinner].into(), checking.1.into(), th.dim())
        } else if self.sync.error.is_some() {
            (failed.0.into(), failed.1.into(), th.err())
        } else if let Some(status) = &self.sync.status {
            if status.settings.url.is_none() || status.settings.branch.is_none() {
                (setup.0.into(), setup.1.into(), th.warn())
            } else if !status.changes.is_empty() || status.ahead > 0 || status.behind > 0 {
                let mut counts = Vec::new();
                if !status.changes.is_empty() {
                    counts.push(format!("● {}", status.changes.len()));
                }
                if status.ahead > 0 {
                    counts.push(format!("↑ {}", status.ahead));
                }
                if status.behind > 0 {
                    counts.push(format!("↓ {}", status.behind));
                }
                let compact = if !status.changes.is_empty() {
                    "●"
                } else if status.ahead > 0 && status.behind > 0 {
                    Self::SYNC_BOTH_DIRECTIONS
                } else if status.ahead > 0 {
                    "↑"
                } else {
                    "↓"
                };
                (compact.into(), counts.join(" · "), th.warn())
            } else if status.remote_checked {
                (backed_up.0.into(), backed_up.1.into(), th.ok())
            } else {
                (ready.0.into(), ready.1.into(), th.dim())
            }
        } else {
            (unknown.0.into(), unknown.1.into(), th.dim())
        };
        (
            Self::format_sync_button(&compact, &text, expanded),
            style.add_modifier(Modifier::BOLD),
        )
    }

    fn footer_status(&self) -> String {
        let ctx = Ctx {
            ws: &self.ws,
            snap: &self.snap,
            settings: &self.settings,
        };
        let popup = self.modal.is_some()
            || self.quit_prompt.is_some()
            || self.context_menu.is_some()
            || self.command_palette.is_some()
            || self.active_view().overlay_open();
        let mut status = if popup {
            String::new()
        } else {
            match self.tab {
                Tab::Search => self.search.status(&ctx),
                Tab::Tags => self.tags.status(&ctx),
                Tab::Presets => self.presets.status(&ctx),
                _ => String::new(),
            }
        };
        if !popup && self.tab == Tab::Search {
            let content = if self.verification_task.is_some() {
                Some("Checking content…".to_string())
            } else {
                let unchecked = self
                    .snap
                    .skills
                    .iter()
                    .filter(|record| {
                        matches!(record.status, skills::reconcile::SkillStatus::Unchecked)
                    })
                    .count();
                (unchecked > 0).then(|| format!("{unchecked} unchecked · Health to verify"))
            };
            if let Some(content) = content {
                status = if status.is_empty() {
                    format!(" {content} ")
                } else {
                    format!(" {} · {content} ", status.trim())
                };
            }
        }
        status.trim().to_owned()
    }

    fn footer_message(&self) -> String {
        let help = self.footer_help();
        if help.detail.is_empty() {
            let status = self.footer_status();
            if status.is_empty() {
                "Context help".to_owned()
            } else {
                status
            }
        } else {
            help.detail.into_owned()
        }
    }

    fn compact_global_hints(&self) -> Vec<(&'static str, &'static str)> {
        if !self.global_hints_visible() {
            return vec![];
        }
        [
            self.actions_available().then_some(("a", "actions")),
            Some((":", "commands")),
            Some(("?", "help")),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub fn context_help_open(&self) -> bool {
        self.context_help.is_some()
    }

    fn toggle_context_help(&mut self) {
        if self.context_help.take().is_some() {
            return;
        }
        let help = self.footer_help();
        let mut lines = vec![format!("{} · current focus", self.tab.title())];
        if !help.detail.is_empty() {
            lines.extend(help.detail.lines().map(str::to_owned));
        }
        let status = self.footer_status();
        if !status.is_empty() && status != help.detail {
            lines.extend(status.lines().map(str::to_owned));
        }
        lines.extend([String::new(), "Shortcuts".to_owned()]);
        let mut keys = if self.batch_running && self.batch_modal_owned || self.quit_prompt.is_some()
        {
            help.keys.to_vec()
        } else if let Some(modal) = &self.modal {
            modal.help_keys()
        } else if self.command_palette.is_some() {
            let mut keys = help.keys.to_vec();
            keys.extend_from_slice(super::footer::INPUT_KEYS);
            keys.push(("PgUp/PgDn", "page commands"));
            keys
        } else if self.context_menu.is_some()
            || self.focus == AppFocus::Tabs && !self.active_view().overlay_open()
        {
            help.keys.to_vec()
        } else {
            let mut keys = help.keys.to_vec();
            if self.text_input_focused() && !self.active_view().overlay_open() {
                keys.extend_from_slice(super::footer::INPUT_KEYS);
            }
            keys
        };
        keys.retain(|(key, _)| self.settings.tags_enabled || *key != "t");
        keys.extend(self.compact_global_hints());
        // These app-level bindings are available even while a page text field
        // owns input, but page overlays and modal owners intercept them.
        if self.quit_prompt.is_none() {
            keys.push(("Ctrl-C", "quit"));
        }
        if self.modal.is_none()
            && self.quit_prompt.is_none()
            && self.context_menu.is_none()
            && self.command_palette.is_none()
            && !self.active_view().overlay_open()
        {
            keys.extend([
                ("Ctrl-R", "verify content in Health; rescan on other tabs"),
                ("Ctrl-G", "general keyboard help"),
                ("Ctrl-O", "toggle tag visibility"),
                ("Ctrl-Z", "undo"),
                ("Ctrl-Y", "redo"),
                ("Tab/Shift+Tab", "next / previous tab"),
            ]);
            if !self.text_input_focused() {
                keys.push(("1–6", "select a visible tab"));
                if self.focus == AppFocus::Page {
                    keys.push(("R", "repositories"));
                }
            }
            if self.tab == Tab::Search {
                keys.push(("F2", "Library view options"));
            } else if self.tab == Tab::Agents {
                keys.push(("F2", "Agents view options"));
            }
        }
        keys.push(("F1", "toggle this contextual help"));
        let mut seen = BTreeSet::new();
        lines.extend(
            keys.into_iter()
                .filter(|hint| seen.insert(*hint))
                .map(|(key, desc)| format!("{key}  {desc}")),
        );
        if let Some(menu) = &self.context_menu {
            lines.push(String::new());
            lines.push(menu.request.title.clone());
            lines.push(menu.request.detail.clone());
            let keys = menu.request.item_keys();
            let key_column = keys
                .iter()
                .flatten()
                .map(|key| width(&key.to_string()))
                .max()
                .map_or(0, |width| width + 2);
            for (item, key) in menu.request.items.iter().zip(keys) {
                let key = key.map_or_else(String::new, |key| key.to_string());
                let gap = " ".repeat(key_column - width(&key));
                lines.push(format!(
                    "{key}{gap}{}{}",
                    item.label,
                    item.disabled
                        .as_ref()
                        .map(|reason| format!(" · unavailable: {reason}"))
                        .unwrap_or_default()
                ));
            }
        }
        self.context_help = Some(super::footer::ContextHelp::new(lines));
    }

    fn draw_footer(&mut self, f: &mut Frame, area: Rect) {
        self.footer_message_rect = Rect::default();
        if let Some(terminal) = &self.terminal {
            let hints = if terminal.close_prompt {
                [("y", "close"), ("n/Esc", "keep"), ("^\\", "send literal")]
            } else {
                [
                    ("exit/^D", "close"),
                    ("^\\", "close…"),
                    ("⇧PgUp/PgDn", "scroll"),
                ]
            };
            let th = &self.settings.theme;
            let mut spans = Vec::new();
            for (key, label) in hints {
                spans.push(Span::styled(key, th.key_hint()));
                spans.push(Span::styled(
                    format!(" {label}  "),
                    Style::default().fg(th.placeholder),
                ));
            }
            f.render_widget(
                Paragraph::new(Line::from(spans)).style(Style::reset()),
                area,
            );
            return;
        }
        if area.is_empty() {
            return;
        }
        let th = &self.settings.theme;
        let help = self.footer_help();
        let budget = area.width as usize;
        // Keep Escape at the very smallest widths. At six columns it can share
        // the row with the universal F1; larger rows gain its descriptive label.
        let f1 = if budget >= 90 {
            Some(("F1", "help"))
        } else if budget >= 6 {
            Some(("F1", ""))
        } else {
            None
        };
        let f1_width = f1.map_or(0, |hint| super::footer::hint_width(hint) + 1);
        let message_budget = if budget >= 90 {
            (budget / 4).min(48)
        } else if budget >= 60 {
            18
        } else if budget >= 30 {
            6
        } else {
            0
        };
        let globals = self.compact_global_hints();
        let hints = super::footer::fit_hints(
            help.keys,
            &globals,
            self.settings.tags_enabled,
            budget.saturating_sub(message_budget + f1_width),
        );
        let hint_width = hints
            .iter()
            .copied()
            .map(super::footer::hint_width)
            .sum::<usize>();
        let keys_width = hint_width + f1_width;
        let message_width = budget.saturating_sub(keys_width);
        let message = self.footer_message().replace('\n', " · ");
        let mut spans = Vec::new();
        if message_width >= 4 {
            let text = fit(&message, message_width.saturating_sub(1));
            let padding = message_width.saturating_sub(width(&text));
            spans.push(Span::styled(
                format!("{text}{}", " ".repeat(padding)),
                Style::default().fg(th.placeholder),
            ));
            self.footer_message_rect = Rect::new(area.x, area.y, message_width as u16, 1);
        } else {
            spans.push(Span::raw(" ".repeat(message_width)));
        }
        for (key, desc) in hints {
            spans.push(Span::styled(key, th.key_hint()));
            if !desc.is_empty() {
                spans.push(Span::styled(
                    format!(" {desc}  "),
                    Style::default().fg(th.placeholder),
                ));
            }
        }
        if let Some((key, desc)) = f1 {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(key, th.key_hint()));
            if !desc.is_empty() {
                spans.push(Span::styled(
                    format!(" {desc}  "),
                    Style::default().fg(th.placeholder),
                ));
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::reset()),
            area,
        );
    }

    /// Choose one input owner for both shortcut keys and contextual help.
    /// Overlay precedence is shared, so a background control cannot leak help.
    fn footer_help(&self) -> super::footer::Help<'_> {
        use super::footer::Help;
        if self.context_help.is_some() {
            return Help::new(super::footer::CONTEXT_KEYS)
                .detail("Read current-focus help; close to return to the previous control");
        }
        if let Some(prompt) = &self.quit_prompt {
            return Help::new(&[("←→", "buttons"), ("Enter", "confirm"), ("Esc/q", "cancel")])
                .detail(if prompt.force_exit_selected {
                    "Exit now and abandon running work"
                } else {
                    "Keep the application and background work running"
                });
        }
        if self.batch_running && self.batch_modal_owned {
            return Help::new(&[("…", "saving changes")]);
        }
        if let Some(m) = &self.modal {
            return m.footer_help();
        }
        if let Some(palette) = &self.command_palette {
            return palette.footer_help();
        }
        if let Some(menu) = &self.context_menu {
            return menu.footer_help();
        }
        if self.focus == AppFocus::Tabs && !self.active_view().overlay_open() {
            return Help::new(&[
                ("←→/Tab", "tabs"),
                ("Enter/↓", "enter"),
                (":", "commands"),
                ("Esc/q", "quit"),
            ]);
        }
        self.active_view().footer_help()
    }

    #[cfg(test)]
    fn footer_hints(&self) -> Hints {
        self.footer_help().keys
    }
}

/// Key hint pairs shown in the footer.
pub use super::footer::Hints;

/// Fit the root into its header allocation while keeping the directory tail.
pub(crate) fn middle_ellipsis(text: &str, max: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let prefix_budget = (max - 1) / 2;
    let mut prefix = String::new();
    for glyph in text.graphemes(true) {
        if width(&prefix) + width(glyph) > prefix_budget {
            break;
        }
        prefix.push_str(glyph);
    }
    let suffix_budget = max - 1 - width(&prefix);
    let mut suffix = Vec::new();
    let mut used = 0;
    for glyph in text.graphemes(true).rev() {
        if used + width(glyph) > suffix_budget {
            break;
        }
        used += width(glyph);
        suffix.push(glyph);
    }
    format!("{prefix}…{}", suffix.into_iter().rev().collect::<String>())
}

#[cfg(test)]
const BACKGROUND_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

#[cfg(test)]
fn wait_for_msg_before(
    rx: &std::sync::mpsc::Receiver<Msg>,
    deadline: std::time::Instant,
    waiting_for: &str,
) -> Msg {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    rx.recv_timeout(remaining)
        .unwrap_or_else(|error| panic!("timed out waiting for {waiting_for}: {error}"))
}

#[cfg(test)]
fn wait_for_msg(rx: &std::sync::mpsc::Receiver<Msg>, waiting_for: &str) -> Msg {
    wait_for_msg_before(rx, std::time::Instant::now() + BACKGROUND_WAIT, waiting_for)
}

#[cfg(test)]
fn wait_for_msg_matching(
    rx: &std::sync::mpsc::Receiver<Msg>,
    waiting_for: &str,
    matches: impl Fn(&Msg) -> bool,
) -> Msg {
    let deadline = std::time::Instant::now() + BACKGROUND_WAIT;
    loop {
        let message = wait_for_msg_before(rx, deadline, waiting_for);
        if matches(&message) {
            return message;
        }
    }
}

#[cfg(test)]
mod lazy_repositories_tests {
    use super::*;

    fn app() -> (skills::ops::DownloadDir, App) {
        let root = skills::ops::DownloadDir::new("lazy-repositories").unwrap();
        let mut workspace = Workspace::open_local(root.path(), true).unwrap();
        workspace.config = Config {
            agents: vec![],
            ..Default::default()
        };
        workspace.config.save(&workspace.root).unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let app = App::new_with_launch_directory(workspace, tx, Some(root.path())).unwrap();
        (root, app)
    }

    fn write_repo_skill(root: &std::path::Path, name: &str) {
        let directory = root.join("repos/demo").join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name}\n---\nBody"),
        )
        .unwrap();
    }

    fn take_snapshot(app: &mut App) {
        app.snap = app.ws.scan().unwrap();
        app.on_snapshot();
    }

    fn panel_keys(app: &App) -> Vec<String> {
        app.repos.panel_keys(&Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        })
    }

    #[test]
    fn hidden_repositories_skip_the_panel_and_first_open_uses_latest_snapshot() {
        let (_root, mut app) = app();
        assert_eq!(app.tab, Tab::Search);
        assert!(app.repos_dirty);
        assert!(!app.repos.panel_initialized());

        write_repo_skill(&app.ws.root, "old");
        take_snapshot(&mut app);
        assert!(!app.repos.panel_initialized());

        std::fs::remove_dir_all(app.ws.root.join("repos/demo/old")).unwrap();
        write_repo_skill(&app.ws.root, "latest");
        take_snapshot(&mut app);
        assert!(app.repos_dirty);
        assert!(!app.repos.panel_initialized());

        app.apply(Action::SwitchTab(Tab::Repos));
        assert!(!app.repos_dirty);
        assert!(app.repos.panel_initialized());
        assert_eq!(panel_keys(&app), ["repos/demo/latest"]);

        assert_eq!(app.focus, AppFocus::Tabs);
        app.enter_page();
        assert_eq!(app.focus, AppFocus::Page);
        assert!(app.on_key(KeyCode::Enter.into()).is_empty());
        assert!(app.on_key(KeyCode::Char('a').into()).is_empty());
        assert!(matches!(
            app.context_menu.as_ref().map(|menu| &menu.request.target),
            Some(crate::tui::components::context_menu::Target::Skill(key))
                if key == "repos/demo/latest"
        ));

        // Re-selecting the active tab is a no-op for the view. Its member
        // focus remains usable after the app returns focus to the tab strip.
        app.apply(Action::SwitchTab(Tab::Repos));
        assert_eq!(app.focus, AppFocus::Tabs);
        assert!(app.context_menu.is_none());
        app.focus = AppFocus::Page;
        assert!(app.on_key(KeyCode::Char('a').into()).is_empty());
        assert!(matches!(
            app.context_menu.as_ref().map(|menu| &menu.request.target),
            Some(crate::tui::components::context_menu::Target::Skill(key))
                if key == "repos/demo/latest"
        ));
    }

    #[test]
    fn hidden_snapshots_invalidate_inventory_and_visible_snapshots_refresh_panel() {
        let (_root, mut app) = app();
        write_repo_skill(&app.ws.root, "first");
        take_snapshot(&mut app);
        app.apply(Action::SwitchTab(Tab::Repos));
        assert_eq!(panel_keys(&app), ["repos/demo/first"]);

        app.repos.refreshing("demo");
        app.apply(Action::SwitchTab(Tab::Search));
        std::fs::remove_dir_all(app.ws.root.join("repos/demo/first")).unwrap();
        write_repo_skill(&app.ws.root, "hidden-latest");
        take_snapshot(&mut app);
        assert!(app.repos_dirty);
        assert!(!app.repos.inventory_result(
            "demo",
            &Ok(skills::repository::RepositoryInventory { entries: vec![] })
        ));

        app.apply(Action::SwitchTab(Tab::Repos));
        assert_eq!(panel_keys(&app), ["repos/demo/hidden-latest"]);

        std::fs::remove_dir_all(app.ws.root.join("repos/demo/hidden-latest")).unwrap();
        write_repo_skill(&app.ws.root, "visible-latest");
        take_snapshot(&mut app);
        assert_eq!(app.tab, Tab::Repos);
        assert!(!app.repos_dirty);
        assert_eq!(panel_keys(&app), ["repos/demo/visible-latest"]);
    }
}

#[cfg(test)]
mod matrix_key_tests {
    use super::*;

    fn app() -> (skills::ops::DownloadDir, App) {
        let temp = skills::ops::DownloadDir::new("write-modal-queue").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(temp.path())
        .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let app = App::new(Workspace::open(temp.path()).unwrap(), tx).unwrap();
        (temp, app)
    }

    #[test]
    fn config_reload_refreshes_search_before_scan_and_keeps_valid_rules_on_scan_failure() {
        let tmp = skills::ops::DownloadDir::new("settings-reload").unwrap();
        std::fs::create_dir(tmp.path().join("printer")).unwrap();
        std::fs::write(
            tmp.path().join("printer/SKILL.md"),
            "---\nname: printer\ndescription: Print documents\n---\n",
        )
        .unwrap();
        let mut config = Config {
            agents: vec![],
            ..Default::default()
        };
        config.save(tmp.path()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new_with_launch_directory(
            Workspace::open(tmp.path()).unwrap(),
            tx,
            Some(tmp.path()),
        )
        .unwrap();
        app.apply(Action::Search {
            query: "prnter".into(),
            focus_list: true,
        });
        let selected = |app: &App| {
            app.search.panel_keys(&Ctx {
                ws: &app.ws,
                snap: &app.snap,
                settings: &app.settings,
            })
        };
        assert_eq!(selected(&app), vec!["printer"]);

        config.search.fuzzy = false;
        config.save(tmp.path()).unwrap();
        app.rescan();
        app.benchmark_drain(&rx);
        assert!(!app.settings.search.fuzzy);
        assert_eq!(app.search.query(), "prnter");
        assert!(
            selected(&app).is_empty(),
            "cached search rules must refresh immediately"
        );

        // Exercise the failed-scan path while retaining the known inventory.
        app.ws.inventory_products = Some(BTreeSet::from(["known-product".into()]));
        app.ws.inventory_configured_agents = Some(BTreeSet::from(["known-agent".into()]));
        app.latest_scan_task = Some(999);
        app.handle(Msg::Task(
            999,
            Box::new(TaskOutput::Scan(super::super::event::ScanOutcome {
                snapshot: Err(anyhow::anyhow!("scan unavailable")),
                stamp: None,
                config: app.ws.config.clone(),
                inventory_products: Some(BTreeSet::from(["failed-product".into()])),
                inventory_configured_agents: Some(BTreeSet::from(["failed-agent".into()])),
                warnings: vec![],
            })),
        ));
        assert!(app.snap.get("printer").is_some());
        assert!(selected(&app).is_empty());
        assert!(!app.settings.search.fuzzy);
        assert_eq!(
            app.ws.inventory_products,
            Some(BTreeSet::from(["known-product".into()]))
        );
        assert_eq!(
            app.ws.inventory_configured_agents,
            Some(BTreeSet::from(["known-agent".into()]))
        );

        std::fs::write(Config::path(tmp.path()), "[invalid").unwrap();
        app.rescan();
        assert!(
            !app.settings.search.fuzzy,
            "invalid edits keep the last valid settings"
        );
        assert_eq!(app.search.query(), "prnter");
        assert!(selected(&app).is_empty());
        app.benchmark_drain(&rx);
        assert!(selected(&app).is_empty());
    }

    #[test]
    fn superseded_scan_result_cannot_replace_the_latest_snapshot() {
        let tmp = skills::ops::DownloadDir::new("scan-generation").unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();
        let old = app.snap.clone();
        std::fs::create_dir(tmp.path().join("latest")).unwrap();
        std::fs::write(
            tmp.path().join("latest/SKILL.md"),
            "---\nname: latest\n---\nBody",
        )
        .unwrap();
        let latest = app.ws.scan().unwrap();
        app.ws.inventory_project = Some(tmp.path().join("launch-project"));
        app.latest_scan_task = Some(2);

        app.on_task(
            2,
            TaskOutput::Scan(super::super::event::ScanOutcome {
                snapshot: Ok(latest),
                stamp: None,
                config: app.ws.config.clone(),
                inventory_products: Some(BTreeSet::from(["latest-product".into()])),
                inventory_configured_agents: Some(BTreeSet::from(["latest-agent".into()])),
                warnings: vec![],
            }),
        );
        assert!(app.snap.get("latest").is_some());
        assert_eq!(
            app.ws.inventory_products,
            Some(BTreeSet::from(["latest-product".into()]))
        );
        assert_eq!(
            app.ws.inventory_configured_agents,
            Some(BTreeSet::from(["latest-agent".into()]))
        );
        assert_eq!(
            app.ws.inventory_project.as_deref(),
            Some(tmp.path().join("launch-project").as_path())
        );
        app.on_task(
            1,
            TaskOutput::Scan(super::super::event::ScanOutcome {
                snapshot: Ok(old),
                stamp: None,
                config: app.ws.config.clone(),
                inventory_products: Some(BTreeSet::from(["stale-product".into()])),
                inventory_configured_agents: Some(BTreeSet::from(["stale-agent".into()])),
                warnings: vec![],
            }),
        );
        assert!(
            app.snap.get("latest").is_some(),
            "an older scan must not overwrite the accepted latest result"
        );
        assert_eq!(
            app.ws.inventory_configured_agents,
            Some(BTreeSet::from(["latest-agent".into()])),
            "an older scan must not overwrite the accepted agent inventory"
        );
        assert_eq!(
            app.ws.inventory_products,
            Some(BTreeSet::from(["latest-product".into()])),
            "an older scan must not overwrite the accepted product inventory"
        );
    }

    #[test]
    fn malformed_config_keeps_previous_explicit_agent_inventory() {
        let tmp = skills::ops::DownloadDir::new("scan-invalid-agent-config").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();
        app.ws.config.agents = vec![
            skills::config::AgentConfig {
                key: "explicit".into(),
                name: "Explicit".into(),
                skills_dir: tmp.path().join("explicit").display().to_string(),
            },
            skills::config::AgentConfig {
                key: "transient".into(),
                name: "Transient".into(),
                skills_dir: tmp.path().join("transient").display().to_string(),
            },
        ];
        app.ws.inventory_configured_agents = Some(BTreeSet::from(["explicit".into()]));
        std::fs::write(Config::path(tmp.path()), "[invalid").unwrap();

        app.rescan();
        app.benchmark_drain(&rx);

        assert_eq!(
            app.ws.inventory_configured_agents,
            Some(BTreeSet::from(["explicit".into()]))
        );
        assert!(skills::ops::targets::visible_agents(&app.ws).any(|agent| agent.key == "explicit"));
        assert!(
            skills::ops::targets::visible_agents(&app.ws).all(|agent| agent.key != "transient")
        );
    }

    #[test]
    fn member_picker_apply_saves_once_and_returns_to_results() {
        let tmp = skills::ops::DownloadDir::new("member-picker-finish").unwrap();
        std::fs::create_dir(tmp.path().join("alpha")).unwrap();
        std::fs::write(
            tmp.path().join("alpha/SKILL.md"),
            "---\nname: alpha\n---\nBody",
        )
        .unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let ws = Workspace::open(tmp.path()).unwrap();
        skills::history::preset_create(&ws, "example").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        let mut picker = SearchView::preset_members("example", &ctx);
        picker.focus_list();
        picker.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &ctx);
        app.modal = Some(Modal::PresetSkills(Box::new(picker)));
        // Force a real filesystem error after the selection has been staged.
        let path = app.ws.presets.path("example");
        let original = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        while app.batch_running || app.tasks_running > 0 {
            app.handle(wait_for_msg(&rx, "preset member update"));
        }
        assert!(matches!(
            app.modal,
            Some(Modal::Message {
                return_to: Some(_),
                ..
            })
        ));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(matches!(app.modal, Some(Modal::PresetSkills(_))));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, &original).unwrap();
        // Retry without selecting again: the original staged selection survives.
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(app.batch_running);
        let task = app.next_task_id;
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert_eq!(
            app.next_task_id, task,
            "repeated apply must not submit twice"
        );
        while app.batch_running || app.tasks_running > 0 {
            app.handle(wait_for_msg(&rx, "preset member update"));
        }
        assert!(app.modal.is_none(), "successful apply finishes editing");
        assert_eq!(
            app.ws.presets.load("example").unwrap().unwrap().skills,
            ["alpha"]
        );
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            !text.contains("Ctrl+Z undo"),
            "completion toasts must not duplicate footer shortcuts"
        );
    }

    #[test]
    fn confirmation_ignores_modified_keys_and_help_pages_without_closing() {
        let tmp = skills::ops::DownloadDir::new("modal-key-audit").unwrap();
        let ws = Workspace::open(tmp.path()).unwrap();
        let snap = ws.scan().unwrap();
        let theme = Theme::default();
        let ctx = Ctx {
            ws: &ws,
            snap: &snap,
            settings: &{
                let mut settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
                settings.theme = theme;
                settings
            },
        };
        for mut modal in [
            Modal::confirm(
                "test".into(),
                vec![skills::ops::deploy::Action::Link {
                    agent: "test".into(),
                    skill: "sample".into(),
                    path: "agent/sample".into(),
                    target: "library/sample".into(),
                }],
            ),
            Modal::confirm_write("test".into(), vec![], Box::new(|_| Ok("saved".into()))),
        ] {
            for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
                for code in [KeyCode::Char('y'), KeyCode::Char('n'), KeyCode::Enter] {
                    assert!(
                        modal
                            .handle_key(KeyEvent::new(code, modifiers), &ctx)
                            .is_empty()
                    );
                }
            }
            if matches!(modal, Modal::ConfirmWrite { .. }) {
                assert!(
                    !modal
                        .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &ctx)
                        .is_empty()
                );
            }
        }
        let mut help = Modal::help();
        assert!(
            help.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), &ctx)
                .is_empty()
        );
        assert!(matches!(help, Modal::Help { scroll: 10, .. }));
        assert!(
            help.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), &ctx)
                .is_empty()
        );
        assert!(matches!(help, Modal::Help { scroll: 0, .. }));
    }

    #[test]
    fn tag_completion_reaches_modal_and_keeps_close_hint_in_small_windows() {
        let tmp = skills::ops::DownloadDir::new("tag-key-route").unwrap();
        std::fs::create_dir(tmp.path().join("alpha")).unwrap();
        std::fs::write(
            tmp.path().join("alpha/SKILL.md"),
            "---\nname: alpha\n---\nBody",
        )
        .unwrap();
        let mut ws = Workspace::open(tmp.path()).unwrap();
        skills::ops::edit::tag_add(&ws, "alpha", &["meta-skill".into()]).unwrap();
        ws.config = ws.load_config().unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::batch_tags(vec!["alpha".into()], &ctx));
        for c in "met".chars() {
            assert!(
                app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                    .is_empty()
            );
        }
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                .is_empty()
        );
        for width in [40, 80] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buffer = terminal.backend().buffer();
            let text: String = buffer.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("› meta-skill"));
            assert!(text.contains("Tags · alpha"));
            let footer: String = (0..width).map(|x| buffer[(x, 23)].symbol()).collect();
            assert!(footer.contains("Enter remove"));
            assert!(footer.contains("Esc done"));
            assert!(!footer.contains("add / create"));
        }
    }

    #[test]
    fn header_paths_keep_the_tail_with_unicode_safe_middle_ellipsis() {
        let path = "/temporary/long-parent-directory/project/skills";
        let shortened = middle_ellipsis(path, 16);
        assert!(shortened.starts_with("/tempor"));
        assert!(shortened.ends_with("/skills"));
        assert!(shortened.contains('…'));
        for max in 0..50 {
            assert!(width(&middle_ellipsis("/文件系统/打印机/skills", max)) <= max);
        }
        assert_eq!(middle_ellipsis("/skills", 30), "/skills");
    }

    #[test]
    fn external_note_success_keeps_its_original_toast() {
        let tmp = skills::ops::DownloadDir::new("editor-note-toast").unwrap();
        std::fs::create_dir(tmp.path().join("printer")).unwrap();
        std::fs::write(
            tmp.path().join("printer/SKILL.md"),
            "---\nname: printer\n---\nBody",
        )
        .unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let ws = Workspace::open(tmp.path()).unwrap();
        ws.meta
            .save(
                "printer",
                &skills::meta::SkillMeta {
                    source: Some(skills::meta::Source::Git {
                        url: "https://example.com/printer.git".into(),
                        subpath: None,
                        branch: None,
                        revision: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        app.finish_external(Ok(("printer".into(), Some("saved note".into()))));
        while app.batch_running {
            app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(200, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            rendered.contains("note saved on printer"),
            "rendered: {rendered}"
        );
        assert!(!rendered.contains("Ctrl+Z undo"));
    }

    #[test]
    fn unchanged_editor_buffer_does_not_create_metadata_or_start_a_scan() {
        let root =
            std::env::temp_dir().join(format!("skills-editor-unchanged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("printer")).unwrap();
        std::fs::write(
            root.join("printer/SKILL.md"),
            "---\nname: printer\ndescription: Print documents\n---\n",
        )
        .unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        let running = app.tasks_running;
        app.finish_external(Ok(("printer".into(), None)));
        assert!(app.ws.meta.load("printer").unwrap().is_none());
        assert_eq!(app.tasks_running, running);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("note unchanged on printer"));
        assert!(!rendered.contains("note saved"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_poll_updates_library_search_after_edits_replacement_and_recovery() {
        let temp = skills::ops::DownloadDir::new("cached-poll-search").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(temp.path())
        .unwrap();
        let dir = temp.path().join("sample");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, "---\nname: sample\n---\nfirstneedle").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new_with_launch_directory(
            Workspace::open(temp.path()).unwrap(),
            tx,
            Some(temp.path()),
        )
        .unwrap();
        let search = |app: &mut App, query: &str| {
            app.apply(Action::Search {
                query: query.into(),
                focus_list: true,
            });
            app.search.panel_keys(&Ctx {
                ws: &app.ws,
                snap: &app.snap,
                settings: &app.settings,
            })
        };
        assert_eq!(search(&mut app, "firstneedle"), ["sample"]);
        let poll = |app: &mut App| {
            app.last_root_poll = std::time::Instant::now() - std::time::Duration::from_secs(3);
            app.handle(Msg::Tick);
            while app.tasks_running > 0 {
                app.handle(wait_for_msg(&rx, "cached poll"));
            }
        };
        // Two rapid edits before polling must expose the latest content.
        std::fs::write(&path, "---\nname: sample\n---\nintermediate").unwrap();
        std::fs::write(&path, "---\nname: sample\n---\nsecondneedle").unwrap();
        poll(&mut app);
        assert!(search(&mut app, "firstneedle").is_empty());
        assert_eq!(search(&mut app, "secondneedle"), ["sample"]);
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, "---\nname: sample\n---\nthirdneedle").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        poll(&mut app);
        assert!(search(&mut app, "secondneedle").is_empty());
        assert_eq!(search(&mut app, "thirdneedle"), ["sample"]);
        std::fs::write(&path, "---\nname: [\n---\n").unwrap();
        poll(&mut app);
        assert!(matches!(
            app.snap.get("sample").unwrap().status,
            skills::reconcile::SkillStatus::Invalid { .. }
        ));
        assert!(search(&mut app, "thirdneedle").is_empty());
        std::fs::write(&path, "---\nname: sample\n---\nfourthneedle").unwrap();
        // Explicit Ctrl+R goes through Rescan, discarding warmed reads too.
        app.apply(Action::Rescan);
        app.benchmark_drain(&rx);
        assert_eq!(search(&mut app, "fourthneedle"), ["sample"]);
        // Dictionary-only changes must travel through the same polling and
        // page refresh path even when no indexed document text changes.
        let dictionary = skills::paths::meta_dir(&app.ws.root).join(skills::dict::USER_FILE);
        std::fs::write(&dictionary, "fourthneedle\t映射词\n").unwrap();
        poll(&mut app);
        assert_eq!(search(&mut app, "映射词"), ["sample"]);
        std::fs::remove_file(&dictionary).unwrap();
        poll(&mut app);
        assert!(search(&mut app, "映射词").is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
        poll(&mut app);
        assert!(app.snap.get("sample").is_none());
        assert!(search(&mut app, "fourthneedle").is_empty());
    }

    #[test]
    fn background_poll_refreshes_external_moves_and_deletions_and_waits_for_dialogs() {
        let tmp = skills::ops::DownloadDir::new("tui-external-refresh").unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("old")).unwrap();
        std::fs::write(root.join("old/SKILL.md"), "---\nname: old\n---\nBody").unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(root)
        .unwrap();
        let ws = Workspace::open(root).unwrap();
        skills::ops::edit::tag_add(&ws, "old", &["keep".into()]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        std::fs::rename(root.join("old"), root.join("new")).unwrap();
        app.last_root_poll = std::time::Instant::now() - std::time::Duration::from_secs(3);
        app.modal = Some(Modal::help());
        app.handle(Msg::Tick);
        assert_eq!(app.tasks_running, 0);
        app.modal = None;
        app.handle(Msg::Tick);
        assert_eq!(app.tasks_running, 1);
        while app.tasks_running > 0 {
            app.handle(wait_for_msg(&rx, "background scan"));
        }
        assert!(app.snap.get("new").is_some());
        assert!(matches!(
            app.snap.get("old").unwrap().status,
            skills::reconcile::SkillStatus::Missing
        ));
        std::fs::remove_dir_all(root.join("new")).unwrap();
        app.last_root_poll = std::time::Instant::now() - std::time::Duration::from_secs(3);
        app.handle(Msg::Tick);
        while app.tasks_running > 0 {
            app.handle(wait_for_msg(&rx, "background scan"));
        }
        assert!(app.snap.get("new").is_none());
        assert_eq!(
            app.snap.get("old").unwrap().status,
            skills::reconcile::SkillStatus::Missing
        );
        assert_eq!(
            skills::config::Config::load(&app.ws.root)
                .unwrap()
                .skill_tags("old"),
            vec!["keep"]
        );
        app.last_root_poll = std::time::Instant::now() - std::time::Duration::from_secs(3);
        app.handle(Msg::Tick);
        let id = app.next_task_id;
        app.handle(wait_for_msg(&rx, "background scan"));
        assert_eq!(
            app.next_task_id, id,
            "unchanged roots must not launch a scan"
        );
    }

    #[test]
    fn single_write_completion_preserves_scope_history_conflicts_and_errors() {
        let tmp = skills::ops::DownloadDir::new("single-write-contract").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();

        app.apply(Action::deployment(Action::Write(Box::new(|_| {
            Ok("deployed".into())
        }))));
        while app.batch_running {
            app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
        assert!(
            !app.sync.pending(),
            "Deployment writes must not schedule sync"
        );

        app.apply(Action::WriteMeta(Box::new(|_| {
            Ok((
                "saved".into(),
                Some(history::Intent::OneWay {
                    what: "first".into(),
                }),
            ))
        })));
        while app.batch_running {
            app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
        assert_eq!(app.history.last().unwrap().intent.describe(), "first");
        assert!(app.sync.pending(), "Library writes must schedule sync");

        let pending = skills::ops::name_choices::Pending::for_actions(
            &app.ws,
            &app.snap,
            &[deploy::Action::Link {
                skill: "missing".into(),
                agent: "agent".into(),
                path: tmp.path().join("agent/missing"),
                target: tmp.path().join("missing"),
            }],
        );
        if let Ok(Some(pending)) = pending {
            app.apply(Action::WriteMeta(Box::new(move |_| {
                Err(anyhow::Error::new(pending))
            })));
            while app.batch_running {
                app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
            }
            assert!(matches!(app.modal, Some(Modal::DeploymentChoices(_))));
            app.modal = None;
        }

        app.apply(Action::SubmitInput(vec![Action::Write(Box::new(|_| {
            anyhow::bail!("kept failure")
        }))]));
        while app.batch_running {
            app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
        assert!(app.modal.is_none());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("kept failure"));
    }

    #[test]
    fn failed_single_write_queues_retry_prompt_behind_open_modal() {
        let (_temp, mut app) = app();
        app.modal = Some(Modal::help());

        app.handle(Msg::Task(
            0,
            Box::new(TaskOutput::Write(super::super::event::WriteOutcome {
                scope: MutationScope::Library,
                result: Err(anyhow::anyhow!("write failed")),
                prompt: Some(Box::new(Modal::new_preset())),
                then: vec![],
                error_prefix: None,
            })),
        ));

        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        assert!(matches!(
            app.pending_task_ui.front(),
            Some(Action::OpenModal(modal)) if matches!(modal.as_ref(), Modal::Input { .. })
        ));
        app.handle(Msg::Key(KeyEvent::from(KeyCode::Esc)));
        assert!(matches!(app.modal, Some(Modal::Input { .. })));
        assert!(app.pending_task_ui.is_empty());
    }

    #[test]
    fn failed_single_write_queues_name_choices_behind_open_modal() {
        let (_temp, mut app) = app();
        app.modal = Some(Modal::help());
        let pending = skills::ops::name_choices::Pending {
            changes: vec![],
            groups: vec![skills::ops::name_choices::Group {
                name: "sample".into(),
                directory: app.ws.root.join("agent"),
                candidates: vec![skills::ops::name_choices::Candidate {
                    key: Some("sample".into()),
                    path: app.ws.root.join("agent/sample"),
                    archive_hash: None,
                }],
            }],
        };

        app.handle(Msg::Task(
            0,
            Box::new(TaskOutput::Write(super::super::event::WriteOutcome {
                scope: MutationScope::Deployment,
                result: Err(anyhow::Error::new(pending)),
                prompt: None,
                then: vec![],
                error_prefix: None,
            })),
        ));

        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        assert!(matches!(
            app.pending_task_ui.front(),
            Some(Action::OpenModal(modal)) if matches!(modal.as_ref(), Modal::DeploymentChoices(_))
        ));
        app.handle(Msg::Key(KeyEvent::from(KeyCode::Esc)));
        assert!(matches!(app.modal, Some(Modal::DeploymentChoices(_))));
        assert!(app.pending_task_ui.is_empty());
    }

    #[test]
    fn single_writes_queue_in_order_and_continue_after_failure() {
        let tmp = skills::ops::DownloadDir::new("queued-writes").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release, wait) = std::sync::mpsc::channel();

        let first_order = order.clone();
        app.apply(Action::WriteMeta(Box::new(move |_| {
            wait.recv().unwrap();
            first_order.lock().unwrap().push("first");
            anyhow::bail!("first failed")
        })));
        let second_order = order.clone();
        app.apply(Action::deployment(Action::WriteMeta(Box::new(move |_| {
            second_order.lock().unwrap().push("second");
            Ok((
                "second saved".into(),
                Some(history::Intent::OneWay {
                    what: "second".into(),
                }),
            ))
        }))));

        assert_eq!(app.pending_writes.len(), 1);
        release.send(()).unwrap();
        app.benchmark_drain(&rx);
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
        assert_eq!(app.history.last().unwrap().intent.describe(), "second");
        assert!(app.pending_writes.is_empty());
        assert!(
            !app.sync.pending(),
            "a failed Library write and successful Deployment write must not schedule sync"
        );
    }

    #[test]
    fn background_write_keeps_navigation_responsive_and_preserves_new_dialog() {
        let tmp = skills::ops::DownloadDir::new("responsive-write").unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        app.apply(Action::BackgroundWrite {
            title: "Slow operation".into(),
            keys: vec![],
            write: Box::new(move |_| {
                wait.recv().unwrap();
                Ok(("done".into(), None))
            }),
        });
        assert!(app.batch_running);
        app.handle(Msg::Key(KeyEvent::from(KeyCode::Tab)));
        assert_eq!(app.tab, Tab::Tags);
        app.apply(Action::Write(Box::new(|_| {
            panic!("overlapping writes must be blocked")
        })));
        app.modal = Some(Modal::help());
        release.send(()).unwrap();
        app.benchmark_drain(&rx);
        assert!(
            app.modal.is_some(),
            "worker completion must not close a newer dialog"
        );
        assert!(!app.batch_running);
    }

    #[test]
    fn quit_button_clicks_follow_clipped_drawn_rectangles() {
        let temp = skills::ops::DownloadDir::new("quit-button-clicks").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(temp.path())
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(temp.path()).unwrap(), tx).unwrap();
        for sync_in_progress in [false, true] {
            for width in [8, 12, 40, 100] {
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
                app.quit = false;
                app.quit_prompt = Some(QuitPrompt {
                    sync_in_progress,
                    ..Default::default()
                });
                terminal.draw(|f| app.draw(f)).unwrap();
                let prompt = app.quit_prompt.as_ref().unwrap();
                let rects = [prompt.force_exit_button, prompt.cancel_button];
                for rect in rects {
                    assert!(rect.is_empty() || rect.intersection(prompt.area) == rect);
                }
                for (i, rect) in rects.into_iter().enumerate() {
                    for column in rect.x..rect.right() {
                        app.quit = false;
                        app.quit_prompt = Some(QuitPrompt {
                            sync_in_progress,
                            ..Default::default()
                        });
                        terminal.draw(|f| app.draw(f)).unwrap();
                        let cell = &terminal.backend().buffer()[(column, rect.y)];
                        assert_eq!(cell.modifier.contains(Modifier::BOLD), i == 1);
                        if i == 1 {
                            assert_eq!(cell.bg, app.settings.theme.selection_bg);
                        } else {
                            assert_eq!(cell.fg, app.settings.theme.err);
                        }
                        app.handle(Msg::Mouse(MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column,
                            row: rect.y,
                            modifiers: KeyModifiers::NONE,
                        }));
                        assert_eq!(app.quit, i == 0);
                        assert!(app.quit_prompt.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn quitting_running_work_requires_explicit_confirmation_and_preserves_input() {
        let root = std::env::temp_dir().join(format!("skills-quit-guard-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        app.tasks_running = 1;
        app.toasts.start(1, "Check upstream: 30 skills".into());
        app.handle(Msg::Progress(
            1,
            "12/30 complete · querying printer…".into(),
        ));
        for tab in Tab::ALL {
            app.switch_tab(tab);
            app.enter_page();
            for _ in 0..8 {
                if app.focus == AppFocus::Tabs {
                    break;
                }
                app.handle(Msg::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                )));
                assert_eq!(app.tab, tab);
                assert!(!app.quit);
                assert!(app.quit_prompt.is_none());
            }
            assert_eq!(app.focus, AppFocus::Tabs);
            app.handle(Msg::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
            assert!(
                app.quit_prompt.is_some(),
                "tab strip uses the running-work quit guard"
            );
            app.handle(Msg::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
            assert!(!app.quit);
        }
        app.modal = Some(Modal::set_source("printer", None));
        app.handle(Msg::Paste("https://example.com/team/tools".into()));
        app.batch_running = true;
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
        assert!(app.quit_prompt.is_some());
        assert!(!app.quit);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("12/30 complete"));
        assert!(rendered.contains("Quit now and abandon running work?"));
        app.handle(Msg::Paste("unexpected paste".into()));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!app.quit);
        assert!(app.quit_prompt.is_none());
        let Some(Modal::Input { input, .. }) = &app.modal else {
            panic!("lost editing dialog")
        };
        assert_eq!(input.value(), "https://example.com/team/tools");
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
        app.tasks_running = 0;
        app.toasts.finish(1);
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("Background work has finished"));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(app.quit);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn root_sync_keeps_navigation_live_and_dismisses_its_exit_prompt_when_done() {
        let temp = skills::ops::DownloadDir::new("sync-exit-prompt").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(temp.path())
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(temp.path()).unwrap(), tx).unwrap();
        app.sync.start_manual_sync();
        app.batch_running = true;
        app.tasks_running = 1;

        app.handle(Msg::Key(KeyEvent::from(KeyCode::Tab)));
        assert_eq!(app.tab, Tab::Tags, "sync must not swallow navigation");

        app.apply(Action::Quit);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("Root sync is still in progress."));
        assert!(rendered.contains("Force exit"));
        assert!(!app.quit);

        app.handle(Msg::Key(KeyEvent::from(KeyCode::Enter)));
        assert!(!app.quit, "Cancel must be selected by default");
        assert!(app.quit_prompt.is_none());

        app.apply(Action::Quit);
        app.handle(Msg::Key(KeyEvent::from(KeyCode::Left)));
        app.handle(Msg::Key(KeyEvent::from(KeyCode::Enter)));
        assert!(app.quit, "Force exit must leave immediately");
        app.quit = false;
        app.apply(Action::Quit);

        app.handle(Msg::Task(
            1,
            Box::new(TaskOutput::Sync(
                super::super::sync_picker::Request {
                    mode: skills::ops::sync::Mode::Sync,
                    dry_run: false,
                },
                Ok(skills::ops::sync::Report::default()),
            )),
        ));
        assert!(app.quit_prompt.is_none());
        assert!(app.quit, "a completed sync must finish the pending exit");
    }

    #[test]
    fn source_paste_never_submits_or_dispatches_shortcuts() {
        let root = std::env::temp_dir().join(format!("skills-source-paste-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sample")).unwrap();
        std::fs::write(
            root.join("sample/SKILL.md"),
            "---\nname: sample\ndescription: Sample\n---\nBody\n",
        )
        .unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        app.modal = Some(Modal::set_source("sample", None));
        app.handle(Msg::Paste(
            "https://example.com/team/tools\nset -g junk 1\nmore junk".into(),
        ));
        let Some(Modal::Input {
            input,
            kind: super::super::modal::InputKind::SetSource { skill },
            ..
        }) = &app.modal
        else {
            panic!("paste changed the dialog");
        };
        assert_eq!(skill, "sample");
        assert!(input.is_empty());
        assert!(!root.join(".skills-meta/sample.toml").exists());
        app.handle(Msg::Paste("https://example.com/team/tools".into()));
        let Some(Modal::Input { input, .. }) = &app.modal else {
            panic!("paste submitted the dialog");
        };
        assert_eq!(input.value(), "https://example.com/team/tools");
        assert!(!root.join(".skills-meta/sample.toml").exists());
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        app.handle(Msg::Paste("sqx123\n".into()));
        assert!(app.modal.is_none());
        assert!(!app.quit);
        assert_eq!(app.tab, Tab::Search);
        assert!(!root.join(".skills-meta/sample.toml").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch_worker_keeps_ticks_live_and_rejects_duplicate_submission() {
        let root = std::env::temp_dir().join(format!("skills-async-batch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        app.apply(Action::BatchMeta(
            Box::new(move |_| {
                wait.recv().unwrap();
                Ok(("done".into(), None))
            }),
            vec![],
        ));
        assert!(app.batch_running);
        let tick = app.spinner;
        app.handle(Msg::Tick);
        assert_ne!(tick, app.spinner);
        let id = app.next_task_id;
        app.apply(Action::BatchMeta(
            Box::new(|_| panic!("duplicate work must not execute")),
            vec![],
        ));
        assert_eq!(id, app.next_task_id);
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        )));
        assert!(!app.quit);
        release.send(()).unwrap();
        while app.batch_running || app.tasks_running > 0 {
            app.handle(wait_for_msg(&rx, "batch completion"));
        }
        assert!(app.modal.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_dialogs_wait_for_editing_and_keep_arrival_order() {
        let root = std::env::temp_dir().join(format!("skills-task-dialogs-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        app.modal = Some(Modal::new_preset());
        let key = |code| Msg::Key(KeyEvent::new(code, KeyModifiers::NONE));
        app.handle(key(KeyCode::Char('a')));
        app.handle(key(KeyCode::Char('/')));
        app.handle(key(KeyCode::Left));
        for reference in ["first", "second"] {
            let workdir = root.join(".downloads").join(reference);
            for skill in ["printer", "reader"] {
                std::fs::create_dir_all(workdir.join(skill)).unwrap();
                std::fs::write(
                    workdir.join(skill).join("SKILL.md"),
                    format!("---\nname: {skill}\ndescription: Sample skill\n---\nBody\n"),
                )
                .unwrap();
            }
            let fetched = skills::repository::FetchedRepository {
                repository: skills::repository::Repository {
                    kind: Default::default(),
                    name: None,
                    alias: reference.into(),
                    url: format!("https://example.com/sample/{reference}"),
                    branch: "main".into(),
                },
                revision: "0000000000000000000000000000000000000001".into(),
                workdir,
                choices: vec!["printer".into(), "reader".into()],
                invalid: Default::default(),
            };
            app.handle(Msg::Task(
                0,
                Box::new(TaskOutput::RepositoryFetched(reference.into(), Ok(fetched))),
            ));
        }
        assert_eq!(app.pending_task_ui.len(), 2);
        app.handle(key(KeyCode::Char('b')));
        let Some(Modal::Input { input, .. }) = &app.modal else {
            panic!("lost input")
        };
        assert_eq!(input.value(), "ab/");
        app.handle(key(KeyCode::Enter)); // Save with a normalized safe filename.
        app.benchmark_drain(&rx);
        assert!(app.ws.presets.load("ab/").unwrap().is_some());
        assert!(app.ws.presets.dir.join("ab.toml").exists());
        let Some(Modal::Repository(picker)) = &app.modal else {
            panic!("expected first result")
        };
        assert_eq!(picker.selection.fetched.repository.alias, "first");
        app.handle(key(KeyCode::Enter)); // Leave candidate search input.
        app.handle(key(KeyCode::Esc));
        let Some(Modal::Repository(picker)) = &app.modal else {
            panic!("expected second result")
        };
        assert_eq!(picker.selection.fetched.repository.alias, "second");
        assert!(!root.join(".downloads/first").exists());
        assert!(root.join(".downloads/second").exists());
        app.handle(key(KeyCode::Enter)); // Leave candidate search input.
        app.handle(key(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert!(app.pending_task_ui.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rename_conflicts_confirm_merge_and_default_to_cancel() {
        for preset in [false, true] {
            let temp = skills::ops::DownloadDir::new("rename-merge-confirm").unwrap();
            Config {
                agents: vec![],
                ..Default::default()
            }
            .save(temp.path())
            .unwrap();
            let ws = Workspace::open(temp.path()).unwrap();
            if preset {
                for (name, skill) in [("source", "one"), ("target", "two")] {
                    ws.presets
                        .save(&skills::preset::Preset {
                            name: name.into(),
                            skills: vec![skill.into()],
                            ..Default::default()
                        })
                        .unwrap();
                }
            } else {
                for (name, skill) in [("source", "one"), ("target", "two")] {
                    ws.tags
                        .save(&skills::tag::Tag {
                            name: name.into(),
                            skills: vec![skill.into()],
                            color: None,
                            description: None,
                        })
                        .unwrap();
                }
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let mut app = App::new(ws, tx).unwrap();
            let open = |app: &mut App| {
                app.modal = Some(if preset {
                    Modal::rename_preset("source")
                } else {
                    Modal::rename_tag("source")
                });
                for _ in 0.."source".len() {
                    app.handle(Msg::Key(KeyEvent::new(
                        KeyCode::Backspace,
                        KeyModifiers::NONE,
                    )));
                }
                for c in "target".chars() {
                    app.handle(Msg::Key(KeyEvent::new(
                        KeyCode::Char(c),
                        KeyModifiers::NONE,
                    )));
                }
                app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
            };
            let source_exists = |app: &App| {
                if preset {
                    app.ws.presets.load("source").unwrap().is_some()
                } else {
                    app.ws.tags.load("source").unwrap().is_some()
                }
            };
            open(&mut app);
            assert!(
                matches!(app.modal, Some(Modal::ConfirmWrite { btn: 1, ref apply_label, .. }) if apply_label == "Merge")
            );
            app.handle(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
            assert!(app.modal.is_none() && source_exists(&app));
            open(&mut app);
            app.handle(Msg::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            )));
            app.benchmark_drain(&rx);
            assert!(!source_exists(&app));
        }
    }

    #[test]
    fn failed_inputs_keep_their_text_and_cursor_until_a_successful_retry() {
        let root = std::env::temp_dir().join(format!("skills-input-retry-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        ws.presets
            .save(&skills::preset::Preset {
                name: "reading".into(),
                ..Default::default()
            })
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        let press =
            |app: &mut App, code| app.handle(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        let value = |app: &App| match &app.modal {
            Some(Modal::Input { input, .. }) => input.value().to_string(),
            _ => panic!("input must remain open"),
        };
        app.modal = Some(Modal::rename_preset("reading"));
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Enter);
        app.benchmark_drain(&rx);
        assert!(app.modal.is_none());
        assert!(app.ws.presets.load("reading/").unwrap().is_some());

        app.modal = Some(Modal::new_preset());
        for c in "reading/".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Enter); // Write closure rejects the duplicate.
        app.benchmark_drain(&rx);
        assert_eq!(value(&app), "reading/");
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(value(&app), "readings/"); // Cursor stayed before the slash.
        press(&mut app, KeyCode::Enter);
        app.benchmark_drain(&rx);
        assert!(app.modal.is_none());
        assert!(app.ws.presets.load("readings/").unwrap().is_some());

        app.modal = Some(Modal::new_preset());
        press(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn matrix_receives_keys_before_global_shortcuts() {
        let root =
            std::env::temp_dir().join(format!("skills-matrix-routing-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Config::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        app.tab = Tab::Agents;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(app.on_key(key(KeyCode::Char('M'))).is_empty());
        for code in [
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Char(':'),
            KeyCode::Char('a'),
        ] {
            assert!(app.on_key(key(code)).is_empty());
            assert!(app.command_palette.is_none());
            assert!(app.context_menu.is_none());
            assert_eq!(app.tab, Tab::Agents);
        }
        for code in [KeyCode::Char('/'), KeyCode::Char('1')] {
            assert!(app.on_key(key(code)).is_empty());
            assert_eq!(app.tab, Tab::Agents);
        }
        assert!(app.on_key(key(KeyCode::Esc)).is_empty());
        assert!(matches!(
            app.on_key(key(KeyCode::Tab)).as_slice(),
            [Action::SwitchTab(Tab::Repos)]
        ));
        assert!(matches!(
            app.on_key(key(KeyCode::BackTab)).as_slice(),
            [Action::SwitchTab(Tab::Presets)]
        ));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    #[test]
    fn successful_repository_install_offers_deploy_without_opening_targets() {
        let tmp = skills::ops::DownloadDir::new("repository-install-complete").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(tmp.path()).unwrap(), tx).unwrap();
        let workdir = tmp.path().join("fetched");
        std::fs::create_dir_all(&workdir).unwrap();
        let selection = super::super::repository_picker::InstallSelection {
            fetched: skills::repository::FetchedRepository {
                repository: skills::repository::Repository {
                    alias: "demo".into(),
                    name: None,
                    kind: Default::default(),
                    url: "https://example.test/demo.git".into(),
                    branch: "main".into(),
                },
                revision: "0000000000000000000000000000000000000001".into(),
                workdir,
                choices: vec!["sample".into()],
                invalid: Default::default(),
            },
            paths: vec!["sample".into()],
            names: Default::default(),
        };

        let actions = app.on_task(
            0,
            TaskOutput::RepositoryInstalled(Box::new(selection), Ok(vec!["sample".into()])),
        );

        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::LibraryChanged))
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::Search { .. }))
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::OpenModal(modal) if matches!(modal.as_ref(), Modal::InstallComplete { .. })
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::OpenModal(modal) if matches!(modal.as_ref(), Modal::DeployTargets(_))
        )));
    }

    #[test]
    fn deployment_scopes_do_not_switch_the_central_library() {
        let base = std::env::temp_dir().join(format!("skills-tui-scope-{}", std::process::id()));
        std::fs::create_dir_all(base.join("root")).unwrap();
        std::fs::create_dir_all(base.join("project/.git")).unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&base.join("root"))
        .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&base.join("root")).unwrap(), tx).unwrap();
        app.agents.discover(&base.join("project")).unwrap();
        app.on_snapshot();
        app.tab = Tab::Agents;
        app.history.record(history::Intent::Install {
            skill: "session-step".into(),
        });
        let root = app.ws.root.clone();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.ws.root, root);
        assert!(!app.history.is_empty());
        assert!(!base.join("project/.agents").exists());
        std::fs::remove_dir_all(base).unwrap();
    }
}

#[cfg(test)]
mod panel_navigation_tests {
    use super::*;

    #[test]
    fn header_keeps_current_page_visible_without_local_shortcuts_at_small_widths() {
        let root = std::env::temp_dir().join(format!("skills-header-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        for width in [40, 60, 70, 80, 120] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
            for tab in Tab::visible(true) {
                app.tab = tab;
                terminal.draw(|f| app.draw_header(f, f.area())).unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains(tab.title()), "{width}: {text}");
                assert!(!text.contains("Tab"), "{width}: {text}");
                assert!(app.tab_rects.iter().all(|(rect, _)| rect.right() <= width));
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn current_tab_keeps_the_same_selection_highlight_for_page_and_tab_focus() {
        let root =
            std::env::temp_dir().join(format!("skills-tab-highlight-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        app.tab = Tab::Health;

        let selected = app.settings.theme.selected();
        for focus in [AppFocus::Page, AppFocus::Tabs] {
            app.focus = focus;
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 1)).unwrap();
            terminal.draw(|f| app.draw_header(f, f.area())).unwrap();
            let rect = app
                .tab_rects
                .iter()
                .find_map(|(rect, tab)| (*tab == Tab::Health).then_some(*rect))
                .unwrap();
            let cell = &terminal.backend().buffer()[(rect.x + 1, rect.y)];
            assert_eq!(cell.bg, selected.bg.unwrap());
            assert_eq!(cell.fg, selected.fg.unwrap());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tab_changes_pages_from_inputs_and_returning_clears_temporary_library_scope() {
        let root = std::env::temp_dir().join(format!("skills-tab-panels-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("SKILL.md"),
                format!("---\nname: {name}\ndescription: tools\n---\nBody"),
            )
            .unwrap();
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(&root).unwrap(), tx).unwrap();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.search.focus_input();
        assert!(matches!(
            app.on_key(key(KeyCode::Tab)).as_slice(),
            [Action::SwitchTab(Tab::Tags)]
        ));
        app.apply(Action::SelectSkills {
            keys: vec!["alpha".into()],
            title: "Temporary selection".into(),
            checked: None,
        });
        app.switch_tab(Tab::Tags);
        app.switch_tab(Tab::Search);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("beta"));
        assert!(text.contains("2/2 local"));
        assert!(!text.contains("Temporary selection"));
        app.switch_tab(Tab::Tags);
        app.on_key(key(KeyCode::Char('/')));
        for c in "tag123/".chars() {
            assert!(app.on_key(key(KeyCode::Char(c))).is_empty());
        }
        assert_eq!(app.tab, Tab::Tags);
        assert!(matches!(
            app.on_key(key(KeyCode::Tab)).as_slice(),
            [Action::SwitchTab(Tab::Presets)]
        ));
        app.modal = Some(Modal::new_preset());
        assert!(app.on_key(key(KeyCode::Tab)).is_empty());
        assert!(app.modal.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod escape_hierarchy_tests {
    use super::*;

    #[test]
    fn global_shortcuts_do_not_conflict_with_page_or_text_input_keys() {
        let (_root, mut app) = app();
        for focus in [AppFocus::Tabs, AppFocus::Page] {
            app.focus = focus;
            let query = app.search.query().to_owned();
            for key in ['g', 'o'] {
                let actions = app.on_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL));
                assert!(
                    matches!(actions.as_slice(), [Action::OpenModal(_)]),
                    "{key}"
                );
            }
            for key in ['p', 'b'] {
                assert!(
                    app.on_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL))
                        .is_empty(),
                    "Ctrl-{key} must not leak into page shortcuts"
                );
            }
            assert!(matches!(
                app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
                    .as_slice(),
                [Action::Rescan, Action::Toast(_)]
            ));
            for number in 1..=12 {
                // F1 owns the independent contextual notification; F2 opens
                // Library View. Both have dedicated containment tests.
                if matches!(number, 1 | 2) {
                    continue;
                }
                assert!(
                    app.on_key(KeyEvent::new(KeyCode::F(number), KeyModifiers::NONE))
                        .is_empty()
                );
            }
            assert_eq!(app.search.query(), query);
        }
        app.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(app.search.query(), "g");
        app.modal = Some(Modal::help());
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
                .is_empty()
        );
    }

    #[test]
    fn actions_and_command_palette_are_keyboard_discoverable() {
        let (_root, mut app) = app();
        app.focus = AppFocus::Page;
        app.search.focus_list();

        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
                .is_empty()
        );
        assert!(app.context_menu.is_some());
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.context_menu.is_none());

        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::SHIFT))
                .is_empty()
        );
        assert!(app.command_palette.is_some());
        for character in "backup".chars() {
            app.on_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        let actions = app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            actions.as_slice(),
            [
                Action::OpenModal(_),
                Action::RefreshSyncStatus {
                    remote: true,
                    reason: ProbeReason::Manual,
                }
            ]
        ));
        assert!(app.command_palette.is_none());
    }

    #[test]
    fn select_all_reaches_member_panels_without_modified_key_fallthrough() {
        use crate::tui::components::context_menu::Target;
        for tab in [Tab::Search, Tab::Tags, Tab::Presets, Tab::Repos] {
            let (_root, mut app) = app();
            app.switch_tab(tab);
            app.enter_page();
            if tab != Tab::Search {
                app.on_key(KeyCode::Enter.into());
            }
            app.on_key(KeyCode::Char('m').into());
            app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            app.on_key(KeyCode::Char('a').into());
            let menu = app
                .context_menu
                .as_ref()
                .expect("Actions should open on selected skills");
            assert!(
                matches!(&menu.request.target, Target::Batch { all, .. } if !all.is_empty()),
                "{tab:?}"
            );
        }
        let (_root, mut app) = app();
        app.focus = AppFocus::Tabs;
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT))
                .is_empty()
        );
        app.enter_page();
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
                .is_empty()
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn x_deletes_groups_safely_and_only_removes_members_in_member_panels() {
        use crate::tui::widgets::ButtonIntent;

        for tab in [Tab::Tags, Tab::Presets] {
            for remove_key in [KeyCode::Char('x'), KeyCode::Delete] {
                let (_root, mut app) = app();
                let (tx, rx) = std::sync::mpsc::channel();
                app.tx = tx;
                let group_path = match tab {
                    Tab::Tags => app.ws.tags.path("sample"),
                    Tab::Presets => app.ws.presets.path("sample"),
                    _ => unreachable!(),
                };
                let before = std::fs::read(&group_path).unwrap();
                app.apply(Action::SwitchTab(tab));
                key(&mut app, KeyCode::Enter);
                for code in [KeyCode::Char('D'), KeyCode::Delete] {
                    key(&mut app, code);
                    assert!(
                        app.modal.is_none(),
                        "{tab:?}: {code:?} must not delete a group"
                    );
                }
                for modifiers in [
                    KeyModifiers::CONTROL,
                    KeyModifiers::ALT,
                    KeyModifiers::SUPER,
                ] {
                    app.handle(Msg::Key(KeyEvent::new(KeyCode::Char('x'), modifiers)));
                    assert!(app.modal.is_none(), "{tab:?}: modified x must not delete");
                }
                for via_menu in [false, true] {
                    for cancel in [KeyCode::Esc, KeyCode::Enter] {
                        if via_menu {
                            key(&mut app, KeyCode::Char('a'));
                            assert!(app.context_menu.is_some());
                            key(&mut app, KeyCode::Char('D'));
                            assert!(app.modal.is_none());
                            assert!(app.context_menu.is_some());
                        }
                        key(&mut app, KeyCode::Char('x'));
                        assert!(
                            matches!(app.modal, Some(Modal::ConfirmWrite {
                                btn: 1,
                                intent: ButtonIntent::Danger,
                                ref apply_label,
                                ..
                            }) if apply_label == "Delete"),
                            "{tab:?}: x must confirm group deletion with Cancel focused"
                        );
                        key(&mut app, cancel);
                        assert!(app.modal.is_none());
                        app.benchmark_drain(&rx);
                        assert_eq!(std::fs::read(&group_path).unwrap(), before);
                    }
                }
                key(&mut app, KeyCode::Right);
                key(&mut app, KeyCode::Char('m'));
                key(&mut app, remove_key);
                assert!(
                    app.modal.is_none(),
                    "{tab:?}: no checked members must not delete"
                );
                app.benchmark_drain(&rx);
                assert_eq!(std::fs::read(&group_path).unwrap(), before);
                key(&mut app, KeyCode::Esc);
                key(&mut app, remove_key);
                assert!(
                    app.modal.is_none(),
                    "{tab:?}: remove member must not delete group"
                );
                app.benchmark_drain(&rx);
                let members = match tab {
                    Tab::Tags => app.ws.tags.load("sample").unwrap().unwrap().skills,
                    Tab::Presets => app.ws.presets.load("sample").unwrap().unwrap().skills,
                    _ => unreachable!(),
                };
                assert!(
                    members.is_empty(),
                    "{tab:?}: selected member must be removed"
                );
                assert!(app.ws.root.join("sample/SKILL.md").is_file());
                let empty_group = std::fs::read(&group_path).unwrap();
                key(&mut app, KeyCode::Char('x'));
                assert!(
                    app.modal.is_none(),
                    "{tab:?}: empty panel must not delete group"
                );
                app.benchmark_drain(&rx);
                assert_eq!(std::fs::read(&group_path).unwrap(), empty_group);
            }
        }
    }

    #[test]
    fn x_removes_sources_only_after_a_cancel_default_confirmation() {
        use crate::tui::widgets::ButtonIntent;
        use skills::repository::Repository;

        let root = skills::ops::DownloadDir::new("source-delete-key").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(root.path())
        .unwrap();
        let ws = Workspace::open(root.path()).unwrap();
        Repository {
            alias: "demo".into(),
            name: Some("Demo skills".into()),
            kind: skills::meta::SourceKind::Git,
            url: "https://example.test/demo.git".into(),
            branch: "main".into(),
        }
        .save(&ws)
        .unwrap();
        let skill_dir = root.path().join("repos/demo/repo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: repo-skill\ndescription: Sample skill\n---\nBody",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(ws, tx).unwrap();
        app.apply(Action::SwitchTab(Tab::Repos));
        key(&mut app, KeyCode::Enter);
        for code in [KeyCode::Char('D'), KeyCode::Delete] {
            key(&mut app, code);
            app.benchmark_drain(&rx);
            assert!(app.modal.is_none(), "{code:?} must not remove a source");
        }
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            app.handle(Msg::Key(KeyEvent::new(KeyCode::Char('x'), modifiers)));
            app.benchmark_drain(&rx);
            assert!(app.modal.is_none(), "modified x must not remove a source");
        }
        for via_menu in [false, true] {
            for cancel in [KeyCode::Esc, KeyCode::Enter] {
                if via_menu {
                    key(&mut app, KeyCode::Char('a'));
                    assert!(app.context_menu.is_some());
                    key(&mut app, KeyCode::Char('D'));
                    app.benchmark_drain(&rx);
                    assert!(app.modal.is_none());
                    assert!(app.context_menu.is_some());
                }
                key(&mut app, KeyCode::Char('x'));
                app.benchmark_drain(&rx);
                assert!(matches!(app.modal, Some(Modal::ConfirmWrite {
                    btn: 1,
                    intent: ButtonIntent::Danger,
                    ref apply_label,
                    ..
                }) if apply_label == "Remove source and skills"));
                key(&mut app, cancel);
                app.benchmark_drain(&rx);
                assert!(app.modal.is_none());
                assert!(skill_dir.join("SKILL.md").is_file());
                let repositories = Repository::list(root.path()).unwrap();
                assert_eq!(repositories.len(), 1);
                assert_eq!(repositories[0].alias, "demo");
            }
        }
    }

    #[test]
    fn palette_blocks_background_dialogs_and_clears_on_transitions() {
        let (_root, mut app) = app();
        app.enter_page();
        app.on_key(KeyCode::Char(':').into());
        assert!(app.task_ui_blocked());
        app.pending_task_ui
            .push_back(Action::OpenModal(Box::new(Modal::help())));
        app.handle(Msg::Key(KeyCode::Char('x').into()));
        assert!(app.modal.is_none());
        app.handle(Msg::Key(KeyCode::Esc.into()));
        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        app.modal = None;
        app.on_key(KeyCode::Char(':').into());
        app.handle(Msg::Resize);
        assert!(app.command_palette.is_none());
        app.on_key(KeyCode::Char(':').into());
        app.switch_tab(Tab::Tags);
        assert!(app.command_palette.is_none());
    }

    #[test]
    fn actions_key_remains_text_while_search_is_editing() {
        let (_root, mut app) = app();
        app.focus = AppFocus::Page;
        app.search.focus_input();
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.search.query(), "a");
        assert!(app.context_menu.is_none());
    }

    #[test]
    fn mouse_tab_selection_keeps_the_page_active() {
        let (_root, mut app) = app();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        for tab in [Tab::Agents, Tab::Agents, Tab::Search] {
            app.focus = AppFocus::Tabs;
            terminal.draw(|f| app.draw(f)).unwrap();
            let rect = app.tab_rects.iter().find(|(_, t)| *t == tab).unwrap().0;
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            }));
            assert_eq!(app.tab, tab);
            assert_eq!(app.focus, AppFocus::Page);
        }
    }

    fn app() -> (skills::ops::DownloadDir, App) {
        let root = skills::ops::DownloadDir::new("escape-hierarchy").unwrap();
        Config {
            agents: vec![],
            tags: vec![skills::config::TagConfig {
                name: "sample".into(),
                skills: vec!["sample".into()],
                color: None,
                description: None,
            }],
            ..Default::default()
        }
        .save(root.path())
        .unwrap();
        std::fs::create_dir_all(root.path().join("sample")).unwrap();
        std::fs::write(
            root.path().join("sample/SKILL.md"),
            "---\nname: sample\ndescription: sample\n---\nBody",
        )
        .unwrap();
        let ws = Workspace::open(root.path()).unwrap();
        ws.presets
            .save(&skills::preset::Preset {
                name: "sample".into(),
                skills: vec!["sample".into()],
                ..Default::default()
            })
            .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        (root, App::new(ws, tx).unwrap())
    }
    fn key(app: &mut App, code: KeyCode) {
        app.handle(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    #[test]
    fn migration_startup_modal_dismisses_and_palette_reopens_or_explains_absence() {
        let root = skills::ops::DownloadDir::new("app-migration-recovery").unwrap();
        let meta = skills::paths::meta_dir(root.path());
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(
            meta.join("config.toml"),
            "schema = 1\ntags = [{ name = 'work', skills = ['one'] }]\n",
        )
        .unwrap();
        let ws = Workspace::open(root.path()).unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut migrated_app = App::new(ws, tx).unwrap();
        assert!(matches!(
            migrated_app.modal,
            Some(Modal::Message {
                kind: MessageKind::MigrationRecovery,
                ..
            })
        ));
        key(&mut migrated_app, KeyCode::Enter);
        assert!(migrated_app.modal.is_none());
        let actions =
            migrated_app.palette_event(PaletteEvent::Execute(AppCommand::MigrationReport));
        assert!(
            matches!(actions.as_slice(), [Action::OpenModal(modal)] if matches!(modal.as_ref(), Modal::Message { kind: MessageKind::MigrationRecovery, .. }))
        );
        for action in actions {
            migrated_app.apply(action);
        }
        assert!(matches!(
            migrated_app.modal,
            Some(Modal::Message {
                kind: MessageKind::MigrationRecovery,
                ..
            })
        ));

        let (_clean_root, mut clean) = app();
        assert!(clean.ws.migration.is_none());
        assert!(
            clean
                .palette_event(PaletteEvent::Execute(AppCommand::MigrationReport))
                .is_empty()
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| clean.draw(frame)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("No metadata migration ran when this library was opened."));
    }

    #[test]
    fn library_down_from_tabs_enters_search_before_results() {
        let (_root, mut app) = app();
        app.apply(Action::SwitchTab(Tab::Search));
        key(&mut app, KeyCode::Down);
        assert_eq!(app.focus, AppFocus::Page);
        assert!(app.search.input_focused());
        key(&mut app, KeyCode::Down);
        assert!(!app.search.input_focused());
        key(&mut app, KeyCode::Up);
        assert!(
            !app.search.input_focused(),
            "the group header precedes its first skill"
        );
        key(&mut app, KeyCode::Up);
        assert!(app.search.input_focused());
        key(&mut app, KeyCode::Up);
        assert_eq!(app.focus, AppFocus::Tabs);
        assert_eq!(app.tab, Tab::Search);
        assert!(!app.quit);
    }

    #[test]
    fn enter_targets_groups_while_down_targets_split_page_filters() {
        let (_root, mut app) = app();
        for tab in [Tab::Tags, Tab::Presets] {
            app.apply(Action::SwitchTab(tab));
            key(&mut app, KeyCode::Enter);
            assert!(
                !app.text_input_focused(),
                "Enter should target {tab:?} groups"
            );
            key(&mut app, KeyCode::Char('a'));
            assert!(app.context_menu.is_some(), "a should open {tab:?} Actions");
            key(&mut app, KeyCode::Esc);
            key(&mut app, KeyCode::Esc);
            assert_eq!(app.focus, AppFocus::Tabs);
            key(&mut app, KeyCode::Down);
            assert!(
                app.text_input_focused(),
                "Down should target {tab:?} filter"
            );
            key(&mut app, KeyCode::Esc);
            key(&mut app, KeyCode::Up);
        }
    }

    #[test]
    fn split_pages_follow_spatial_search_and_result_navigation() {
        let (_root, mut app) = app();
        let input = |app: &App| match app.tab {
            Tab::Tags => app.tags.input_focused(),
            Tab::Presets => app.presets.input_focused(),
            Tab::Repos => app.repos.input_focused(),
            _ => false,
        };
        for tab in [Tab::Tags, Tab::Presets, Tab::Repos] {
            app.apply(Action::SwitchTab(tab));
            key(&mut app, KeyCode::Down);
            assert!(input(&app), "top left search {tab:?}");
            key(&mut app, KeyCode::Right);
            assert!(input(&app), "right search {tab:?}");
            key(&mut app, KeyCode::Down);
            assert!(!input(&app), "right results {tab:?}");
            key(&mut app, KeyCode::Up);
            assert!(input(&app), "right search from cards {tab:?}");
            key(&mut app, KeyCode::Left);
            assert!(input(&app), "left search {tab:?}");
            key(&mut app, KeyCode::Down);
            assert!(!input(&app), "left results {tab:?}");
            key(&mut app, KeyCode::Right);
            assert!(!input(&app), "right results from left results {tab:?}");
            key(&mut app, KeyCode::Up);
            key(&mut app, KeyCode::Up);
            assert_eq!(app.focus, AppFocus::Tabs, "up through right search {tab:?}");
            assert_eq!(app.tab, tab);
            assert!(!app.quit);
        }
    }

    #[test]
    fn health_down_enters_filter_before_results() {
        let (_root, mut app) = app();
        app.apply(Action::SwitchTab(Tab::Health));
        key(&mut app, KeyCode::Down);
        assert_eq!(app.focus, AppFocus::Page);
        assert!(app.health.input_focused());
        key(&mut app, KeyCode::Down);
        assert!(!app.health.input_focused());
        key(&mut app, KeyCode::Up);
        assert!(app.health.input_focused());
        key(&mut app, KeyCode::Up);
        assert_eq!(app.focus, AppFocus::Tabs);
    }

    #[test]
    fn up_reaches_tabs_from_all_roots_and_nested_skill_panels() {
        let (_root, mut app) = app();
        for tab in Tab::ALL {
            app.apply(Action::SwitchTab(tab));
            key(&mut app, KeyCode::Enter);
            key(&mut app, KeyCode::Home);
            for _ in 0..3 {
                if app.focus == AppFocus::Tabs {
                    break;
                }
                key(&mut app, KeyCode::Up);
            }
            assert_eq!(app.focus, AppFocus::Tabs, "root {tab:?}");
            assert_eq!(app.tab, tab);
            assert!(!app.quit);
        }
        for tab in [Tab::Tags, Tab::Presets, Tab::Repos] {
            app.apply(Action::SwitchTab(tab));
            key(&mut app, KeyCode::Enter);
            key(&mut app, KeyCode::Enter);
            for _ in 0..5 {
                if app.focus == AppFocus::Tabs {
                    break;
                }
                key(&mut app, KeyCode::Up);
            }
            assert_eq!(app.focus, AppFocus::Tabs, "nested {tab:?}");
            assert_eq!(app.tab, tab);
        }
    }

    #[test]
    fn tab_strip_is_a_distinct_level_and_all_roots_return_without_switching() {
        let (_root, mut app) = app();
        assert_eq!(app.focus, AppFocus::Page);
        assert!(app.search.input_focused());
        for tab in Tab::ALL {
            app.apply(Action::SwitchTab(tab));
            assert_eq!(app.focus, AppFocus::Tabs);
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.focus, AppFocus::Page);
            key(&mut app, KeyCode::Esc);
            assert_eq!(app.focus, AppFocus::Tabs, "{tab:?}");
            assert_eq!(app.tab, tab);
            assert!(!app.quit);
        }
        app.settings.tags_enabled = false;
        app.apply(Action::SwitchTab(Tab::Search));
        key(&mut app, KeyCode::Right);
        assert_eq!(app.tab, Tab::Presets);
        assert_eq!(app.focus, AppFocus::Tabs);
        key(&mut app, KeyCode::Char('5'));
        assert_eq!(app.tab, Tab::Health);
        key(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn child_panels_clear_search_then_return_to_left_then_tabs() {
        let (_root, mut app) = app();
        for tab in [Tab::Tags, Tab::Presets, Tab::Repos] {
            app.apply(Action::SwitchTab(tab));
            key(&mut app, KeyCode::Enter); // page root
            key(&mut app, KeyCode::Enter); // child skill panel
            key(&mut app, KeyCode::Char('/'));
            app.handle(Msg::Paste("sample".into()));
            key(&mut app, KeyCode::Esc); // clear input
            assert_eq!(app.focus, AppFocus::Page);
            key(&mut app, KeyCode::Esc); // input -> results
            key(&mut app, KeyCode::Esc); // results -> left
            assert_eq!(app.focus, AppFocus::Page, "{tab:?}");
            key(&mut app, KeyCode::Esc); // left -> tabs
            assert_eq!(app.focus, AppFocus::Tabs, "{tab:?}");
            assert_eq!(app.tab, tab);
        }
    }

    #[test]
    fn file_browser_result_returns_to_originating_tab() {
        let root = skills::ops::DownloadDir::new("file-browser-routing").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(root.path())
        .unwrap();
        std::fs::create_dir_all(root.path().join("sample")).unwrap();
        std::fs::write(
            root.path().join("sample/SKILL.md"),
            "---\nname: sample\ndescription: sample\n---\nBody",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(Workspace::open(root.path()).unwrap(), tx).unwrap();
        app.search.preview_overlay().unwrap().open("sample".into());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.search
            .preview_overlay()
            .unwrap()
            .handle_key(KeyCode::Char('f').into());
        let request = app
            .search
            .take_file_browser_requests()
            .pop()
            .expect("root directory request");

        app.switch_tab(Tab::Tags);
        app.handle(Msg::FileBrowser(super::super::views::file_browser::load(
            &request,
        )));

        let Msg::FileBrowser(file_result) =
            wait_for_msg_matching(&rx, "file browser preview", |message| {
                matches!(message, Msg::FileBrowser(_))
            })
        else {
            unreachable!()
        };
        assert_eq!(file_result.path, std::path::Path::new("SKILL.md"));
        app.handle(Msg::FileBrowser(file_result));
        app.switch_tab(Tab::Search);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("SKILL.md"));
        assert!(!rendered.contains("loading…"));
    }

    fn settle_modal_browser(app: &mut App, rx: &std::sync::mpsc::Receiver<Msg>, label: &str) {
        for expected in [std::path::Path::new(""), std::path::Path::new("SKILL.md")] {
            let message =
                wait_for_msg_matching(rx, label, |message| matches!(message, Msg::FileBrowser(_)));
            let Msg::FileBrowser(output) = &message else {
                unreachable!()
            };
            assert_eq!(output.path, expected);
            app.handle(message);
        }
    }

    #[test]
    fn modal_previews_route_file_browser_results_to_default_skill_content() {
        let (root, mut app) = app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.tx = tx;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();

        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        let mut preset = SearchView::preset_members("sample", &ctx);
        preset.focus_list();
        app.modal = Some(Modal::PresetSkills(Box::new(preset)));
        app.handle(Msg::Key(KeyCode::Char('o').into()));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.modal = Some(Modal::Message {
            kind: MessageKind::Normal,
            title: "Operation needs attention".into(),
            lines: vec!["retry the staged selection".into()],
            scroll: 0,
            return_to: app.modal.take().map(Box::new),
            rect: Rect::default(),
        });
        app.handle(Msg::Resize);
        settle_modal_browser(&mut app, &rx, "preset preview files");
        app.handle(Msg::Key(KeyCode::Esc.into()));
        assert!(matches!(app.modal, Some(Modal::PresetSkills(_))));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("SKILL.md"));
        assert!(rendered.contains("Body"));
        assert!(!rendered.contains("loading…"));

        let workdir = root.path().join("repository-download");
        std::fs::create_dir_all(workdir.join("reader")).unwrap();
        std::fs::write(
            workdir.join("reader/SKILL.md"),
            "---\nname: reader\ndescription: Reader\n---\nREPOSITORY PREVIEW BODY",
        )
        .unwrap();
        let fetched = skills::repository::FetchedRepository {
            repository: skills::repository::Repository {
                name: Some("sample/repository".into()),
                kind: Default::default(),
                alias: "sample--repository".into(),
                url: "https://example.com/sample/repository.git".into(),
                branch: "main".into(),
            },
            revision: "0000000000000000000000000000000000000001".into(),
            workdir,
            choices: vec!["reader".into()],
            invalid: Default::default(),
        };
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::Repository(Box::new(
            super::super::repository_picker::RepositoryPicker::new(fetched, &ctx),
        )));
        app.handle(Msg::Key(KeyCode::Char('v').into()));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle(Msg::Resize);
        settle_modal_browser(&mut app, &rx, "repository preview files");
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("SKILL.md"));
        assert!(rendered.contains("REPOSITORY PREVIEW BODY"));
        assert!(!rendered.contains("loading…"));
    }

    #[test]
    fn library_back_closes_preview_then_multi_then_filter_and_keeps_q_as_text() {
        let (_root, mut app) = app();
        key(&mut app, KeyCode::Char('q'));
        assert_eq!(app.search.query(), "q");
        key(&mut app, KeyCode::Esc);
        assert!(app.search.input_focused());
        key(&mut app, KeyCode::Esc);
        assert!(!app.search.input_focused());
        key(&mut app, KeyCode::Char('/'));
        app.handle(Msg::Paste("sample".into()));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('m'));
        key(&mut app, KeyCode::Enter); // preview
        key(&mut app, KeyCode::Esc); // close preview, keep multi and query
        assert_eq!(app.search.query(), "sample");
        key(&mut app, KeyCode::Esc); // cancel multi
        assert_eq!(app.search.query(), "sample");
        key(&mut app, KeyCode::Char('q')); // clear query
        assert!(app.search.query().is_empty());
        assert_eq!(app.focus, AppFocus::Page);
        key(&mut app, KeyCode::Esc); // tabs
        assert_eq!(app.focus, AppFocus::Tabs);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("enter") && text.contains("quit"));
        let point = (app.body.x + 2, app.body.y + 2);
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: point.0,
            row: point.1,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.focus, AppFocus::Tabs);
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: point.0,
            row: point.1,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.focus, AppFocus::Page);
    }
}

#[cfg(test)]
mod context_menu_tests {
    use super::*;
    use crate::tui::components::context_menu::{Command, Item, Request, Target};
    use crossterm::event::{KeyModifiers, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};
    use skills::{
        Workspace,
        config::{AgentConfig, TagConfig},
        preset::Preset,
        repository::Repository,
    };

    fn draw_app(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn interactive_app() -> (skills::ops::DownloadDir, App) {
        let root = skills::ops::DownloadDir::new("context-interaction").unwrap();
        let library = root.path().join("library");
        let agent_dir = root.path().join("agent");
        std::fs::create_dir_all(&library).unwrap();
        Config {
            agents: vec![AgentConfig {
                key: "sample-agent".into(),
                name: "Sample agent".into(),
                skills_dir: agent_dir.display().to_string(),
            }],
            tags: vec![TagConfig {
                name: "work".into(),
                skills: vec!["sample".into()],
                color: None,
                description: None,
            }],
            ..Default::default()
        }
        .save(&library)
        .unwrap();
        std::fs::create_dir_all(library.join("sample")).unwrap();
        std::fs::write(
            library.join("sample/SKILL.md"),
            "---\nname: sample\ndescription: Sample skill\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(library.join("invalid-item")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::os::unix::fs::symlink(library.join("sample"), agent_dir.join("sample")).unwrap();
        std::os::unix::fs::symlink(library.join("missing-target"), agent_dir.join("broken"))
            .unwrap();

        let ws = Workspace::open(&library).unwrap();
        Repository {
            alias: "demo".into(),
            name: Some("Demo skills".into()),
            kind: skills::meta::SourceKind::Git,
            url: "https://example.test/demo.git".into(),
            branch: "main".into(),
        }
        .save(&ws)
        .unwrap();
        let repo_skill = library.join("repos/demo/repo-skill");
        std::fs::create_dir_all(&repo_skill).unwrap();
        std::fs::write(
            repo_skill.join("SKILL.md"),
            "---\nname: repo-skill\ndescription: Repository skill\n---\nBody",
        )
        .unwrap();
        ws.presets
            .save(&Preset {
                name: "Office".into(),
                skills: vec!["sample".into()],
                ..Preset::default()
            })
            .unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let launch_directory = library;
        let mut app = App::new_with_launch_directory(ws, tx, Some(&launch_directory)).unwrap();
        app.ws.inventory_products = Some(std::collections::BTreeSet::from(["sample-agent".into()]));
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.agents.refresh(&ctx);
        (root, app)
    }

    fn open_first_menu(app: &mut App, width: u16, height: u16) -> (u16, u16) {
        draw_app(app, width, height);
        let body = Rect::new(0, 1, width, height.saturating_sub(2));
        for row in body.y..body.bottom() {
            for column in body.x..body.right() {
                app.handle(Msg::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Right),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                }));
                if app.context_menu.is_some() {
                    return (column, row);
                }
            }
        }
        panic!("no context-menu target rendered for {:?}", app.tab);
    }

    fn outside_menu(app: &App, width: u16, height: u16) -> (u16, u16) {
        let area = app.context_menu.as_ref().unwrap().menu_area();
        [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ]
        .into_iter()
        .find(|(x, y)| !area.contains((*x, *y).into()))
        .unwrap_or((0, 0))
    }

    fn footer_line(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        (0..width)
            .map(|x| terminal.backend().buffer()[(x, height - 1)].symbol())
            .collect()
    }

    fn assert_help_at_bottom(app: &mut App, expected: &str) {
        let mut terminal = Terminal::new(TestBackend::new(200, 40)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let detail: String = (0..200).map(|x| buffer[(x, 39)].symbol()).collect();
        assert!(
            detail.starts_with(expected),
            "{detail:?} should start with {expected}"
        );
        for y in 0..39 {
            let row: String = (0..200).map(|x| buffer[(x, y)].symbol()).collect();
            assert!(
                !row.contains(expected),
                "control help leaked into row {y}: {row}"
            );
        }
        assert!(
            buffer[(0, 39)].modifier.is_empty(),
            "active help must not inherit popup dimming"
        );
    }

    #[test]
    fn focused_control_help_moves_with_keyboard_and_is_owned_by_the_top_surface() {
        let (_root, mut app) = interactive_app();
        app.modal = Some(Modal::confirm_write(
            "Review".into(),
            vec!["Proposed edit".into()],
            Box::new(|_| Ok("done".into())),
        ));
        assert_help_at_bottom(&mut app, "Close without applying the proposed changes");
        let body = app.body;
        key(&mut app, KeyCode::Left);
        assert_help_at_bottom(&mut app, "Apply the changes shown in this confirmation");
        assert_eq!(app.body, body, "changing help must not move the page");
        app.quit_prompt = Some(QuitPrompt::default());
        assert_help_at_bottom(&mut app, "Keep the application and background work running");
        key(&mut app, KeyCode::Right);
        assert_help_at_bottom(&mut app, "Exit now and abandon running work");
        key(&mut app, KeyCode::Esc);
        assert_help_at_bottom(&mut app, "Apply the changes shown in this confirmation");
        app.modal = None;
        app.command_palette = Some(Default::default());
        assert_help_at_bottom(&mut app, "Refresh skills and deployment state");
        key(&mut app, KeyCode::Down);
        assert_help_at_bottom(
            &mut app,
            "Compare repository skills with recorded baselines",
        );
        key(&mut app, KeyCode::Esc);
        assert!(
            app.footer_help().detail.is_empty(),
            "closed controls must not leave stale help"
        );
    }

    #[test]
    fn context_help_hides_the_text_owner_caret_and_restores_it_on_close() {
        let (_root, mut app) = interactive_app();
        for palette in [false, true] {
            if palette {
                app.modal = None;
                app.command_palette = Some(Default::default());
            } else {
                app.modal = Some(Modal::install());
            }
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            crate::tui::draw_frame(&mut terminal, &mut app).unwrap();
            assert!(terminal.backend().cursor_visible());
            key(&mut app, KeyCode::F(1));
            crate::tui::draw_frame(&mut terminal, &mut app).unwrap();
            assert!(!terminal.backend().cursor_visible());
            key(&mut app, KeyCode::Esc);
            crate::tui::draw_frame(&mut terminal, &mut app).unwrap();
            assert!(terminal.backend().cursor_visible());
        }
    }

    #[test]
    fn context_help_retains_every_unfitted_owner_shortcut_in_full() {
        let (_root, mut app) = interactive_app();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::preset_members("Office", &ctx));
        let full_keys = app.footer_hints();
        let footer = footer_line(&mut app, 40, 12);
        assert!(!footer.contains("Ctrl+A select all results"));
        key(&mut app, KeyCode::F(1));
        let lines = &app.context_help.as_ref().unwrap().lines;
        for (key, desc) in full_keys {
            assert!(
                lines.contains(&format!("{key}  {desc}")),
                "missing {key}: {lines:?}"
            );
        }
        assert!(lines.contains(&"Ctrl+A  select all results".to_string()));
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.modal, Some(Modal::PresetSkills(_))));
    }

    #[test]
    fn context_help_preserves_modal_text_and_full_unicode_detail_without_input_leaks() {
        let (_root, mut app) = interactive_app();
        let detail = format!(
            "中文说明 e\u{301} 👩‍💻\n{}",
            "完整内容 and full context · ".repeat(30)
        );
        let mut input = super::super::widgets::Input::default();
        input.set("staged text");
        app.modal = Some(Modal::Input {
            title: "Input".into(),
            input,
            kind: crate::tui::modal::InputKind::Install,
            hint: detail.clone(),
            rect: Rect::default(),
        });
        let footer = footer_line(&mut app, 40, 12);
        assert!(footer.contains('…') && footer.contains("F1"), "{footer}");
        assert_eq!(app.body.height, 10, "one header and one footer row");
        let message = app.footer_message_rect;
        left_click(&mut app, message.x, message.y);
        let click_snapshot = app.context_help.as_ref().unwrap().lines.clone();
        assert!(click_snapshot.join("\n").contains(&detail));
        assert!(click_snapshot.iter().any(|line| line.contains("Ctrl-W")));
        key(&mut app, KeyCode::F(1));
        assert!(app.context_help.is_none());
        key(&mut app, KeyCode::F(1));
        assert_eq!(app.context_help.as_ref().unwrap().lines, click_snapshot);
        draw_app(&mut app, 40, 12);
        key(&mut app, KeyCode::PageDown);
        assert!(app.context_help.as_ref().unwrap().scroll > 0);
        app.handle(Msg::Paste("leaked paste".into()));
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
        key(&mut app, KeyCode::Char('y'));
        assert!(!app.quit && app.quit_prompt.is_none());
        assert!(app.context_help.is_some());
        key(&mut app, KeyCode::Enter);
        assert!(app.context_help.is_none());
        let Some(Modal::Input { input, hint, .. }) = &app.modal else {
            panic!("input owner lost")
        };
        assert_eq!(input.value(), "staged text");
        assert_eq!(hint, &detail);
    }

    #[test]
    fn context_help_uses_live_focus_and_restores_nested_completion_and_view_menu() {
        let (_root, mut app) = interactive_app();
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('/'));
        for c in "status:loc".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        let hints = app.footer_hints();
        assert!(hints.contains(&("Enter", "complete")));
        let query = app.search.query().to_owned();
        key(&mut app, KeyCode::F(1)); // No draw since changing focus.
        assert!(
            app.context_help
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|line| line.contains("Enter  complete"))
        );
        key(&mut app, KeyCode::Down);
        app.handle(Msg::Paste("ignored".into()));
        draw_app(&mut app, 80, 15);
        left_click(&mut app, 0, 0); // Outside closes only the help.
        assert!(app.context_help.is_none());
        assert_eq!(app.search.query(), query);
        assert_eq!(app.footer_hints(), hints);
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::F(2));
        assert!(app.search.view_menu_open());
        let layout = app.settings.layout_for(LayoutScope::Library);
        key(&mut app, KeyCode::F(1));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::F(1));
        assert!(app.search.view_menu_open());
        assert_eq!(app.settings.layout_for(LayoutScope::Library), layout);
    }

    #[test]
    fn context_help_preserves_palette_menu_quit_and_busy_owners_and_queued_work() {
        let (_root, mut app) = interactive_app();
        app.command_palette = Some(Default::default());
        key(&mut app, KeyCode::F(1));
        app.pending_task_ui
            .push_back(Action::OpenModal(Box::new(Modal::help())));
        app.handle(Msg::Resize);
        draw_app(&mut app, 60, 12);
        assert!(app.command_palette.is_some() && app.modal.is_none());
        key(&mut app, KeyCode::Esc);
        assert!(app.command_palette.is_some() && app.modal.is_none());
        assert_eq!(app.pending_task_ui.len(), 1);
        key(&mut app, KeyCode::Esc);
        assert!(app.command_palette.is_none() && app.modal.is_some());
        app.modal = None;
        app.enter_page();
        key(&mut app, KeyCode::Char('a'));
        assert!(app.context_menu.is_some());
        let target = app.context_menu.as_ref().unwrap().request.target.clone();
        key(&mut app, KeyCode::F(1));
        app.handle(Msg::Resize);
        app.on_snapshot();
        draw_app(&mut app, 80, 20);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.context_menu.as_ref().unwrap().request.target, target);
        app.context_menu = None;
        app.quit_prompt = Some(QuitPrompt::default());
        key(&mut app, KeyCode::F(1));
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert!(!app.quit_prompt.as_ref().unwrap().force_exit_selected);
        app.quit_prompt = None;
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::batch_deploy_agent(
            vec!["sample".into()],
            "sample-agent",
            &ctx,
        ));
        app.batch_running = true;
        app.batch_modal_owned = true;
        key(&mut app, KeyCode::F(1));
        assert!(
            app.context_help
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .any(|line| line.contains("saving changes"))
        );
        key(&mut app, KeyCode::Enter);
        assert!(app.batch_running && app.batch_modal_owned);
        assert!(matches!(app.modal, Some(Modal::Batch(_))));
    }

    #[test]
    fn single_footer_keeps_safe_hitboxes_and_escape_f1_through_tiny_resizes() {
        let (_root, mut app) = interactive_app();
        app.modal = Some(Modal::help());
        for width in 0..=40 {
            for height in 0..=4 {
                let _ = draw_app(&mut app, width, height);
                if height > 0 && width >= 3 {
                    let footer = footer_line(&mut app, width, height);
                    assert!(footer.contains("Esc"), "{width}×{height}: {footer}");
                    if width >= 6 {
                        assert!(footer.contains("F1"), "{width}×{height}: {footer}");
                    }
                }
                key(&mut app, KeyCode::F(1));
                let _ = draw_app(&mut app, width, height);
                key(&mut app, KeyCode::Esc);
                assert!(matches!(app.modal, Some(Modal::Help { .. })));
            }
        }
        draw_app(&mut app, 80, 15);
        let old = app.footer_message_rect;
        assert!(!old.is_empty());
        app.handle(Msg::Resize);
        assert!(app.footer_message_rect.is_empty());
        left_click(&mut app, old.x, old.y);
        assert!(
            app.context_help.is_none(),
            "resize invalidates old message hitbox"
        );
    }

    #[test]
    fn input_guidance_uses_the_footer_even_in_small_windows() {
        let (_root, mut app) = interactive_app();
        app.modal = Some(Modal::Input {
            title: " Input ".into(),
            input: Default::default(),
            kind: crate::tui::modal::InputKind::Install,
            hint: "中文输入 · local path".into(),
            rect: Rect::default(),
        });
        for (w, h) in [(40, 12), (80, 24), (200, 40), (3, 4), (1, 2)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buffer = terminal.backend().buffer();
            if w >= 40 {
                let help: String = (0..app.footer_message_rect.width)
                    .map(|x| buffer[(x, h - 1)].symbol())
                    .collect();
                assert!(
                    help.replace(' ', "").starts_with(
                        &fit(
                            "中文输入 · local path",
                            app.footer_message_rect.width.saturating_sub(1) as usize
                        )
                        .replace(' ', "")
                    ),
                    "{w}×{h}: {help:?}"
                );
                let keys: String = (0..w).map(|x| buffer[(x, h - 1)].symbol()).collect();
                assert!(keys.contains("Esc cancel"));
            }
        }
    }

    #[test]
    fn narrow_footer_keeps_library_primary_back_and_later_focus_controls() {
        let (_root, mut app) = interactive_app();
        key(&mut app, KeyCode::Enter);
        assert!(app.footer_hints().contains(&("Enter", "preview")));
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Enter preview"), "{width}: {footer:?}");
            assert!(footer.contains("Esc"), "{width}: {footer:?}");
            assert!(footer.contains("back"), "{width}: {footer:?}");
            if width <= 60 {
                if width == 60 {
                    assert!(
                        footer.contains("Ctrl+←/→ fold") || footer.contains("/ search"),
                        "{width}: {footer:?}"
                    );
                }
                assert!(!footer.contains(": commands"), "{width}: {footer:?}");
            }
            if width == 120 {
                assert!(footer.contains("Ctrl+←/→ fold / unfold all"));
                assert!(footer.contains("m multi-select"));
                assert!(footer.contains("F1 help"));
            }
        }
        key(&mut app, KeyCode::Char('m'));
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Space select"), "{width}: {footer:?}");
            assert!(footer.contains("Esc"), "{width}: {footer:?}");
            if width <= 60 {
                assert!(!footer.contains(": commands"), "{width}: {footer:?}");
            }
        }
    }

    #[test]
    fn narrow_footer_keeps_command_and_staged_picker_actions() {
        let (_root, mut app) = interactive_app();
        app.command_palette = Some(Default::default());
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Enter run"), "{width}: {footer:?}");
            if width > 40 {
                assert!(footer.contains("↑↓ choose"), "{width}: {footer:?}");
            }
            assert!(footer.contains("F1"), "{width}: {footer:?}");
            assert!(footer.contains("Esc close"), "{width}: {footer:?}");
            if width == 120 {
                assert!(footer.contains("type filter commands"));
            }
        }
        app.command_palette = None;
        let options = skills::ops::repair::Options::default();
        let report = skills::ops::repair::build_plan(&app.ws, &options).unwrap();
        app.modal = Some(Modal::HealthRepair(Box::new(
            crate::tui::views::health::RepairDialog::preview(options, report),
        )));
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Space stage"), "{width}: {footer:?}");
            assert!(footer.contains("Esc cancel"), "{width}: {footer:?}");
            if width == 120 {
                assert!(footer.contains("Enter resolve"));
                assert!(footer.contains("Space stage / skip"));
                assert!(footer.contains("Tab buttons") || footer.contains("Tab/Shift+Tab buttons"));
            }
        }
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::preset_members("Office", &ctx));
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Space"), "{width}: {footer:?}");
            assert!(footer.contains("toggle"), "{width}: {footer:?}");
            assert!(footer.contains("Esc cancel"), "{width}: {footer:?}");
            if width == 120 {
                assert!(footer.contains("Space toggle"));
                assert!(footer.contains("Ctrl+A select all results"));
                assert!(footer.contains("Tab buttons") || footer.contains("Tab apply / cancel"));
            }
        }
        key(&mut app, KeyCode::Tab);
        for width in [40, 60, 120] {
            let footer = footer_line(&mut app, width, 24);
            assert!(footer.contains("Space"), "{width}: {footer:?}");
            assert!(footer.contains("activate"), "{width}: {footer:?}");
            assert!(footer.contains("Esc"), "{width}: {footer:?}");
            if width > 40 {
                assert!(footer.contains("←→ buttons"), "{width}: {footer:?}");
            }
            assert!(footer.contains("F1"));
        }
        app.modal = Some(Modal::help());
        for width in [0, 1, 2, 3, 4, 8] {
            let footer = footer_line(&mut app, width, 8);
            if width < 3 {
                assert!(footer.trim().is_empty(), "{width}: {footer:?}");
            } else if width >= 6 {
                assert!(
                    footer.contains("Esc") && footer.contains("F1"),
                    "{width}: {footer:?}"
                );
            } else {
                assert_eq!(footer.trim(), "Esc", "{width}: {footer:?}");
            }
        }
    }

    fn rendered_footer_hints(app: &mut App, width: u16, height: u16) -> Vec<(String, String)> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let key_style = app.settings.theme.key_hint();
        let is_key = |x: u16| {
            let cell = &buffer[(x, height - 1)];
            cell.fg == key_style.fg.unwrap_or(ratatui::style::Color::Reset)
                && cell.modifier.contains(key_style.add_modifier)
        };
        let mut result = Vec::new();
        let mut x = 0;
        while x < width {
            if !is_key(x) {
                x += 1;
                continue;
            }
            let key_start = x;
            while x < width && is_key(x) {
                x += 1;
            }
            let key: String = (key_start..x)
                .map(|column| buffer[(column, height - 1)].symbol())
                .filter(|symbol| !symbol.is_empty())
                .collect();
            let desc_start = x;
            while x < width && !is_key(x) {
                x += 1;
            }
            let desc: String = (desc_start..x)
                .map(|column| buffer[(column, height - 1)].symbol())
                .collect::<String>()
                .trim()
                .to_owned();
            result.push((key, desc));
        }
        result
    }

    fn expected_footer_hints(app: &App) -> Vec<(String, String)> {
        expected_rendered_hints(app, app.footer_hints())
    }

    fn expected_rendered_hints(app: &App, hints: Hints) -> Vec<(String, String)> {
        let escape = hints.iter().find(|(key, _)| key.contains("Esc"));
        let show_globals = app.global_hints_visible();
        let globals = [
            app.actions_available().then_some(("a", "actions")),
            Some((":", "commands")),
            Some(("?", "help")),
        ];
        let mut expected = Vec::new();
        for (key, desc) in hints {
            if (!app.settings.tags_enabled && *key == "t")
                || key.contains("Esc")
                || (show_globals && globals.contains(&Some((*key, *desc))))
            {
                continue;
            }
            expected.push(((*key).to_owned(), (*desc).to_owned()));
        }
        if let Some((key, desc)) = escape {
            expected.push(((*key).to_owned(), (*desc).to_owned()));
        }
        if show_globals {
            expected.extend(
                globals
                    .into_iter()
                    .flatten()
                    .map(|(key, desc)| (key.into(), desc.into())),
            );
        }
        expected.push(("F1".into(), "help".into()));
        expected
    }

    fn assert_footer_exact(app: &mut App, label: &str, hints: Hints) {
        let footer = footer_line(app, 400, 40);
        let detail = app.footer_help().detail.replace('\n', " · ");
        let mut terminal = Terminal::new(TestBackend::new(400, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        if !detail.is_empty() {
            let message = app.footer_message_rect;
            let rendered: String = (message.x..message.right())
                .map(|x| terminal.backend().buffer()[(x, 39)].symbol())
                .collect();
            assert_eq!(
                rendered.trim_end(),
                fit(&detail, message.width.saturating_sub(1) as usize),
                "{label}: focused control explanation"
            );
        }
        assert_eq!(
            app.footer_hints(),
            hints,
            "{label}: active footer hints do not belong to the expected focus"
        );
        let rendered = rendered_footer_hints(app, 400, 40);
        let expected = expected_rendered_hints(app, hints);
        assert_eq!(
            rendered, expected,
            "{label}: rendered footer hints differ; rendered={rendered:?}, expected={expected:?}, line={footer:?}"
        );
    }

    fn assert_footer_matches_focus(app: &mut App, label: &str) {
        // A wide test surface keeps every applicable hint visible. The footer
        // still goes through the production budget and ordering code.
        let footer = footer_line(app, 400, 40);
        assert!(
            app.modal.is_none(),
            "modal footer must be checked by the modal-specific test: {label}"
        );
        let expected = expected_footer_hints(app);
        let rendered = rendered_footer_hints(app, 400, 40);
        assert_eq!(
            rendered, expected,
            "{label}: footer hints do not match the focused panel; rendered={rendered:?}, expected={expected:?}, line={footer:?}"
        );
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn left_click(app: &mut App, column: u16, row: u16) {
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn add_footer_fixture_variants(root: &skills::ops::DownloadDir, app: &mut App) {
        let library = app.ws.root.clone();
        let agent = root.path().join("agent");
        // A malformed root skill gives Health a root issue row. The remaining
        // entries exercise all agent repair states without touching any user
        // path: every directory belongs to this DownloadDir fixture.
        std::fs::create_dir_all(library.join("invalid-root")).unwrap();
        std::fs::write(library.join("invalid-root/SKILL.md"), "not frontmatter").unwrap();
        std::fs::create_dir_all(library.join("shadow")).unwrap();
        std::fs::write(
            library.join("shadow/SKILL.md"),
            "---\nname: shadow\ndescription: shadow\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(library.join("shadow-diff")).unwrap();
        std::fs::write(
            library.join("shadow-diff/SKILL.md"),
            "---\nname: shadow-diff\ndescription: shadow\n---\nRoot",
        )
        .unwrap();
        std::fs::create_dir_all(agent.join("shadow")).unwrap();
        std::fs::write(
            agent.join("shadow/SKILL.md"),
            "---\nname: shadow\ndescription: shadow\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(agent.join("shadow-diff")).unwrap();
        std::fs::write(
            agent.join("shadow-diff/SKILL.md"),
            "---\nname: shadow-diff\ndescription: shadow\n---\nAgent copy",
        )
        .unwrap();
        std::fs::create_dir_all(agent.join("agent-only")).unwrap();
        std::fs::write(
            agent.join("agent-only/SKILL.md"),
            "---\nname: agent-only\ndescription: only agent\n---\nBody",
        )
        .unwrap();
        let foreign = root.path().join("foreign-target");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(
            foreign.join("SKILL.md"),
            "---\nname: foreign\ndescription: foreign\n---\nBody",
        )
        .unwrap();
        std::os::unix::fs::symlink(&foreign, agent.join("foreign")).unwrap();

        app.ws.config.tags.push(TagConfig {
            name: "personal".into(),
            skills: vec!["sample".into()],
            color: None,
            description: None,
        });
        app.snap = skills::reconcile::scan(&app.ws.root, &app.ws.config).unwrap();
        app.on_snapshot();
    }

    #[test]
    fn page_overlays_keep_keyboard_hints_when_mouse_crosses_background_panels() {
        let (_root, mut app) = interactive_app();
        // Router reads raw files in its own reader, not the shared preview.
        for tab in Tab::ALL.into_iter().filter(|tab| *tab != Tab::Router) {
            app.apply(Action::SwitchTab(tab));
            app.enter_page();
            draw_app(&mut app, 140, 40);
            key(&mut app, KeyCode::Char('/'));
            let overlay = app
                .active_view_mut()
                .preview_overlay()
                .expect("page preview");
            overlay.open("sample".into());
            draw_app(&mut app, 140, 40);
            assert!(app.active_view().overlay_open(), "{tab:?}");
            app.handle(Msg::Paste("PASTE-MUST-NOT-REACH-BACKGROUND".into()));
            key(&mut app, KeyCode::Left);
            assert!(app.footer_hints().contains(&("↑↓/j/k", "files")), "{tab:?}");
            for kind in [MouseEventKind::Moved, MouseEventKind::ScrollDown] {
                app.handle(Msg::Mouse(MouseEvent {
                    kind,
                    column: 2,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }));
                assert_eq!(app.tab, tab);
                assert!(app.active_view().overlay_open());
                assert!(app.context_menu.is_none());
            }
            key(&mut app, KeyCode::Right);
            assert!(app.footer_hints().contains(&("↑↓/j/k", "scroll content")));
            key(&mut app, KeyCode::Left);
            assert!(app.footer_hints().contains(&("↑↓/j/k", "files")));
            // The first click on a background tab dismisses the preview only.
            let other = app
                .tab_rects
                .iter()
                .find(|(_, candidate)| *candidate != tab)
                .unwrap()
                .0;
            left_click(&mut app, other.x, other.y);
            assert_eq!(app.tab, tab);
            assert!(!app.active_view().overlay_open());
            assert!(app.modal.is_none());
            assert!(!draw_app(&mut app, 140, 40).contains("PASTE-MUST-NOT"));
        }
    }

    #[test]
    fn outside_mouse_press_closes_top_overlay_without_background_activation() {
        let (_root, mut app) = interactive_app();
        app.enter_page();
        let event = |kind| MouseEvent {
            kind,
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            app.modal = Some(Modal::message("Content", vec!["keep open".into()]));
            draw_app(&mut app, 140, 40);
            let Some(Modal::Message { rect, .. }) = app.modal.as_ref() else {
                unreachable!()
            };
            let inside = MouseEvent {
                column: rect.x + 1,
                row: rect.y + 1,
                ..event(MouseEventKind::Down(button))
            };
            app.handle(Msg::Mouse(inside));
            assert!(app.modal.is_some());
            app.handle(Msg::Mouse(event(MouseEventKind::ScrollDown)));
            assert!(matches!(app.modal, Some(Modal::Message { scroll: 0, .. })));
            app.handle(Msg::Mouse(event(MouseEventKind::Down(button))));
            assert!(app.modal.is_none());
            assert_eq!(app.tab, Tab::Search);
            assert!(app.context_menu.is_none());

            app.modal = Some(Modal::Message {
                kind: MessageKind::Normal,
                title: "Child".into(),
                lines: vec!["content".into()],
                scroll: 0,
                rect: Rect::default(),
                return_to: Some(Box::new(Modal::help())),
            });
            draw_app(&mut app, 140, 40);
            app.handle(Msg::Mouse(event(MouseEventKind::Down(button))));
            assert!(matches!(app.modal, Some(Modal::Help { .. })));
            app.modal = None;

            app.search.preview_overlay().unwrap().open("sample".into());
            draw_app(&mut app, 140, 40);
            app.handle(Msg::Mouse(event(MouseEventKind::ScrollDown)));
            assert!(app.active_view().overlay_open());
            app.handle(Msg::Mouse(event(MouseEventKind::Down(button))));
            assert!(!app.active_view().overlay_open());
            assert_eq!(app.tab, Tab::Search);
            assert!(app.context_menu.is_none());

            let ctx = Ctx {
                ws: &app.ws,
                snap: &app.snap,
                settings: &app.settings,
            };
            app.modal = Some(Modal::batch_presets(vec!["sample".into()], &ctx));
            app.batch_running = true;
            app.batch_modal_owned = true;
            draw_app(&mut app, 140, 40);
            app.handle(Msg::Mouse(event(MouseEventKind::Down(button))));
            assert!(matches!(app.modal, Some(Modal::Batch(_))));
            app.batch_running = false;
            app.batch_modal_owned = false;
            app.modal = None;
        }
    }

    #[test]
    fn mouse_commands_dispatch_once_and_completion_consumes_background_press() {
        let (_root, mut app) = interactive_app();
        app.enter_page();
        key(&mut app, KeyCode::Char('/'));
        app.handle(Msg::Paste("tag:".into()));
        draw_app(&mut app, 140, 40);
        assert!(app.active_view().mouse_overlay_open());
        for kind in [MouseEventKind::ScrollDown, MouseEventKind::Moved] {
            app.handle(Msg::Mouse(MouseEvent {
                kind,
                column: 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(app.active_view().mouse_overlay_open());
            assert_eq!(app.tab, Tab::Search);
        }
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.active_view().mouse_overlay_open());
        assert!(app.context_menu.is_none());
        assert_eq!(app.tab, Tab::Search);

        let mut palette = CommandPalette::default();
        palette.paste("tags").unwrap();
        app.command_palette = Some(palette);
        draw_app(&mut app, 140, 40);
        let rect = app.command_palette.as_ref().unwrap().mouse_row_for_test();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        };
        let actions = app.on_mouse(click);
        assert!(app.command_palette.is_none());
        assert!(matches!(
            actions.as_slice(),
            [Action::OpenModal(modal)] if matches!(modal.as_ref(), Modal::ConfirmWrite { title, .. } if title == "Settings · Tags")
        ));
        assert!(!app.on_mouse(click).iter().any(|action| {
            matches!(action, Action::OpenModal(modal) if matches!(modal.as_ref(), Modal::ConfirmWrite { title, .. } if title == "Settings · Tags"))
        }));
    }

    #[test]
    fn picker_buttons_and_project_input_advertise_only_their_own_actions() {
        let (_root, mut app) = interactive_app();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::DeployTargets(Box::new(
            crate::tui::deploy_picker::DeployPicker::new(vec!["sample".into()], &ctx),
        )));
        key(&mut app, KeyCode::Char('p'));
        assert!(app.footer_hints().contains(&("type", "project path")));
        key(&mut app, KeyCode::Esc);
        assert!(app.modal.is_some(), "Esc stops editing without closing");
        key(&mut app, KeyCode::Tab);
        assert!(app.footer_hints().contains(&("←→", "buttons")));
        assert!(!app.footer_hints().contains(&("p", "project path")));
        key(&mut app, KeyCode::Right);
        assert!(matches!(&app.modal, Some(Modal::DeployTargets(_))));
        key(&mut app, KeyCode::Enter);
        assert!(
            app.modal.is_none(),
            "the focused Cancel button receives Enter"
        );
    }

    #[test]
    fn filter_escape_and_resolve_cancel_match_the_advertised_actions() {
        let (_root, mut app) = interactive_app();
        app.enter_page();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::preset_members("Office", &ctx));
        key(&mut app, KeyCode::Char('/'));
        app.handle(Msg::Paste("sample".into()));
        assert!(app.footer_hints().contains(&("Esc", "clear/results")));
        key(&mut app, KeyCode::Esc);
        assert!(app.footer_hints().contains(&("Esc", "clear/results")));
        key(&mut app, KeyCode::Esc);
        assert!(app.footer_hints().contains(&("Enter/Space", "toggle")));
        assert!(app.modal.is_some());

        app.modal = Some(Modal::Resolve {
            prepared: None,
            files: vec![],
            list: Default::default(),
            default_take: skills::ops::update::Take::Local,
            btn: 0,
            btn_rects: vec![],
            rect: Rect::default(),
        });
        key(&mut app, KeyCode::Right);
        assert!(app.footer_hints().contains(&("Enter", "cancel")));
        key(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none());
    }

    #[test]
    fn footer_shortcuts_follow_focus_across_all_pages_on_isolated_fixture() {
        let (root, mut app) = interactive_app();
        add_footer_fixture_variants(&root, &mut app);

        // Library: input, result list, preview and multi-select each own a
        // distinct footer. Esc then walks back through the same hierarchy.
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "search list",
            &[
                ("Enter", "preview"),
                ("Esc/q", "clear/back"),
                ("Ctrl+←/→", "fold / unfold all"),
                ("m", "multi-select"),
                ("a", "actions"),
                ("/", "search"),
                ("d", "deploy"),
                ("v", "layout"),
                ("F2", "view"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "search input",
            &[
                ("Enter/↓", "results"),
                ("↑", "tabs"),
                ("Esc", "clear/results"),
                ("F2", "view"),
            ],
        );
        // A completion popup is a third input surface: it keeps input focus,
        // but replaces the normal input hints until it is accepted or closed.
        for c in "status:loc".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        assert_footer_exact(
            &mut app,
            "search completion popup",
            &[
                ("↑↓", "suggestions"),
                ("Enter", "complete"),
                ("Esc", "close suggestions"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "search completion after moving suggestion",
            &[
                ("↑↓", "suggestions"),
                ("Enter", "complete"),
                ("Esc", "close suggestions"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        assert_footer_exact(
            &mut app,
            "search input after closing completion",
            &[
                ("Enter/↓", "results"),
                ("↑", "tabs"),
                ("Esc", "clear/results"),
                ("F2", "view"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_footer_matches_focus(&mut app, "search list after input");
        key(&mut app, KeyCode::Home);
        key(&mut app, KeyCode::Down); // first skill below the first group header
        key(&mut app, KeyCode::Enter);
        let preview_footer = footer_line(&mut app, 400, 40);
        assert!(
            preview_footer.contains("scroll"),
            "search preview: {preview_footer:?}"
        );
        assert_footer_exact(
            &mut app,
            "search preview",
            &[
                ("↑↓/j/k", "scroll content"),
                ("←/Tab", "files"),
                ("r", "raw / copy"),
                ("PgUp/PgDn", "page"),
                ("Home/End", "top/bottom"),
                ("e", "details"),
                ("Esc/q", "close"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('m'));
        assert_footer_exact(
            &mut app,
            "search multi list",
            &[
                ("Space", "select"),
                ("Ctrl+A", "select all results"),
                ("Ctrl+←/→", "fold / unfold all"),
                ("a", "actions"),
                ("/", "filter"),
                ("Enter", "preview"),
                ("Esc", "cancel selection"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "search multi input",
            &[("Enter/↓", "results"), ("Esc", "clear/results")],
        );
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "search multi list after input");
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "search list after cancelling multi");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, AppFocus::Tabs);
        assert_footer_exact(
            &mut app,
            "tab strip after search",
            &[
                ("←→/Tab", "tabs"),
                ("Enter/↓", "enter"),
                (":", "commands"),
                ("Esc/q", "quit"),
            ],
        );

        // Tags: the left filter, member panel, member preview and tag prompts.
        app.apply(Action::SwitchTab(Tab::Tags));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "tags root",
            &[
                ("↑↓/j/k", "select"),
                ("a", "actions"),
                ("c", "create"),
                ("x", "delete tag"),
                ("Enter/→", "skills"),
                ("/", "filter"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "tags filter",
            &[("Enter/↓", "tags"), ("Esc", "clear filter")],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Enter);
        assert_footer_exact(
            &mut app,
            "tags members",
            &[
                ("Enter", "preview"),
                ("Esc/q", "clear/back"),
                ("m", "multi-select"),
                ("a", "actions"),
                ("/", "search"),
                ("v", "layout"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_matches_focus(&mut app, "tags member filter");
        key(&mut app, KeyCode::Down);
        assert_footer_matches_focus(&mut app, "tags member list");
        key(&mut app, KeyCode::Enter);
        assert_footer_matches_focus(&mut app, "tags member preview");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "tags root after members");
        key(&mut app, KeyCode::Char('m'));
        assert_footer_exact(
            &mut app,
            "tags merge prompt",
            &[
                ("↑↓", "target"),
                ("Enter", "merge"),
                ("type", "filter"),
                ("Esc", "cancel"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('C'));
        assert_footer_exact(
            &mut app,
            "tags colour prompt",
            &[
                ("↑↓", "colour"),
                ("Enter", "apply"),
                ("type", "name / #rrggbb"),
                ("Esc", "cancel"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "tags root after prompts");

        // Presets: colour, matrix and the embedded member panel.
        app.apply(Action::SwitchTab(Tab::Presets));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "presets root",
            &[
                ("↑↓/j/k", "select"),
                ("a", "actions"),
                ("b", "deploy / bundle"),
                ("c", "create"),
                ("x", "delete preset"),
                ("Enter/→", "members"),
                ("/", "filter"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Char('C'));
        assert_footer_matches_focus(&mut app, "presets colour prompt");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('M'));
        assert_footer_exact(
            &mut app,
            "presets matrix",
            &[
                ("↑↓←→", "cell"),
                ("Enter/Space", "toggle"),
                ("A", "toggle row"),
                ("Esc", "close"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Enter);
        assert_footer_exact(
            &mut app,
            "preset members",
            &[
                ("/", "filter skills"),
                ("m", "multi-select"),
                ("a", "actions"),
                ("x", "remove from preset"),
                ("Enter", "preview"),
                ("←", "presets"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_matches_focus(&mut app, "preset member filter");
        key(&mut app, KeyCode::Down);
        assert_footer_matches_focus(&mut app, "preset member list");
        key(&mut app, KeyCode::Enter);
        assert_footer_matches_focus(&mut app, "preset member preview");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "presets root after members");

        // Repositories: source filter and the shared skill panel.
        app.apply(Action::SwitchTab(Tab::Repos));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "repos root",
            &[
                ("↑↓", "sources"),
                ("Enter/→", "skills"),
                ("a", "actions"),
                ("f", "refresh source"),
                ("u", "check"),
                ("i", "install more"),
                ("x", "remove source"),
                ("/", "filter sources"),
                ("Esc/q", "clear/back"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "repos filter",
            &[("Enter/↓", "sources"), ("Esc", "clear filter")],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Enter);
        assert_footer_matches_focus(&mut app, "repo skills");
        key(&mut app, KeyCode::Char('/'));
        assert_footer_matches_focus(&mut app, "repo skill filter");
        key(&mut app, KeyCode::Down);
        assert_footer_matches_focus(&mut app, "repo skill list");
        key(&mut app, KeyCode::Enter);
        assert_footer_matches_focus(&mut app, "repo skill preview");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "repos root after skills");

        // Agents: selector, scopes, quick groups, group filters, skill search,
        // repair-specific rows and preview. The fixture contains linked,
        // broken, shadow, foreign and agent-only entries.
        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "agents selector",
            &[
                ("←→", "pick agent"),
                ("F2", "view"),
                ("↓/Enter", "scopes"),
                ("[ ]", "agent"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "agents scopes",
            &[
                ("←→", "scope"),
                ("F2", "view"),
                ("↑", "agents"),
                ("↓/Enter", "groups / skills"),
                ("[ ]", "agent"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "agents groups",
            &[
                ("↑↓←→", "group"),
                ("[ ]", "agent"),
                ("F2", "view"),
                ("Enter", "install/uninstall / expand"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "agents skill filter",
            &[
                ("↑", "groups / scope"),
                ("F2", "view"),
                ("Enter/↓", "filters/results"),
                ("Esc", "clear/results"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Up);
        assert_footer_exact(
            &mut app,
            "agents group filters",
            &[
                ("Enter/Space", "collapse / expand"),
                ("←/→", "collapse / expand"),
                ("↑↓", "navigate"),
                ("Ctrl+←/→", "fold / unfold all"),
                ("F2", "view"),
                ("v", "layout"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "agents linked entry",
            &[
                ("↑↓←→", "skill · ↑ first row: filters/search"),
                ("/", "filter skills"),
                ("i", "install"),
                ("x", "uninstall"),
                ("m", "multi-uninstall"),
                ("Enter", "preview"),
                ("v", "layout"),
                ("F2", "view"),
                ("Ctrl+←/→", "fold / unfold all"),
                ("[ ]", "agent"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_matches_focus(&mut app, "agents broken entry");
        key(&mut app, KeyCode::Enter);
        assert!(
            app.modal.is_none(),
            "opening an entry should use the inline preview"
        );
        assert_footer_matches_focus(&mut app, "agents broken preview");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('['));
        assert_footer_matches_focus(&mut app, "agents after scope switch");

        // Health: filtering, the first issue row, and returning to the tabs.
        app.apply(Action::SwitchTab(Tab::Health));
        app.enter_page();
        assert_footer_exact(
            &mut app,
            "health issue",
            &[
                ("Enter", "open"),
                ("x", "discard invalid"),
                ("/", "filter"),
                ("c", "check updates"),
                ("Esc/q", "clear/back"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "health filter",
            &[("Enter/↓", "issues"), ("Esc", "clear filter")],
        );
        key(&mut app, KeyCode::Esc);
        assert_footer_matches_focus(&mut app, "health issue after filter");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, AppFocus::Tabs);
        assert_footer_matches_focus(&mut app, "tab strip after health");
    }

    #[test]
    fn footer_shortcuts_follow_mouse_focus_and_wheel_scrolling() {
        let (root, mut app) = interactive_app();
        add_footer_fixture_variants(&root, &mut app);
        let width = 400;
        let height = 40;

        // Search input/list and the list scrollbar are separate mouse targets.
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        draw_app(&mut app, width, height);
        let body = app.body;
        left_click(&mut app, body.x + 2, body.y + 1);
        assert!(app.search.input_focused());
        assert_footer_matches_focus(&mut app, "mouse search input");
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: body.x + 2,
            row: body.y + 6,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.search.input_focused());
        assert_footer_matches_focus(&mut app, "mouse search list after input wheel");
        left_click(&mut app, body.x + 2, body.y + 6);
        assert!(!app.search.input_focused());
        assert_footer_matches_focus(&mut app, "mouse search list");
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: body.x + 2,
            row: body.y + 6,
            modifiers: KeyModifiers::NONE,
        }));
        assert_footer_matches_focus(&mut app, "mouse search list after wheel");

        // The split pages move focus to the right panel when its cards are
        // clicked; the same click also keeps the panel's footer active.
        for (tab, label) in [
            (Tab::Tags, "tags"),
            (Tab::Presets, "presets"),
            (Tab::Repos, "repos"),
        ] {
            app.apply(Action::SwitchTab(tab));
            app.enter_page();
            draw_app(&mut app, width, height);
            let body = app.body;
            left_click(&mut app, body.x + 2, body.y + 1);
            assert!(match tab {
                Tab::Tags => app.tags.input_focused(),
                Tab::Presets => app.presets.input_focused(),
                Tab::Repos => app.repos.input_focused(),
                _ => unreachable!(),
            });
            assert_footer_matches_focus(&mut app, &format!("mouse {label} filter"));
            // A wheel event transfers focus just like a click. This catches
            // stale parent focus when entering the embedded skill panel.
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: body.x + 220,
                row: body.y + 10,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(!match tab {
                Tab::Tags => app.tags.input_focused(),
                Tab::Presets => app.presets.input_focused(),
                Tab::Repos => app.repos.input_focused(),
                _ => unreachable!(),
            });
            assert_footer_matches_focus(
                &mut app,
                &format!("mouse {label} skill wheel from filter"),
            );
            left_click(&mut app, body.x + 2, body.y + 6);
            assert!(!match tab {
                Tab::Tags => app.tags.input_focused(),
                Tab::Presets => app.presets.input_focused(),
                Tab::Repos => app.repos.input_focused(),
                _ => unreachable!(),
            });
            left_click(&mut app, body.x + 220, body.y + 6);
            assert_footer_matches_focus(&mut app, &format!("mouse {label} skill panel"));
            left_click(&mut app, body.x + 2, body.y + 1);
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: body.x + 2,
                row: body.y + 6,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(!match tab {
                Tab::Tags => app.tags.input_focused(),
                Tab::Presets => app.presets.input_focused(),
                Tab::Repos => app.repos.input_focused(),
                _ => unreachable!(),
            });
            assert_footer_matches_focus(&mut app, &format!("mouse {label} skill wheel"));
            if tab == Tab::Repos {
                // Repositories have a scrollable details band above skills;
                // it owns the source footer when selected by the mouse.
                left_click(&mut app, body.x + 220, body.y + 2);
                assert_footer_matches_focus(&mut app, "mouse repos details");
            }
        }

        // Agents has stacked selector/scope/group/entry bands. Mouse clicks
        // land on the same owner that keyboard navigation reaches.
        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        draw_app(&mut app, width, height);
        let body = app.body;
        left_click(&mut app, body.x + 2, body.y + 1);
        assert_footer_matches_focus(&mut app, "mouse agents selector");
        left_click(&mut app, body.x + 2, body.y + 7);
        assert_footer_matches_focus(&mut app, "mouse agents scope");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        draw_app(&mut app, width, height);
        let body = app.body;
        left_click(&mut app, body.x + 220, body.bottom().saturating_sub(3));
        assert_footer_matches_focus(&mut app, "mouse agents entries");
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: body.x + 220,
            row: body.bottom().saturating_sub(3),
            modifiers: KeyModifiers::NONE,
        }));
        assert_footer_matches_focus(&mut app, "mouse agents entries wheel");

        // Health's issue list and filter are independent focus owners.
        app.apply(Action::SwitchTab(Tab::Health));
        app.enter_page();
        draw_app(&mut app, width, height);
        let body = app.body;
        left_click(&mut app, body.x + 2, body.y + 1);
        assert!(app.health.input_focused());
        assert_footer_matches_focus(&mut app, "mouse health filter");
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: body.right().saturating_sub(2),
            row: body.y + 6,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.health.input_focused());
        assert_footer_matches_focus(&mut app, "mouse health detail wheel from filter");
        left_click(&mut app, body.x + 2, body.y + 1);
        assert!(app.health.input_focused());
        for row in body.y..body.bottom() {
            left_click(&mut app, body.x + 2, row);
            if !app.health.input_focused() {
                break;
            }
        }
        assert!(!app.health.input_focused());
        assert_footer_matches_focus(&mut app, "mouse health issues");
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: body.x + 2,
            row: body.bottom().saturating_sub(1),
            modifiers: KeyModifiers::NONE,
        }));
        assert_footer_matches_focus(&mut app, "mouse health issues wheel");
    }

    #[test]
    fn footer_hides_tag_action_and_remains_safe_in_narrow_layouts() {
        let (_root, mut app) = interactive_app();
        // This is a session-only setting: the fixture config on disk remains
        // unchanged while the footer exercises the reduced tab set.
        app.settings.tags_enabled = false;
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        key(&mut app, KeyCode::Char('m'));
        let footer = footer_line(&mut app, 40, 12);
        assert!(!footer.contains("t tags"), "hidden tags action: {footer:?}");

        for tab in [
            Tab::Search,
            Tab::Presets,
            Tab::Agents,
            Tab::Repos,
            Tab::Health,
        ] {
            app.apply(Action::SwitchTab(tab));
            app.enter_page();
            let footer = footer_line(&mut app, 40, 12);
            assert_eq!(footer.chars().count(), 40, "narrow footer {tab:?}");
        }
    }

    #[test]
    fn footer_switches_to_modal_and_quit_popup_controls_without_page_hints() {
        let (_root, mut app) = interactive_app();

        app.modal = Some(Modal::help());
        assert_footer_exact(
            &mut app,
            "help modal",
            &[("↑↓", "scroll"), ("PgUp/PgDn", "page"), ("Esc", "close")],
        );

        app.modal = Some(Modal::message("status", vec!["line".into()]));
        assert_footer_exact(
            &mut app,
            "message modal",
            &[("↑↓", "scroll"), ("PgUp/PgDn", "page"), ("Esc", "close")],
        );

        app.modal = Some(Modal::Message {
            kind: MessageKind::Normal,
            title: "status".into(),
            lines: vec!["line".into()],
            scroll: 0,
            return_to: Some(Box::new(Modal::help())),
            rect: Rect::default(),
        });
        assert_footer_exact(
            &mut app,
            "message modal returning to selection",
            &[
                ("↑↓", "scroll"),
                ("PgUp/PgDn", "page"),
                ("Esc", "back to selection"),
            ],
        );

        app.modal = Some(Modal::new_preset());
        assert_footer_exact(
            &mut app,
            "input save modal",
            &[("Enter", "save"), ("Esc", "cancel")],
        );
        app.modal = Some(Modal::install());
        assert_footer_exact(
            &mut app,
            "input install modal",
            &[("Enter", "discover"), ("Esc", "cancel")],
        );

        let link = skills::ops::deploy::Action::Link {
            agent: "sample-agent".into(),
            skill: "sample".into(),
            path: app.ws.root.join("agent/sample"),
            target: app.ws.root.join("sample"),
        };
        app.modal = Some(Modal::confirm("confirm".into(), vec![link]));
        assert_footer_exact(
            &mut app,
            "confirm apply focused",
            &[("Enter/y", "apply"), ("Esc/n", "cancel"), ("←→", "buttons")],
        );
        key(&mut app, KeyCode::Right);
        assert_footer_exact(
            &mut app,
            "confirm cancel focused",
            &[("Enter/Esc/n", "cancel"), ("y", "apply"), ("←→", "buttons")],
        );

        app.modal = Some(Modal::confirm_write(
            "write".into(),
            vec!["write".into()],
            Box::new(|_| Ok("done".into())),
        ));
        assert_footer_exact(
            &mut app,
            "destructive write cancel focused",
            &[("Enter/Esc/n", "cancel"), ("y", "apply"), ("←→", "buttons")],
        );
        key(&mut app, KeyCode::Left);
        assert_footer_exact(
            &mut app,
            "destructive write apply focused",
            &[("Enter/y", "apply"), ("Esc/n", "cancel"), ("←→", "buttons")],
        );

        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::repositories(&ctx));
        assert_footer_exact(
            &mut app,
            "repository picker input",
            &[
                ("type", "filter"),
                ("↓", "list"),
                ("Enter", "browse"),
                ("Esc", "close"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "repository picker list",
            &[
                ("Enter", "browse"),
                ("u", "check repo"),
                ("U", "update repo"),
                ("↑↓", "move"),
                ("/", "filter"),
                ("Esc", "close"),
            ],
        );
        key(&mut app, KeyCode::Char('/'));
        assert_footer_exact(
            &mut app,
            "repository picker input after list",
            &[
                ("type", "filter"),
                ("↓", "list"),
                ("Enter", "browse"),
                ("Esc", "close"),
            ],
        );

        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::preset_members("Office", &ctx));
        assert_footer_exact(
            &mut app,
            "preset skill picker list",
            &[
                ("Enter/Space", "toggle"),
                ("Ctrl+A", "select all results"),
                ("/", "filter"),
                ("o", "preview"),
                ("Tab", "apply / cancel"),
                ("Esc", "cancel"),
            ],
        );
        key(&mut app, KeyCode::Tab);
        assert_footer_exact(
            &mut app,
            "preset skill picker apply button",
            &[
                ("←→", "buttons"),
                ("Enter/Space", "activate"),
                ("↑", "content"),
                ("Tab/Shift+Tab", "next / previous"),
                ("Esc", "back/cancel"),
            ],
        );
        key(&mut app, KeyCode::Tab);
        assert_footer_exact(
            &mut app,
            "preset skill picker cancel button",
            &[
                ("←→", "buttons"),
                ("Enter/Space", "activate"),
                ("↑", "content"),
                ("Tab/Shift+Tab", "next / previous"),
                ("Esc", "back/cancel"),
            ],
        );
        key(&mut app, KeyCode::Up);
        assert_footer_exact(
            &mut app,
            "preset skill picker list after button",
            &[
                ("Enter/Space", "toggle"),
                ("Ctrl+A", "select all results"),
                ("/", "filter"),
                ("o", "preview"),
                ("Tab", "apply / cancel"),
                ("Esc", "cancel"),
            ],
        );
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::batch_deploy(vec!["sample".into()], &ctx));
        assert_footer_exact(
            &mut app,
            "deployment target modal",
            &[
                ("Enter", "open"),
                ("u", "undeploy"),
                ("p", "project path"),
                ("a", "advanced"),
                ("Esc", "back"),
            ],
        );
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        app.modal = Some(Modal::batch_tags(vec!["sample".into()], &ctx));
        assert_footer_exact(
            &mut app,
            "batch tag modal",
            &[
                ("Enter", "add / create"),
                ("↑↓", "choose"),
                ("Tab", "complete"),
                ("Backspace", "select last · again removes"),
                ("Esc", "done"),
            ],
        );

        app.batch_running = true;
        app.batch_modal_owned = true;
        assert_footer_exact(&mut app, "busy batch modal", &[("…", "saving changes")]);
        app.batch_running = false;
        app.batch_modal_owned = false;

        let pending = skills::ops::name_choices::Pending {
            changes: vec![],
            groups: vec![skills::ops::name_choices::Group {
                name: "sample".into(),
                directory: app.ws.root.join("agent"),
                candidates: vec![skills::ops::name_choices::Candidate {
                    key: Some("sample".into()),
                    path: app.ws.root.join("agent/sample"),
                    archive_hash: None,
                }],
            }],
        };
        app.modal = Some(Modal::DeploymentChoices(Box::new(
            crate::tui::name_choices::NameChoices::new(pending),
        )));
        assert_footer_exact(
            &mut app,
            "name conflict modal",
            &[
                ("↑↓", "option"),
                ("Enter/Space", "choose"),
                ("←→", "conflict"),
                ("Tab/Shift+Tab", "list / buttons"),
                ("Esc", "cancel"),
            ],
        );

        app.modal = None;
        app.quit_prompt = Some(QuitPrompt::default());
        assert_footer_exact(
            &mut app,
            "quit confirmation popup",
            &[("←→", "buttons"), ("Enter", "confirm"), ("Esc/q", "cancel")],
        );
        let footer = footer_line(&mut app, 400, 40);
        assert!(
            !footer.contains("Ctrl-G help"),
            "quit popup must not expose help: {footer:?}"
        );
        assert!(
            footer.contains("←→ buttons") && footer.contains("Enter confirm"),
            "quit popup must expose only its controls: {footer:?}"
        );
    }

    #[test]
    fn context_menu_owns_app_footer_including_disabled_reasons() {
        let (_root, mut app) = interactive_app();
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        open_first_menu(&mut app, 140, 35);
        assert_footer_exact(
            &mut app,
            "context menu",
            &[("↑↓", "choose"), ("Enter", "run"), ("Esc", "close")],
        );
        let menu_footer = footer_line(&mut app, 140, 35);
        assert!(!menu_footer.contains("Ctrl-G") && !menu_footer.contains("preview"));

        draw_app(&mut app, 140, 35);
        let request = app.context_menu.as_ref().unwrap().request.clone();
        let Some(disabled) = request.items.iter().find(|item| item.disabled.is_some()) else {
            panic!("fixture should expose a disabled context-menu action");
        };
        let disabled_rect = app
            .context_menu
            .as_ref()
            .unwrap()
            .hit_rect_for(disabled.command)
            .unwrap();
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: disabled_rect.x,
            row: disabled_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_help_at_bottom(&mut app, disabled.disabled.as_deref().unwrap());
        let footer = footer_line(&mut app, 140, 35);
        assert!(footer.contains("↑↓ choose") && footer.contains("Esc close"));
        assert!(!footer.contains("Enter run"));

        let Some(enabled) = request.items.iter().find(|item| item.disabled.is_none()) else {
            panic!("fixture should expose an enabled context-menu action");
        };
        let enabled_rect = app
            .context_menu
            .as_ref()
            .unwrap()
            .hit_rect_for(enabled.command)
            .unwrap();
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: enabled_rect.x,
            row: enabled_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        let enabled_screen = draw_app(&mut app, 140, 35);
        assert!(!enabled_screen.contains("Click or shown keys run"));
        let footer = footer_line(&mut app, 140, 35);
        assert!(footer.contains("↑↓ choose") && footer.contains("Esc close"));
        assert!(!footer.contains("Ctrl-G help"));
    }

    #[test]
    fn popup_footer_remains_visible_on_short_and_fullscreen_modals() {
        let (_root, mut app) = interactive_app();
        for (label, modal) in [
            ("short help", Modal::help()),
            (
                "expanded message",
                Modal::message("status", (0..80).map(|i| format!("line {i}")).collect()),
            ),
        ] {
            app.modal = Some(modal);
            for width in [24, 36, 60, 120] {
                for height in [8, 35] {
                    let footer = footer_line(&mut app, width, height);
                    assert!(
                        footer.contains("Esc close"),
                        "{label} at {width}×{height} must leave an escape control visible: {footer:?}"
                    );
                    assert!(
                        !footer.contains("line "),
                        "modal overwrote footer at {width}×{height}: {footer:?}"
                    );
                    if width == 120 {
                        assert!(
                            footer.contains("↑↓ scroll") && footer.contains("PgUp/PgDn page"),
                            "{label} at {width}×{height} should show all modal controls: {footer:?}"
                        );
                    }
                }
            }
        }

        app.modal = Some(Modal::help());
        assert_eq!(
            footer_line(&mut app, 3, 8),
            "Esc",
            "the smallest useful footer must retain the real escape key"
        );
    }

    #[test]
    fn repository_picker_renders_above_footer_at_short_heights() {
        let (_root, mut app) = interactive_app();
        for width in [24, 120] {
            for height in [8, 12] {
                let ctx = Ctx {
                    ws: &app.ws,
                    snap: &app.snap,
                    settings: &app.settings,
                };
                app.modal = Some(Modal::repositories(&ctx));

                let footer = footer_line(&mut app, width, height);
                assert!(
                    footer.contains("Esc"),
                    "repository picker at {width}×{height} must keep escape visible: {footer:?}"
                );
                assert!(
                    !footer.contains("Demo skills"),
                    "repository picker overwrote the footer at {width}×{height}: {footer:?}"
                );
                if width == 120 {
                    assert!(
                        footer.contains("type filter") && footer.contains("Esc close"),
                        "repository picker at {width}×{height} must expose its filter footer: {footer:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn matrix_and_hidden_group_popups_replace_the_agents_footer() {
        let (_root, mut app) = interactive_app();
        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        key(&mut app, KeyCode::Char('M'));
        assert_footer_exact(
            &mut app,
            "agents matrix popup",
            &[
                ("↑↓←→", "cell"),
                ("Enter/Space", "toggle"),
                ("A", "toggle row"),
                ("Esc", "close"),
            ],
        );
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Right);
        assert_footer_exact(
            &mut app,
            "agents matrix after moving cell",
            &[
                ("↑↓←→", "cell"),
                ("Enter/Space", "toggle"),
                ("A", "toggle row"),
                ("Esc", "close"),
            ],
        );
        key(&mut app, KeyCode::Esc);

        // Add enough in-memory groups to force the compact group strip to use
        // a hidden `+N tags` hit target. These tags live only in the temporary
        // DownloadDir fixture and are never written to the user's config.
        for i in 0..18 {
            app.ws.config.tags.push(TagConfig {
                name: format!("extra-{i}"),
                skills: vec!["sample".into()],
                color: None,
                description: None,
            });
        }
        app.snap = skills::reconcile::scan(&app.ws.root, &app.ws.config).unwrap();
        app.on_snapshot();
        app.enter_page();
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        let width: u16 = 60;
        let height: u16 = 24; // One footer row leaves the original content height.
        let body = Rect::new(0, 1, width, height.saturating_sub(2));
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let Some((column, row)) = (body.y..body.bottom()).find_map(|y| {
            let line: String = (body.x..body.right())
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect();
            if !line.contains('+') || !line.contains("tags") {
                return None;
            }
            (body.x..body.right()).find_map(|x| {
                (terminal.backend().buffer()[(x, y)].symbol() == "+").then_some((x, y))
            })
        }) else {
            panic!("narrow agent fixture should render a hidden group hit");
        };
        left_click(&mut app, column, row);
        assert!(
            app.agents.group_popup_open(),
            "hidden group should open popup"
        );
        assert_footer_exact(
            &mut app,
            "hidden group popup",
            &[
                ("↑↓", "group"),
                ("Enter", "install/uninstall / expand"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Down);
        assert_footer_exact(
            &mut app,
            "hidden group popup after selection",
            &[
                ("↑↓", "group"),
                ("Enter", "install/uninstall / expand"),
                ("Esc/q", "back"),
            ],
        );
        key(&mut app, KeyCode::Esc);
        assert!(!app.agents.group_popup_open());
    }

    #[test]
    fn agents_flat_top_row_up_routes_to_filter_band() {
        let (root, mut app) = interactive_app();
        add_footer_fixture_variants(&root, &mut app);
        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        key(&mut app, KeyCode::F(2));
        key(&mut app, KeyCode::Home); // Grid
        key(&mut app, KeyCode::Right); // Group
        key(&mut app, KeyCode::Home); // Auto
        key(&mut app, KeyCode::Down); // None
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Down); // scopes
        key(&mut app, KeyCode::Down); // groups
        for code in [KeyCode::Up, KeyCode::Char('k')] {
            for column in 0..2 {
                if !app.agents.editing() {
                    key(&mut app, KeyCode::Char('/'));
                }
                key(&mut app, KeyCode::Esc); // entries
                draw_app(&mut app, 120, 36);
                key(&mut app, KeyCode::Home);
                for _ in 0..column {
                    key(&mut app, KeyCode::Right);
                }
                assert!(app.footer_hints().contains(&("Enter", "preview")));
                key(&mut app, code);
                assert_eq!(app.focus, AppFocus::Page);
                assert!(
                    app.footer_hints().contains(&("←→", "filter badge")),
                    "{code:?}, column {column}"
                );
                key(&mut app, KeyCode::Up);
                assert!(app.agents.editing());
            }
        }
    }

    #[test]
    fn agents_view_menu_routes_from_tabs_input_and_page_without_sharing_library_options() {
        use crate::tui::views::search::organization::{GroupMode, SortMode};
        for origin in [AppFocus::Tabs, AppFocus::Page] {
            for close in [KeyCode::Esc, KeyCode::Enter, KeyCode::F(2)] {
                let (_root, mut app) = interactive_app();
                app.apply(Action::SwitchTab(Tab::Agents));
                app.focus = origin;
                draw_app(&mut app, 120, 36);
                let library = app.library_preferences();
                key(&mut app, KeyCode::F(2));
                assert!(app.agents.overlay_open());
                assert!(app.task_ui_blocked());
                assert_eq!(app.focus, origin);
                key(&mut app, KeyCode::End); // Compact applies immediately
                assert_eq!(
                    app.settings.layout_for(LayoutScope::Agents),
                    skills::config::UiLayout::Compact
                );
                key(&mut app, KeyCode::Right); // Group
                key(&mut app, KeyCode::Home); // Auto
                key(&mut app, KeyCode::Down); // None
                key(&mut app, KeyCode::Right); // Sort
                key(&mut app, KeyCode::End); // Path descending (no free text)
                key(&mut app, close);
                assert!(!app.agents.overlay_open());
                assert_eq!(app.focus, origin);
                assert_eq!(app.library_preferences(), library);
                let buffer = draw_app(&mut app, 120, 36);
                let text = buffer;
                assert!(text.contains(" View ") && !text.contains("by preset"));
                app.apply(Action::SwitchTab(Tab::Search));
                let ctx = Ctx {
                    ws: &app.ws,
                    snap: &app.snap,
                    settings: &app.settings,
                };
                let mut changed = app.library_preferences();
                changed.grouping = GroupMode::Tag;
                changed.sorting = SortMode::NameDesc;
                app.search.restore_preferences(&changed, &ctx);
                app.apply(Action::SetLayout {
                    scope: LayoutScope::Library,
                    layout: skills::config::UiLayout::List,
                });
                app.apply(Action::SwitchTab(Tab::Agents));
                assert_eq!(
                    app.settings.layout_for(LayoutScope::Agents),
                    skills::config::UiLayout::Compact
                );
                let buffer = draw_app(&mut app, 120, 36);
                let text = buffer;
                assert!(!text.contains("by tag") && !text.contains("by preset"));
            }
        }
        let (_root, mut app) = interactive_app();
        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        key(&mut app, KeyCode::Down); // scopes
        key(&mut app, KeyCode::Down); // groups
        key(&mut app, KeyCode::Char('/'));
        assert!(app.agents.editing());
        key(&mut app, KeyCode::F(2));
        assert!(app.agents.overlay_open());
        draw_app(&mut app, 120, 36);
        assert!(
            app.footer_hints()
                .iter()
                .any(|(_, text)| text.contains("close"))
        );
        key(&mut app, KeyCode::F(1));
        assert!(app.context_help.is_some());
        key(&mut app, KeyCode::Esc);
        assert!(app.agents.overlay_open());
        let tab = app.tab;
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.agents.overlay_open());
        assert!(app.agents.editing());
        assert_eq!(app.tab, tab);
        assert!(app.context_menu.is_none());
    }

    #[test]
    fn agents_and_health_repair_footers_follow_every_fixture_state() {
        let (root, mut app) = interactive_app();
        add_footer_fixture_variants(&root, &mut app);

        app.apply(Action::SwitchTab(Tab::Agents));
        app.enter_page();
        key(&mut app, KeyCode::Down); // scopes
        key(&mut app, KeyCode::Down); // groups
        key(&mut app, KeyCode::Char('/')); // skill filter
        key(&mut app, KeyCode::Esc); // entries
        key(&mut app, KeyCode::Up); // group filters
        key(&mut app, KeyCode::Down); // first entry
        // Walk every header/card, rather than expanding a header repeatedly.
        key(&mut app, KeyCode::F(2));
        key(&mut app, KeyCode::End); // Compact layout
        key(&mut app, KeyCode::Enter);

        let mut linked = false;
        let mut broken = false;
        let mut relink = false;
        let mut adopt = false;
        let mut no_repair = false;
        for _ in 0..48 {
            assert_footer_matches_focus(&mut app, "agents repair-state row");
            let hints = app.footer_hints();
            linked |= hints
                .iter()
                .any(|(key, desc)| *key == "m" && *desc == "multi-uninstall");
            broken |= hints
                .iter()
                .any(|(key, desc)| *key == "x" && *desc == "remove broken link");
            relink |= hints
                .iter()
                .any(|(key, desc)| *key == "r" && *desc == "relink");
            let ctx = Ctx {
                ws: &app.ws,
                snap: &app.snap,
                settings: &app.settings,
            };
            adopt |= app
                .agents
                .actions_menu(&ctx)
                .is_some_and(|menu| menu.allows(Command::Adopt));
            no_repair |= hints
                .iter()
                .all(|(key, _)| !matches!(*key, "x" | "r" | "a"));
            key(&mut app, KeyCode::Down);
        }
        assert!(linked, "deployed entry should expose multi-uninstall");
        assert!(broken, "broken entry should expose remove broken link");
        assert!(relink, "identical shadow should expose relink");
        assert!(adopt, "agent-only entry should expose adopt");
        assert!(
            no_repair,
            "different shadow must not expose a repair shortcut"
        );

        app.apply(Action::SwitchTab(Tab::Health));
        app.enter_page();
        let mut remove = false;
        let mut relink = false;
        let mut no_direct_repair = false;
        for _ in 0..64 {
            assert_footer_matches_focus(&mut app, "health repair-state row");
            let hints = app.footer_hints();
            assert!(
                hints.iter().all(|(key, _)| *key != "a"),
                "Health must not advertise a as a direct accept/adopt shortcut"
            );
            assert!(
                app.actions_available(),
                "accept/adopt discovery should remain available through App Actions"
            );
            assert!(
                footer_line(&mut app, 400, 40).contains("a actions"),
                "the rendered App footer should expose Actions discovery"
            );
            remove |= hints.iter().any(|(key, _)| *key == "x");
            relink |= hints.iter().any(|(key, _)| *key == "r");
            no_direct_repair |= hints
                .iter()
                .all(|(key, _)| !matches!(*key, "x" | "r" | "U"));
            key(&mut app, KeyCode::Down);
        }
        assert!(remove, "removable Health rows should expose x");
        assert!(relink, "relinkable Health rows should expose r");
        assert!(
            no_direct_repair,
            "rows without a direct repair must not advertise one"
        );
    }

    #[test]
    fn mouse_context_menu_flow_works_for_every_page_on_isolated_fixture() {
        let (_root, mut app) = interactive_app();
        // Router has no skill preview to open; its own test covers its menu.
        for tab in Tab::ALL.into_iter().filter(|tab| *tab != Tab::Router) {
            app.apply(Action::SwitchTab(tab));
            app.enter_page();
            let (_column, _row) = open_first_menu(&mut app, 140, 35);
            let request = app.context_menu.as_ref().unwrap().request.clone();
            match tab {
                Tab::Search | Tab::Tags | Tab::Presets => {
                    assert!(matches!(request.target, Target::Skill(_)));
                }
                Tab::Repos => assert!(matches!(request.target, Target::Skill(_))),
                Tab::Router => unreachable!(),
                Tab::Agents => assert!(matches!(
                    request.target,
                    Target::Entry { ref scope, .. } if scope == "sample-agent"
                )),
                Tab::Health => assert!(matches!(
                    request.target,
                    Target::Entry { ref scope, .. } if scope.is_empty()
                )),
            }
            assert!(!request.items.is_empty());

            // A right click inside the menu is consumed by the menu itself.
            draw_app(&mut app, 140, 35);
            let open_rect = app
                .context_menu
                .as_ref()
                .unwrap()
                .hit_rect_for(Command::Open)
                .unwrap();
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: open_rect.x,
                row: open_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(app.context_menu.is_some());

            if let Some(item) = request.items.iter().find(|item| item.disabled.is_some()) {
                let command = item.command;
                let reason = item.disabled.clone().unwrap();
                let rect = app
                    .context_menu
                    .as_ref()
                    .unwrap()
                    .hit_rect_for(command)
                    .unwrap();
                app.handle(Msg::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: rect.x,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                }));
                let screen = draw_app(&mut app, 140, 35);
                assert!(
                    screen.contains(&reason),
                    "missing disabled reason for {command:?}"
                );
            }

            let (column, row) = outside_menu(&app, 140, 35);
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
            assert!(app.context_menu.is_none());
        }

        // Exercise an actual enabled mouse click through App::handle. Open is
        // side-effect free on disk and closes the menu after opening preview.
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        open_first_menu(&mut app, 140, 35);
        draw_app(&mut app, 140, 35);
        let open_rect = app
            .context_menu
            .as_ref()
            .unwrap()
            .hit_rect_for(Command::Open)
            .unwrap();
        app.handle(Msg::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: open_rect.x,
            row: open_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.context_menu.is_none());
        assert!(app.active_view().overlay_open());
    }

    #[test]
    fn mouse_context_menu_stays_bounded_when_the_terminal_is_small() {
        let (_root, mut app) = interactive_app();
        app.apply(Action::SwitchTab(Tab::Search));
        app.enter_page();
        open_first_menu(&mut app, 80, 12);
        draw_app(&mut app, 80, 12);
        let area = app.context_menu.as_ref().unwrap().menu_area();
        assert!(area.right() <= 80 && area.bottom() <= 11);
        assert!(footer_line(&mut app, 80, 12).contains("Esc close"));
        for _ in 0..20 {
            app.handle(Msg::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: area.x,
                row: area.y,
                modifiers: KeyModifiers::NONE,
            }));
        }
        draw_app(&mut app, 80, 12);
        let area = app.context_menu.as_ref().unwrap().menu_area();
        assert!(area.right() <= 80 && area.bottom() <= 11);
        assert!(footer_line(&mut app, 80, 12).contains("Esc close"));
    }

    #[test]
    fn context_menu_blocks_page_input_and_closes_for_modal_resize_snapshot() {
        let root = skills::ops::DownloadDir::new("context-app").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(root.path())
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new_with_launch_directory(
            Workspace::open(root.path()).unwrap(),
            tx,
            Some(root.path()),
        )
        .unwrap();
        let make = || {
            ContextMenu::new(
                Request {
                    title: "test".into(),
                    detail: "single".into(),
                    target: Target::Skill("test".into()),
                    items: vec![Item::new(
                        Command::Open,
                        "View",
                        KeyCode::Enter,
                        true,
                        "",
                        0,
                    )],
                },
                5,
                5,
            )
        };
        app.search.focus_list();
        app.context_menu = Some(make());
        assert!(app.on_key(KeyEvent::from(KeyCode::Char('4'))).is_empty());
        assert_eq!(app.tab, Tab::Search);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let point = app
            .tab_rects
            .iter()
            .find(|(_, t)| *t == Tab::Agents)
            .unwrap()
            .0;
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: point.x,
            row: point.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.context_menu.is_none());
        assert_eq!(app.tab, Tab::Search);
        app.context_menu = Some(make());
        app.on_snapshot();
        assert!(app.context_menu.is_none());
        app.context_menu = Some(make());
        app.handle(Msg::Resize);
        assert!(app.context_menu.is_none());
        app.context_menu = Some(make());
        app.apply(Action::OpenModal(Box::new(Modal::help())));
        assert!(app.context_menu.is_none());
        assert!(matches!(
            app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
                .as_slice(),
            [Action::Quit]
        ));
    }
}

#[cfg(test)]
mod root_sync_tests {
    use super::*;

    fn app_with_rx() -> (
        skills::ops::DownloadDir,
        App,
        std::sync::mpsc::Receiver<Msg>,
    ) {
        let temp = skills::ops::DownloadDir::new("tui-sync-scope").unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(temp.path())
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let app = App::new(Workspace::open(temp.path()).unwrap(), tx).unwrap();
        (temp, app, rx)
    }

    fn app() -> (skills::ops::DownloadDir, App) {
        let (temp, app, _) = app_with_rx();
        (temp, app)
    }

    fn header(app: &mut App, width: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal.draw(|f| app.draw_header(f, f.area())).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn status(
        changes: usize,
        ahead: usize,
        behind: usize,
        remote_checked: bool,
    ) -> skills::ops::sync::Status {
        skills::ops::sync::Status {
            settings: skills::ops::sync::Settings {
                url: Some("/tmp/remote.git".into()),
                branch: Some("main".into()),
                enabled: true,
            },
            changes: (0..changes).map(|i| format!("?? file-{i}")).collect(),
            ahead,
            behind,
            remote_checked,
            local_revision: Some("local".into()),
            remote_revision: Some("remote".into()),
            worktree: Some(skills::ops::sync::WorktreeSnapshot {
                head: Some("local".into()),
                tree: format!("tree-{changes}"),
                has_local_changes: changes > 0,
            }),
        }
    }

    fn ready_app() -> (skills::ops::DownloadDir, App) {
        let (temp, mut app) = app();
        app.sync.set_probing(false);
        let probe = app.sync.request_probe(false, ProbeReason::Startup).unwrap();
        app.sync.finish_probe(probe.id, Ok(status(0, 1, 0, false)));
        assert!(app.sync.pending());
        (temp, app)
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn successful_dry_run(app: &mut App) {
        app.tasks_running = 1;
        app.handle(Msg::Task(
            1,
            Box::new(TaskOutput::Sync(
                super::super::sync_picker::Request {
                    mode: skills::ops::sync::Mode::Sync,
                    dry_run: true,
                },
                Ok(skills::ops::sync::Report::default()),
            )),
        ));
    }

    #[test]
    fn manual_sync_preview_blocks_ready_automatic_sync() {
        let (_temp, mut app) = ready_app();
        app.settings.sync.tui_idle_window = std::time::Duration::ZERO;

        successful_dry_run(&mut app);

        assert!(matches!(app.modal, Some(Modal::Sync(_))));
        assert!(!app.sync.syncing());
        assert_eq!(app.tasks_running, 0);

        app.apply(Action::CloseModal);
        app.sync_if_ready();
        assert!(app.sync.syncing());
        assert_eq!(app.tasks_running, 1);
    }

    #[test]
    fn queued_manual_sync_preview_blocks_ready_automatic_sync() {
        let (_temp, mut app) = ready_app();
        app.settings.sync.tui_idle_window = std::time::Duration::ZERO;
        app.modal = Some(Modal::help());

        successful_dry_run(&mut app);

        assert!(matches!(app.modal, Some(Modal::Help { .. })));
        assert!(matches!(
            app.pending_task_ui.front(),
            Some(Action::OpenModal(modal)) if matches!(modal.as_ref(), Modal::Sync(_))
        ));
        assert!(!app.sync.syncing());

        app.handle(Msg::Key(KeyEvent::from(KeyCode::Esc)));
        assert!(matches!(app.modal, Some(Modal::Sync(_))));
        assert!(app.pending_task_ui.is_empty());
        assert!(!app.sync.syncing());
    }

    #[test]
    fn manual_sync_picker_is_not_opened_during_automatic_run() {
        let (_temp, mut app) = ready_app();
        app.settings.sync.tui_idle_window = std::time::Duration::ZERO;
        app.sync_if_ready();
        assert!(app.sync.syncing());

        let actions = app.open_sync(true);

        assert!(
            matches!(actions.as_slice(), [Action::Toast(message)] if message.contains("Root backup is busy"))
        );
        assert!(app.modal.is_none());
    }

    #[test]
    fn dry_run_blocks_second_picker_but_scan_does_not() {
        let (_temp, mut app) = app();
        let request = super::super::sync_picker::Request {
            mode: skills::ops::sync::Mode::Sync,
            dry_run: true,
        };
        app.spawn(Task::Sync(request.clone()));
        let task_id = app.next_task_id;

        let actions = app.open_sync(true);
        assert!(
            matches!(actions.as_slice(), [Action::Toast(message)] if message.contains("Root backup is busy"))
        );
        assert!(app.modal.is_none());

        app.handle(Msg::Task(
            task_id,
            Box::new(TaskOutput::Sync(
                request,
                Ok(skills::ops::sync::Report::default()),
            )),
        ));
        assert!(matches!(app.modal, Some(Modal::Sync(_))));

        app.modal = None;
        app.spawn(Task::Scan);
        assert!(matches!(
            app.open_sync(true).as_slice(),
            [Action::OpenModal(_), Action::RefreshSyncStatus { .. }]
        ));
    }

    #[test]
    fn rejected_sync_spawn_keeps_review_open() {
        let (_temp, mut app) = app();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        let picker = super::super::sync_picker::SyncPicker::preview(
            &ctx,
            super::super::sync_picker::Request {
                mode: skills::ops::sync::Mode::Sync,
                dry_run: true,
            },
            skills::ops::sync::Report::default(),
        )
        .unwrap();
        app.modal = Some(Modal::Sync(Box::new(picker)));
        app.tasks_running = 1;

        app.apply(Action::Spawn(Task::Sync(
            super::super::sync_picker::Request {
                mode: skills::ops::sync::Mode::Sync,
                dry_run: false,
            },
        )));

        assert!(matches!(app.modal, Some(Modal::Sync(_))));
        assert!(render_app(&mut app, 100, 30).contains("Wait for the current operation"));
    }

    #[test]
    fn rejected_sync_enable_spawn_keeps_picker_open() {
        let (_temp, mut app) = app();
        let ctx = Ctx {
            ws: &app.ws,
            snap: &app.snap,
            settings: &app.settings,
        };
        let picker = super::super::sync_picker::SyncPicker::new(&ctx).unwrap();
        app.modal = Some(Modal::Sync(Box::new(picker)));
        app.batch_running = true;

        app.apply(Action::Spawn(Task::SyncEnable));

        assert!(matches!(app.modal, Some(Modal::Sync(_))));
        assert!(render_app(&mut app, 100, 30).contains("operation is still running"));
    }

    #[test]
    fn readonly_inputs_defer_ready_sync_until_user_idle() {
        for msg in [
            Msg::Key(KeyEvent::from(KeyCode::Down)),
            Msg::Key(KeyEvent::from(KeyCode::Tab)),
            Msg::Paste(String::new()),
            Msg::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Msg::Resize,
        ] {
            let (_temp, mut app) = ready_app();
            let before = Instant::now() - std::time::Duration::from_secs(20);
            app.last_user_activity = before;
            app.handle(msg);
            assert!(app.last_user_activity > before);
            assert!(!app.sync.syncing());
            assert_eq!(app.tasks_running, 0);

            app.last_user_activity = Instant::now() - app.settings.sync.tui_idle_window;
            app.sync_if_ready();
            assert!(app.sync.syncing());
            assert_eq!(app.tasks_running, 1);
        }
    }

    #[test]
    fn background_messages_do_not_reset_user_idle_clock() {
        let (_temp, mut app) = ready_app();
        let before = app.last_user_activity;
        app.handle(Msg::Progress(0, "background".into()));
        app.handle(Msg::SyncStatus(u64::MAX, Ok(status(0, 1, 0, false))));
        app.handle(Msg::Task(
            0,
            Box::new(TaskOutput::RootStamp(Err(anyhow::anyhow!("busy")))),
        ));
        app.handle(Msg::Tick);
        assert_eq!(app.last_user_activity, before);
        assert!(!app.sync.syncing());
    }

    #[test]
    fn user_idle_does_not_bypass_diff_stability_and_manual_sync_bypasses_idle() {
        let (_temp, mut app) = app();
        app.sync.set_probing(false);
        let probe = app
            .sync
            .request_probe(false, ProbeReason::Mutation)
            .unwrap();
        app.sync.finish_probe(probe.id, Ok(status(1, 0, 0, false)));
        app.last_user_activity = Instant::now() - app.settings.sync.tui_idle_window;
        app.sync_if_ready();
        assert!(!app.sync.syncing());

        app.handle(Msg::Key(KeyEvent::from(KeyCode::Down)));
        app.spawn(Task::Sync(super::super::sync_picker::Request {
            mode: skills::ops::sync::Mode::Sync,
            dry_run: false,
        }));
        assert!(app.sync.syncing());
        assert_eq!(app.tasks_running, 1);
    }

    #[test]
    fn zero_user_idle_disables_only_the_input_wait() {
        let (_temp, mut app) = ready_app();
        app.settings.sync.tui_idle_window = std::time::Duration::ZERO;
        app.tasks_running = 1;
        app.sync_if_ready();
        assert!(!app.sync.syncing());
        app.tasks_running = 0;
        app.sync_if_ready();
        assert!(app.sync.syncing());
    }

    #[test]
    fn automatic_sync_failures_use_concise_policy_messages() {
        use skills::ops::sync::AutoSyncDisposition;

        let Action::Error(transient) = auto_sync_failure_action(
            AutoSyncDisposition::Transient,
            false,
            "git push origin failed: /tmp/private",
        ) else {
            panic!("transient failures must be errors");
        };
        assert!(transient.contains("next status check"));
        assert!(transient.contains("local changes retained"));
        assert!(!transient.contains("backup retained"));
        assert!(!transient.contains("git push"));
        assert!(!transient.contains("/tmp/"));

        let Action::Error(conflict) = auto_sync_failure_action(
            AutoSyncDisposition::Fatal,
            true,
            "internal merge command failed",
        ) else {
            panic!("conflicts must be errors");
        };
        assert!(conflict.contains("conflict"));
        assert!(conflict.contains("Resolve with Git"));
        assert!(!conflict.contains("internal merge command"));

        let Action::Error(fatal) = auto_sync_failure_action(
            AutoSyncDisposition::Fatal,
            false,
            "root is on feature; expected main",
        ) else {
            panic!("fatal failures must be errors");
        };
        assert!(fatal.contains("root is on feature; expected main"));
        assert!(!fatal.contains("backup retained"));

        assert!(matches!(
            auto_sync_failure_action(AutoSyncDisposition::WorkingTreeChanged, false, "ignored"),
            Action::Toast(message) if message.contains("recheck the latest state")
        ));
    }

    fn header_buffer(app: &mut App, width: u16) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal.draw(|f| app.draw_header(f, f.area())).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn header_busy_changes_only_an_existing_padding_cell() {
        let (_temp, mut app) = app();
        for local in [false, true] {
            app.ws.project = local.then(|| "/project".into());
            for root in ["/library", "/a/very/long/library/path/that/does/not/fit"] {
                app.snap.root = root.into();
                for configured in [false, true] {
                    app.sync = SyncCoordinator::default();
                    let mut sync_status = status(0, 0, 0, true);
                    if !configured {
                        sync_status.settings.url = None;
                    }
                    app.sync.set_status(sync_status);
                    for columns in 40..=200 {
                        app.tasks_running = 0;
                        let idle = header_buffer(&mut app, columns);
                        let row: String = idle.content.iter().map(|c| c.symbol()).collect();
                        let path = format!("{}{root}  ", if local { "local: " } else { "" });
                        let left_width =
                            columns as usize - App::sync_button_slot_width(columns >= 72);
                        let narrow = left_width < app.settings.layout.narrow_header_width as usize;
                        let used = app.tab_rects.last().unwrap().0.right() as usize + 1;
                        let path_shown = !narrow && used + width(&path) < left_width;
                        assert_eq!(row.contains(&path), path_shown, "width {columns}, {local}");
                        let spinner_x = if narrow {
                            None
                        } else {
                            let anchor = if path_shown {
                                left_width - width(&path)
                            } else {
                                left_width - 1
                            };
                            anchor.checked_sub(2).filter(|x| *x >= used)
                        };
                        for (spinner, glyph) in SPINNER.iter().enumerate() {
                            app.spinner = spinner;
                            app.tasks_running = 1;
                            let busy = header_buffer(&mut app, columns);
                            let busy_row: String =
                                busy.content.iter().map(|c| c.symbol()).collect();
                            assert_eq!(busy_row.contains(&path), path_shown, "width {columns}");
                            let differences: Vec<_> = idle
                                .content
                                .iter()
                                .zip(&busy.content)
                                .enumerate()
                                .filter(|(_, (a, b))| a != b)
                                .collect();
                            assert_eq!(
                                differences.len(),
                                usize::from(spinner_x.is_some()),
                                "width {columns}, local {local}, root {root}, configured {configured}"
                            );
                            if let Some((x, (idle, busy))) = differences.first() {
                                assert_eq!(Some(*x), spinner_x);
                                assert_eq!(idle.symbol(), " ");
                                assert_eq!(busy.symbol(), *glyph);
                                let mut expected = ratatui::buffer::Cell::default();
                                expected
                                    .set_symbol(glyph)
                                    .set_style(app.settings.theme.dim());
                                assert_eq!(busy, &&expected);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn header_sync_states_share_a_stable_slot_and_label_only_click_target() {
        let (_temp, mut app) = app();
        app.snap.root = "/library".into();
        for columns in 60..=200 {
            let expanded = columns >= 72;
            let slot = App::sync_button_slot_width(expanded);
            let mut baseline = None;
            for state in 0..12 {
                app.sync = SyncCoordinator::default();
                match state {
                    0 => {}
                    1 => app.sync.set_probing(true),
                    2 => app.sync.set_syncing(true),
                    3 => app.sync.set_error(Some("offline".into())),
                    4 => {
                        let mut unconfigured = status(0, 0, 0, false);
                        unconfigured.settings.url = None;
                        app.sync.set_status(unconfigured);
                    }
                    5 => app.sync.set_status(status(0, 0, 0, true)),
                    6 => app.sync.set_status(status(0, 0, 0, false)),
                    7 => app.sync.set_status(status(2, 0, 0, true)),
                    8 => app.sync.set_status(status(0, 1, 0, true)),
                    9 => app.sync.set_status(status(0, 0, 1, true)),
                    10 => app.sync.set_status(status(2, 1, 0, true)),
                    11 => app.sync.set_status(status(0, 1, 1, true)),
                    _ => unreachable!(),
                }
                let (label, _) = app.sync_button_label(expanded);
                assert!(width(&label) <= slot);
                let buffer = header_buffer(&mut app, columns);
                let left = buffer.content[..columns as usize - slot].to_vec();
                if let Some(baseline) = &baseline {
                    assert_eq!(&left, baseline, "width {columns}, state {state}");
                } else {
                    baseline = Some(left);
                }
                assert_eq!(
                    app.sync_button,
                    Rect::new(columns - width(&label) as u16, 0, width(&label) as u16, 1)
                );
                assert!(
                    buffer.content[columns as usize - slot..app.sync_button.x as usize]
                        .iter()
                        .all(|cell| cell.symbol() == " ")
                );
                assert!(header(&mut app, columns).ends_with(&label));
            }
            app.sync.set_status(status(2, 123_456, 123_456, true));
            let (label, _) = app.sync_button_label(expanded);
            let buffer = header_buffer(&mut app, columns);
            assert_eq!(app.sync_button.width as usize, width(&label));
            assert_eq!(app.sync_button.right(), columns);
            if expanded {
                assert!(width(&label) > slot);
                assert!(
                    buffer.content[app.sync_button.x as usize..]
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                        .starts_with(&label)
                );
            }
        }
    }

    #[test]
    fn header_backup_button_is_compact_clickable_and_uses_cached_status() {
        let (_temp, mut app) = app();
        app.sync.set_status(status(3, 2, 1, true));
        let wide = header(&mut app, 120);
        assert!(wide.contains("● 3 · ↑ 2 · ↓ 1"), "{wide}");
        assert!(app.sync_button.right() <= 120);

        let narrow = header(&mut app, 40);
        assert!(narrow.ends_with("[●]"), "{narrow}");
        assert!(app.sync_button.right() <= 40);

        let actions = app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.sync_button.x,
            row: app.sync_button.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(
            actions.as_slice(),
            [
                Action::OpenModal(_),
                Action::RefreshSyncStatus {
                    remote: true,
                    reason: ProbeReason::Manual,
                }
            ]
        ));
    }

    #[test]
    fn header_backup_states_and_stale_status_results_are_stable() {
        let (_temp, mut app) = app();
        app.sync.set_status(status(0, 0, 0, true));
        assert!(header(&mut app, 100).contains("✓ Backed up"));

        app.sync.set_error(Some("offline".into()));
        assert!(header(&mut app, 100).contains("× Check failed"));
        app.sync.set_error(None);
        app.sync.set_probing(true);
        assert!(header(&mut app, 100).contains("Checking…"));
        app.sync.set_syncing(true);
        assert!(header(&mut app, 100).contains("Syncing…"));

        app.sync.set_syncing(false);
        app.sync.set_probing(false);
        let current = app
            .sync
            .request_probe(true, ProbeReason::Manual)
            .unwrap()
            .id;
        app.handle(Msg::SyncStatus(
            current.wrapping_sub(1),
            Ok(status(9, 9, 9, true)),
        ));
        assert_eq!(app.sync.status.as_ref().unwrap().changes.len(), 0);
        assert_eq!(app.tasks_running, 0);
    }

    #[test]
    fn startup_rescan_and_deployment_mutations_do_not_schedule_root_sync() {
        let (_temp, mut app, rx) = app_with_rx();
        let settle = |app: &mut App| {
            while app.tasks_running > 0 || app.batch_running || app.sync.probe_running() {
                app.handle(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
            }
        };
        settle(&mut app);
        assert!(!app.sync.pending());

        app.rescan();
        settle(&mut app);
        assert!(!app.sync.pending());

        app.apply(Action::deployment(Action::Write(Box::new(|_| {
            Ok("deployed".into())
        }))));
        settle(&mut app);
        assert!(!app.sync.pending());
    }

    #[test]
    fn successful_library_mutation_schedules_root_sync() {
        let (_temp, mut app, rx) = app_with_rx();
        app.apply(Action::Write(Box::new(|_| Ok("saved".into()))));
        while app.batch_running {
            app.handle(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        }
        assert!(app.sync.pending());
    }

    #[test]
    fn metadata_write_schedules_one_root_backup_and_blocks_overlapping_writes() {
        let temp = skills::ops::DownloadDir::new("tui-root-sync").unwrap();
        let root = temp.path().join("root");
        let remote = temp.path().join("remote.git");
        std::fs::create_dir_all(&root).unwrap();
        Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        skills::ops::git(
            &[
                "init",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        skills::ops::sync::configure(&ws, remote.to_str().unwrap(), "main").unwrap();
        skills::ops::sync::automatic(&ws).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new_with_launch_directory(ws, tx, Some(temp.path())).unwrap();
        app.sync.start_manual_sync();
        app.apply(Action::Write(Box::new(|_| {
            panic!("must not write during checkout")
        })));
        assert!(
            matches!(
                app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                    .as_slice(),
                [Action::SwitchTab(_)]
            ),
            "root sync must not swallow navigation shortcuts"
        );
        app.sync.finish_manual_sync(false);
        app.apply(Action::Write(Box::new(|ws| {
            std::fs::write(ws.root.join("saved.txt"), "automatically backed up")?;
            Ok("saved".into())
        })));
        let deadline = Instant::now() + BACKGROUND_WAIT;
        while app.tasks_running > 0 || app.sync.pending() {
            app.sync.mature_stability();
            app.last_user_activity = Instant::now() - app.settings.sync.tui_idle_window;
            app.handle(Msg::Tick);
            app.sync_if_ready();
            // A pending sync may still be waiting for the tick above to launch
            // a probe. Block only when a worker or probe is actually in flight.
            if app.tasks_running > 0 || app.sync.probe_running() {
                app.handle(wait_for_msg_before(
                    &rx,
                    deadline,
                    "automatic root sync task or status probe",
                ));
            } else {
                assert!(
                    Instant::now() < deadline,
                    "timed out driving automatic root sync: tasks_running={}, pending={}, probe_running={}",
                    app.tasks_running,
                    app.sync.pending(),
                    app.sync.probe_running()
                );
            }
        }
        assert_eq!(
            skills::ops::git(&["show", "HEAD:saved.txt"], Some(&remote)).unwrap(),
            "automatically backed up"
        );
        let before = skills::ops::git(&["rev-parse", "HEAD"], Some(&root)).unwrap();
        app.sync_if_ready();
        assert_eq!(app.tasks_running, 0);
        assert_eq!(
            before,
            skills::ops::git(&["rev-parse", "HEAD"], Some(&root)).unwrap()
        );
        // A status probe may still be in flight; it writes a snapshot under root/.git.
        // Give it a moment to report, or removing the temporary directory can fail
        // and leave it behind. The report is not handled: that could start new work.
        let quiet = Instant::now() + std::time::Duration::from_secs(10);
        while app.sync.probe_running() {
            match rx.recv_timeout(quiet.saturating_duration_since(Instant::now())) {
                Ok(Msg::SyncStatus(..)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}
