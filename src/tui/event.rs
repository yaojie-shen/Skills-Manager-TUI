//! Input thread and background tasks. Everything reaches the main loop as a `Msg`.

use anyhow::Result;
use crossterm::event::{Event, KeyEvent, KeyEventKind, MouseEvent};
use skills::Workspace;
use skills::ops::update::{self, Prepared};
use skills::reconcile::Snapshot;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    Resize,
    Tick,
    TerminalOutput(u64),
    SyncPublishing,
    SyncStatus(u64, Result<skills::ops::sync::Status>),
    /// Read-only skill browser work. This deliberately bypasses `Task` so it
    /// does not count as a mutation, delay polling/auto-sync, or block quit.
    FileBrowser(super::views::file_browser::Output),
    Task(u64, Box<TaskOutput>),
    Progress(u64, String),
}

/// Long-running work executed off the UI thread.
#[derive(Debug, Clone)]
pub enum Task {
    RepairPlan(
        skills::ops::repair::Options,
        std::collections::BTreeSet<String>,
    ),
    RepairApply(skills::ops::repair::RepairPlan),
    SyncConfigure {
        url: String,
        branch: String,
    },
    SyncEnable,
    SyncDisable,
    Sync(super::sync_picker::Request),
    AutoSync(skills::ops::sync::AutomaticSyncInput),
    DiscoverRepository {
        label: String,
        reference: skills::ops::install::InstallRef,
    },
    RefreshRepository(String),
    ReviewRepositoryRemoval {
        alias: String,
        name: String,
    },
    InstallRepository(Box<super::repository_picker::InstallSelection>),
    Scan,
    Verify,
    PollRoot,
    Check(Vec<String>),
    Prepare(String),
    /// Fetch and install off the UI thread. Keep source URLs intact and pass
    /// the skill's path separately so the source backend can resolve it.
    Install {
        reference: String,
        parsed: skills::ops::install::InstallRef,
    },
}

impl Task {
    /// Root backup operations are mutually exclusive with every other task.
    pub fn is_root_operation(&self) -> bool {
        matches!(
            self,
            Self::SyncConfigure { .. }
                | Self::SyncEnable
                | Self::SyncDisable
                | Self::Sync(_)
                | Self::AutoSync(_)
        )
    }

    /// Only a real sync affects the sync status indicator and exit prompt.
    pub fn is_root_sync(&self) -> bool {
        matches!(self, Self::Sync(_) | Self::AutoSync(_))
    }

    pub fn writes_library(&self) -> bool {
        matches!(
            self,
            Self::RepairApply(_) | Self::InstallRepository(_) | Self::Install { .. }
        )
    }

    pub fn label(&self) -> Option<String> {
        match self {
            Self::RepairPlan(..) => Some("Scan and preview health repairs".into()),
            Self::RepairApply(_) => Some("Apply health repairs".into()),
            Self::SyncConfigure { .. } => Some("Configure root backup".into()),
            Self::SyncEnable => Some("Enable automatic root backup".into()),
            Self::SyncDisable => Some("Disable automatic root backup".into()),
            Self::Sync(request) => Some(format!(
                "Root sync {:?}{}",
                request.mode,
                if request.dry_run { " (preview)" } else { "" }
            )),
            Self::AutoSync(_) => Some("Root sync".into()),
            Self::DiscoverRepository { label, .. } => Some(format!("Fetch {label}")),
            Self::RefreshRepository(alias) => Some(format!("Refresh source {alias}")),
            Self::ReviewRepositoryRemoval { alias, .. } => {
                Some(format!("Review source removal: {alias}"))
            }
            Self::InstallRepository(selection) => Some(format!(
                "Install {}",
                selection.fetched.repository.display_name()
            )),
            Self::Scan | Self::PollRoot => None,
            Self::Verify => Some("Checking local content".into()),
            Self::Check(keys) => Some(format!("Check upstream: {} skills", keys.len())),
            Self::Prepare(key) => Some(format!("Prepare update: {key}")),
            Self::Install { reference, .. } => Some(format!("Install {reference}")),
        }
    }
}

pub use skills::ops::update::CheckOutput;

pub enum TaskOutput {
    Failed {
        error: String,
        sync: bool,
        batch: bool,
    },
    RepairPlan(
        skills::ops::repair::Options,
        Result<skills::ops::repair::RepairPlan>,
        std::collections::BTreeSet<String>,
    ),
    RepairApplied(Result<skills::ops::repair::Report>),
    SyncConfigured(Result<()>),
    SyncEnabled(Result<()>),
    SyncDisabled(Result<()>),
    Sync(
        super::sync_picker::Request,
        Result<skills::ops::sync::Report>,
    ),
    AutoSync(std::result::Result<skills::ops::sync::Report, skills::ops::sync::AutoSyncFailure>),
    Write(WriteOutcome),
    Batch(BatchOutcome),
    RepositoryFetched(String, Result<skills::repository::FetchedRepository>),
    RepositoryRefreshed(String, Result<skills::repository::RepositoryInventory>),
    RepositoryRemovalReviewed {
        alias: String,
        name: String,
        result: Result<skills::ops::edit::RepositoryRemoveSummary>,
    },
    RepositoryInstalled(
        Box<super::repository_picker::InstallSelection>,
        Result<Vec<String>>,
    ),
    Scan(ScanOutcome),
    Verified(ScanOutcome),
    RootStamp(Result<skills::reconcile::watch::Stamp>),
    Check(Vec<CheckOutput>),
    Prepared(String, Result<Prepared>),
    /// The reference asked for, and the key it landed under.
    Installed(String, Result<String>),
}

/// A way to take the input thread off the terminal for a while.
///
/// Handing the terminal to an editor is not just a matter of leaving the
/// alternate screen. The input thread sits inside crossterm's reader, and while
/// it does, two things go wrong: the editor and the thread compete for the same
/// keystrokes, and the cursor-position query that ratatui makes on the way
/// back in cannot get at the reader to collect its answer and times out. So
/// the thread has to be parked, and confirmed parked, before either happens.
#[derive(Default)]
pub struct InputGate {
    pause: AtomicBool,
    idle: AtomicBool,
    error: std::sync::Mutex<Option<std::io::Error>>,
}

impl InputGate {
    /// Ask the thread to stop reading and wait until it has. The wait is what
    /// matters: a flag alone would leave a window where the thread is still in
    /// `poll`, and a keystroke meant for the editor lands in the TUI instead.
    pub fn hold(&self) -> std::io::Result<()> {
        self.idle.store(false, Ordering::SeqCst);
        self.pause.store(true, Ordering::SeqCst);
        while !self.idle.load(Ordering::SeqCst) {
            self.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        self.check()
    }
    pub fn check(&self) -> std::io::Result<()> {
        self.error.lock().unwrap().take().map_or(Ok(()), Err)
    }

    pub fn release(&self) {
        self.pause.store(false, Ordering::SeqCst);
    }
}

pub fn spawn_input(tx: Sender<Msg>, gate: Arc<InputGate>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("input".into())
        .spawn(move || {
            loop {
                if gate.pause.load(Ordering::SeqCst) {
                    gate.idle.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                gate.idle.store(false, Ordering::SeqCst);
                // Polling with a timeout rather than blocking in `read` is what
                // lets the pause flag be noticed at all.
                match crossterm::event::poll(Duration::from_millis(100)) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        *gate.error.lock().unwrap() = Some(error);
                        let _ = tx.send(Msg::Tick);
                        return;
                    }
                }
                match crossterm::event::read() {
                    Ok(Event::Key(k))
                        if k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat =>
                    {
                        if tx.send(Msg::Key(k)).is_err() {
                            return;
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if tx.send(Msg::Paste(text)).is_err() {
                            return;
                        }
                    }
                    Ok(Event::Mouse(m)) => {
                        if tx.send(Msg::Mouse(m)).is_err() {
                            return;
                        }
                    }
                    Ok(Event::Resize(_, _)) => {
                        if tx.send(Msg::Resize).is_err() {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        *gate.error.lock().unwrap() = Some(error);
                        let _ = tx.send(Msg::Tick);
                        return;
                    }
                }
            }
        })
        .map(|_| ())
}

pub fn spawn_ticker(tx: Sender<Msg>, tick_interval: Duration) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("ticker".into())
        .spawn(move || {
            loop {
                std::thread::sleep(tick_interval);
                if tx.send(Msg::Tick).is_err() {
                    return;
                }
            }
        })
        .map(|_| ())
}

// Every scheduled task has one completion, including startup and panic failures.
fn background(
    name: &'static str,
    tx: Sender<Msg>,
    run: impl FnOnce() -> Msg + Send + 'static,
    fail: impl Fn(String) -> Msg + Send + Sync + 'static,
) {
    let fail = Arc::new(fail);
    let fallback = Arc::clone(&fail);
    let sender = tx.clone();
    if let Err(error) = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                .unwrap_or_else(|_| fallback(format!("{name} worker panicked")));
            let _ = sender.send(result);
        })
    {
        let _ = tx.send(fail(format!("cannot start {name}: {error}")));
    }
}

pub fn spawn_sync_status(ws: Workspace, remote: bool, id: u64, tx: Sender<Msg>) {
    background(
        "sync-status",
        tx,
        move || Msg::SyncStatus(id, skills::ops::sync::status(&ws, remote)),
        move |e| Msg::SyncStatus(id, Err(anyhow::anyhow!(e))),
    );
}

pub fn spawn_file_browser(request: super::views::file_browser::Request, tx: Sender<Msg>) {
    let failed = request.clone();
    background(
        "file-browser",
        tx,
        move || Msg::FileBrowser(super::views::file_browser::load(&request)),
        move |e| {
            Msg::FileBrowser(super::views::file_browser::Output {
                skill_key: failed.skill_key.clone(),
                path: failed.path.clone(),
                generation: failed.generation,
                result: Err(anyhow::anyhow!(e)),
            })
        },
    );
}

pub fn spawn_task(mut ws: Workspace, task: Task, id: u64, tx: Sender<Msg>) {
    let sync = task.is_root_sync() && !matches!(&task,Task::Sync(req) if req.dry_run);
    let batch =
        (task.is_root_operation() && !task.is_root_sync()) || matches!(task, Task::RepairApply(_));
    background(
        "task",
        tx.clone(),
        move || {
            let mut progress = |text: &str| {
                let _ = tx.send(Msg::Progress(id, text.into()));
            };
            let out = match task {
                Task::RepairPlan(options, skipped) => {
                    let result = skills::ops::repair::build_plan(&ws, &options);
                    TaskOutput::RepairPlan(options, result, skipped)
                }
                Task::RepairApply(plan) => {
                    TaskOutput::RepairApplied(skills::ops::repair::apply_plan(&ws, &plan))
                }
                Task::SyncConfigure { url, branch } => {
                    TaskOutput::SyncConfigured(skills::ops::sync::configure(&ws, &url, &branch))
                }
                Task::SyncEnable => TaskOutput::SyncEnabled(skills::ops::sync::enable(&ws)),
                Task::SyncDisable => TaskOutput::SyncDisabled(skills::ops::sync::disable(&ws)),
                Task::Sync(request) => {
                    let result =
                        skills::ops::sync::run(&ws, request.mode, request.dry_run, &mut progress);
                    TaskOutput::Sync(request, result)
                }
                Task::AutoSync(expected) => {
                    let publishing_tx = tx.clone();
                    TaskOutput::AutoSync(skills::ops::sync::run_automatic(
                        &ws,
                        &expected,
                        &mut || {
                            let _ = publishing_tx.send(Msg::SyncPublishing);
                        },
                        &mut progress,
                    ))
                }
                Task::DiscoverRepository { label, reference } => {
                    let result = skills::repository::FetchedRepository::fetch_with_progress(
                        &ws,
                        &reference,
                        None,
                        &mut progress,
                    );
                    TaskOutput::RepositoryFetched(label, result)
                }
                Task::RefreshRepository(alias) => {
                    let result = skills::repository::Repository::refresh_inventory(
                        &ws,
                        &alias,
                        &mut progress,
                    );
                    TaskOutput::RepositoryRefreshed(alias, result)
                }
                Task::ReviewRepositoryRemoval { alias, name } => {
                    let result = skills::ops::edit::review_repository_removal(&ws, &alias);
                    TaskOutput::RepositoryRemovalReviewed {
                        alias,
                        name,
                        result,
                    }
                }
                Task::InstallRepository(selection) => {
                    let result =
                        skills::ops::sync::MutationGuard::acquire(&ws, "repository install")
                            .and_then(|_guard| {
                                selection.fetched.install_with_progress(
                                    &ws,
                                    &selection.paths,
                                    &selection.names,
                                    &mut progress,
                                )
                            });
                    TaskOutput::RepositoryInstalled(selection, result)
                }
                Task::Scan => TaskOutput::Scan(scan_workspace(&mut ws, false)),
                Task::Verify => TaskOutput::Verified(scan_workspace(&mut ws, true)),
                Task::PollRoot => {
                    TaskOutput::RootStamp(skills::reconcile::watch::stamp(&ws.root, &ws.config))
                }
                Task::Check(keys) => {
                    TaskOutput::Check(update::check_batch(&ws, &keys, &mut progress))
                }
                Task::Install { reference, parsed } => {
                    progress("Install: preparing source files…");
                    let out = skills::ops::sync::MutationGuard::acquire(&ws, "skill install")
                        .and_then(|_guard| skills::ops::install::install(&ws, &parsed, None));
                    TaskOutput::Installed(reference, out)
                }
                Task::Prepare(key) => {
                    progress("Update: inspecting local files and fetching upstream…");
                    let r = ws.inventory().and_then(|snap| {
                        update::UpdateSession::default().prepare(&snap, &key, &mut progress)
                    });
                    TaskOutput::Prepared(key, r)
                }
            };
            Msg::Task(id, Box::new(out))
        },
        move |error| Msg::Task(id, Box::new(TaskOutput::Failed { error, sync, batch })),
    );
}

pub struct ScanOutcome {
    pub snapshot: Result<Snapshot>,
    pub stamp: Option<skills::reconcile::watch::Stamp>,
    pub config: skills::config::Config,
    pub inventory_products: Option<std::collections::BTreeSet<String>>,
    pub inventory_configured_agents: Option<std::collections::BTreeSet<String>>,
    pub warnings: Vec<String>,
}

fn scan_workspace(ws: &mut Workspace, verify: bool) -> ScanOutcome {
    let mut warnings = Vec::new();
    match ws.load_config_cached() {
        Ok(config) => {
            ws.config = config;
            // The worker clone carries the previous successful inventory. A
            // fresh config needs a fresh explicit set.
            ws.inventory_configured_agents = None;
        }
        Err(error) => warnings.push(format!("{error:#}")),
    }
    let project = ws
        .inventory_project
        .clone()
        .or_else(|| ws.project.clone())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if let Err(error) = skills::ops::targets::discover(ws, &project) {
        warnings.push(format!("{error:#}"));
    }
    // Capture before scanning: changes during the scan must still invalidate
    // the next poll, while our own writes need no second scan.
    let stamp = skills::reconcile::watch::stamp(&ws.root, &ws.config).ok();
    let snapshot = if verify { ws.scan() } else { ws.inventory() };
    ScanOutcome {
        snapshot,
        stamp,
        config: ws.config.clone(),
        inventory_products: ws.inventory_products.clone(),
        inventory_configured_agents: ws.inventory_configured_agents.clone(),
        warnings,
    }
}

pub struct WriteOutcome {
    pub scope: skills::ops::MutationScope,
    pub result: Result<(String, Option<skills::history::Intent>)>,
    pub prompt: Option<Box<super::modal::Modal>>,
    pub then: Vec<super::app::Action>,
    pub error_prefix: Option<String>,
}

pub struct SpawnWriteError {
    pub error: std::io::Error,
    pub prompt: Option<Box<super::modal::Modal>>,
}

pub struct WriteWork {
    pub scope: skills::ops::MutationScope,
    pub write: super::app::MetaFn,
    pub prompt: Option<Box<super::modal::Modal>>,
    pub then: Vec<super::app::Action>,
    pub error_prefix: Option<String>,
}

pub fn spawn_write(
    ws: Workspace,
    work: WriteWork,
    id: u64,
    tx: Sender<Msg>,
) -> std::result::Result<(), SpawnWriteError> {
    let WriteWork {
        scope,
        write,
        prompt,
        then,
        error_prefix,
    } = work;
    let prompt = Arc::new(std::sync::Mutex::new(prompt));
    let worker_prompt = Arc::clone(&prompt);
    match std::thread::Builder::new()
        .name("write".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scope
                    .guard(&ws, "Library write")
                    .and_then(|_guard| write(&ws))
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("write worker panicked")));
            let prompt = worker_prompt.lock().expect("write prompt lock").take();
            let _ = tx.send(Msg::Task(
                id,
                Box::new(TaskOutput::Write(WriteOutcome {
                    scope,
                    result,
                    prompt,
                    then,
                    error_prefix,
                })),
            ));
        }) {
        Ok(_) => Ok(()),
        Err(error) => Err(SpawnWriteError {
            error,
            prompt: prompt.lock().expect("write prompt lock").take(),
        }),
    }
}

/// Batch closures are not cloneable, so they use a dedicated worker rather than Task.
pub enum BatchWork {
    Metadata(skills::ops::MutationScope, super::app::MetaFn, Vec<String>),
    Links(Vec<skills::ops::deploy::Action>, Vec<String>),
}
pub struct BatchOutcome {
    pub conflict: Option<skills::ops::name_choices::Pending>,
    pub message: String,
    pub intent: Option<skills::history::Intent>,
    pub failed: Vec<String>,
    pub errors: Vec<String>,
    pub changed_scope: Option<skills::ops::MutationScope>,
}
impl BatchWork {
    fn keys(&self) -> &[String] {
        match self {
            Self::Metadata(_, _, keys) | Self::Links(_, keys) => keys,
        }
    }
    fn run(self, ws: &Workspace, progress: &mut dyn FnMut(&str)) -> BatchOutcome {
        match self {
            Self::Metadata(scope, write, keys) => {
                let guard = scope.guard(ws, "Library batch write");
                let result = guard.and_then(|_guard| write(ws));
                match result {
                    Ok((message, intent)) => BatchOutcome {
                        conflict: None,
                        message,
                        intent,
                        failed: vec![],
                        errors: vec![],
                        changed_scope: Some(scope),
                    },
                    Err(e)
                        if e.downcast_ref::<skills::ops::name_choices::Pending>()
                            .is_some() =>
                    {
                        BatchOutcome {
                            conflict: e
                                .downcast_ref::<skills::ops::name_choices::Pending>()
                                .cloned(),
                            message: "Choose conflicting skills".into(),
                            intent: None,
                            failed: vec![],
                            errors: vec![],
                            changed_scope: None,
                        }
                    }
                    Err(e) => BatchOutcome {
                        conflict: None,
                        message: "Batch metadata edit failed".into(),
                        intent: None,
                        failed: keys,
                        errors: vec![format!("{e:#}")],
                        changed_scope: None,
                    },
                }
            }
            Self::Links(actions, keys) => {
                use skills::{history, ops::deploy};
                // Recheck names in the worker against the current filesystem.
                match ws.scan_for_links().and_then(|snap| {
                    skills::ops::name_choices::Pending::for_actions(ws, &snap, &actions)
                }) {
                    Ok(None) => {}
                    Ok(Some(pending)) => {
                        return BatchOutcome {
                            conflict: Some(pending),
                            message: "Choose conflicting skills".into(),
                            intent: None,
                            failed: vec![],
                            errors: vec![],
                            changed_scope: None,
                        };
                    }
                    Err(error) => {
                        return BatchOutcome {
                            conflict: None,
                            message: "Batch deployment failed".into(),
                            intent: None,
                            failed: keys,
                            errors: vec![format!("{error:#}")],
                            changed_scope: None,
                        };
                    }
                }
                let removals: Vec<_> = actions
                    .iter()
                    .filter(|action| {
                        matches!(
                            action,
                            deploy::Action::Unlink { .. } | deploy::Action::Clean { .. }
                        )
                    })
                    .cloned()
                    .collect();
                if let Err(error) = deploy::preflight(&removals) {
                    return BatchOutcome {
                        conflict: None,
                        message: "Batch deployment failed".into(),
                        intent: None,
                        failed: keys,
                        errors: vec![format!("{error:#}")],
                        changed_scope: None,
                    };
                }
                let mut completed = Vec::new();
                let mut failed = std::collections::BTreeSet::new();
                let mut errors = Vec::new();
                for (i, action) in actions.iter().enumerate() {
                    progress(&format!(
                        "Deploy {}/{}: {}",
                        i + 1,
                        actions.len(),
                        action.describe()
                    ));
                    let key = match action {
                        deploy::Action::Link { skill, .. }
                        | deploy::Action::Unlink { skill, .. }
                        | deploy::Action::Relink { skill, .. }
                        | deploy::Action::Skip { skill, .. } => Some(skill),
                        _ => None,
                    };
                    let result = if let deploy::Action::Skip { reason, .. } = action {
                        Err(anyhow::anyhow!(reason.clone()))
                    } else {
                        apply_batch_link(action)
                    };
                    match result {
                        Ok(changes) if changes > 0 => completed.push(action.clone()),
                        Ok(_) => {}
                        Err(error) => {
                            if let Some(key) = key {
                                failed.insert(key.clone());
                            } else {
                                failed.extend(keys.iter().cloned());
                            }
                            errors.push(format!("{}: {error:#}", action.describe()));
                        }
                    }
                }
                BatchOutcome {
                    conflict: None,
                    message: deploy::summarize(&completed),
                    intent: history::Intent::from_actions(&completed),
                    failed: failed.into_iter().collect(),
                    errors,
                    changed_scope: Some(skills::ops::MutationScope::Deployment),
                }
            }
        }
    }
}
pub fn spawn_batch(
    ws: Workspace,
    work: BatchWork,
    id: u64,
    tx: Sender<Msg>,
) -> std::io::Result<()> {
    std::thread::Builder::new().name("batch".into()).spawn(move || {
        let keys = work.keys().to_vec();
        let mut progress = |text: &str| { let _ = tx.send(Msg::Progress(id, text.into())); };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.run(&ws, &mut progress)))
            .unwrap_or_else(|_| BatchOutcome { conflict: None, message: "Batch worker failed".into(), intent: None, failed: keys, errors: vec!["The worker stopped unexpectedly. Refresh and inspect affected skills before retrying.".into()], changed_scope: None });
        let _ = tx.send(Msg::Task(id, Box::new(TaskOutput::Batch(outcome))));
    }).map(|_| ())
}

fn apply_batch_link(action: &skills::ops::deploy::Action) -> Result<usize> {
    use skills::ops::deploy;
    match action {
        deploy::Action::Link { path, target, .. } => {
            if path.parent().is_some_and(|p| p.is_symlink()) {
                anyhow::bail!("Agent directory became a symlink; refresh before deploying");
            }
            if !target.is_dir() {
                anyhow::bail!(
                    "Skill directory is no longer available: {}",
                    target.display()
                );
            }
            if path.is_symlink()
                && skills::util::link_target_abs(path).as_deref() == Some(target.as_path())
            {
                return Ok(0);
            }
            // Creating directly is deliberately exclusive: never unlink an entry
            // that appeared after the plan was made, even if it is a symlink.
            std::os::unix::fs::symlink(target, path)?;
            Ok(1)
        }
        deploy::Action::Mkdir { path, .. } if path.is_symlink() => {
            anyhow::bail!("Agent directory became a symlink; refresh before deploying")
        }
        _ => deploy::apply(std::slice::from_ref(action)),
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn removal_review(
        ws: &Workspace,
        id: u64,
    ) -> Result<skills::ops::edit::RepositoryRemoveSummary> {
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_task(
            ws.clone(),
            Task::ReviewRepositoryRemoval {
                alias: "demo".into(),
                name: "Demo".into(),
            },
            id,
            tx,
        );
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
                Msg::Task(output_id, output) if output_id == id => match *output {
                    TaskOutput::RepositoryRemovalReviewed { result, .. } => return result,
                    _ => panic!("unexpected task output"),
                },
                _ => {}
            }
        }
    }

    #[test]
    fn worker_panic_still_sends_completion() {
        let (tx, rx) = std::sync::mpsc::channel();
        background("test", tx, || panic!("injected"), |s| Msg::Progress(42, s));
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(5)),Ok(Msg::Progress(42,s)) if s.contains("panicked"))
        );
    }
    #[test]
    fn repository_removal_review_verifies_modifications_and_refuses_unreadable_content() {
        let tmp = skills::ops::DownloadDir::new("repository-removal-review").unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(tmp.path())
        .unwrap();
        let ws = Workspace::open(tmp.path()).unwrap();
        skills::repository::Repository {
            alias: "demo".into(),
            name: Some("Demo".into()),
            kind: skills::meta::SourceKind::Archive,
            url: "https://example.test/demo.tar.gz".into(),
            branch: String::new(),
        }
        .save(&ws)
        .unwrap();
        let key = "repos/demo/sample";
        let skill = ws.root.join(key);
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: sample\ndescription: sample\n---\nBody",
        )
        .unwrap();
        let payload = skill.join("payload");
        std::fs::write(&payload, "baseline").unwrap();
        ws.meta
            .save(
                key,
                &skills::meta::SkillMeta {
                    source: Some(skills::meta::Source::Archive {
                        url: "https://example.test/demo.tar.gz".into(),
                        subpath: Some("sample".into()),
                        revision: Some("v1".into()),
                    }),
                    baseline: Some(skills::meta::Baseline {
                        hash: skills::hash::hash_directory(&skill).unwrap(),
                        hash_algo: skills::hash::HASH_ALGO,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        std::fs::write(&payload, "locally changed").unwrap();
        let summary = removal_review(&ws, 1).unwrap();
        assert_eq!(summary.modified, 1);
        assert_eq!(summary.keys, [key]);

        if unsafe { libc::geteuid() } != 0 {
            let mut permissions = std::fs::metadata(&payload).unwrap().permissions();
            permissions.set_mode(0o000);
            std::fs::set_permissions(&payload, permissions).unwrap();
            let error = removal_review(&ws, 2).unwrap_err().to_string();
            assert!(error.contains("could not verify local changes"), "{error}");
            assert!(error.contains(key), "{error}");
            let mut permissions = std::fs::metadata(&payload).unwrap().permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&payload, permissions).unwrap();
        }
    }

    #[test]
    fn batch_keeps_foreign_links_and_records_only_successful_targets() {
        let root = std::env::temp_dir().join(format!("skills-batch-links-{}", std::process::id()));
        for key in ["alpha", "beta"] {
            std::fs::create_dir_all(root.join(key)).unwrap();
            std::fs::write(
                root.join(key).join("SKILL.md"),
                format!("---\nname: {key}\ndescription: test\n---\nBody\n"),
            )
            .unwrap();
        }
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let ws = Workspace::open(&root).unwrap();
        let agent = root.join("agent");
        std::fs::create_dir(&agent).unwrap();
        let foreign = root.join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        std::os::unix::fs::symlink(&foreign, agent.join("beta")).unwrap();
        let actions = ["alpha", "beta"]
            .iter()
            .map(|key| skills::ops::deploy::Action::Link {
                agent: "test".into(),
                skill: (*key).into(),
                path: agent.join(key),
                target: ws.skill_path(key),
            })
            .collect();
        let outcome =
            BatchWork::Links(actions, vec!["alpha".into(), "beta".into()]).run(&ws, &mut |_| {});
        assert_eq!(outcome.failed, vec!["beta"]);
        assert_eq!(std::fs::read_link(agent.join("beta")).unwrap(), foreign);
        assert_eq!(
            std::fs::read_link(agent.join("alpha")).unwrap(),
            ws.skill_path("alpha")
        );
        let Some(skills::history::Intent::Links { added, removed }) = outcome.intent else {
            panic!("expected successful link history")
        };
        assert_eq!(added, vec![("alpha".into(), "test".into())]);
        assert!(removed.is_empty());
        assert_eq!(outcome.errors.len(), 1);
        std::fs::remove_file(agent.join("beta")).unwrap();
        std::os::unix::fs::symlink(ws.skill_path("beta"), agent.join("beta")).unwrap();
        let unlink =
            skills::ops::deploy::Action::unlink("test".into(), "beta".into(), agent.join("beta"))
                .unwrap();
        std::fs::remove_file(agent.join("beta")).unwrap();
        std::os::unix::fs::symlink(&foreign, agent.join("beta")).unwrap();
        assert!(apply_batch_link(&unlink).is_err());
        assert_eq!(std::fs::read_link(agent.join("beta")).unwrap(), foreign);
        std::fs::remove_dir_all(root).unwrap();
    }
}
