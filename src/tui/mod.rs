//! Terminal UI (search-first).
//!
//! Structure: `event` feeds a single `Msg` channel from the input thread,
//! a ticker and background tasks; `app` owns the state and reduces messages
//! into view changes and resolves `settings`; `views` arrange shared `components`
//! and handle page input; `modal` implements overlays. Components read the same
//! settings snapshot and own presentation rules, independent of page modules.
//! Library/deployment writes go through `skills::ops`, like the CLI, with fresh
//! validation there. Disposable main-Library view preferences use local state
//! outside the Library and never participate in its mutations or sync.

mod app;
mod backend;
mod batch;
mod components;
mod deploy_picker;
mod event;
mod footer;
mod icons;
mod keymap;
#[cfg(test)]
mod latency_bench;
mod markdown;
mod modal;
mod name_choices;
mod repository_picker;
mod settings;
mod sync_coordinator;
mod sync_picker;
mod text;
mod theme;
mod toast;
mod view_state;
mod views;
mod widgets;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::Backend;
use std::sync::mpsc;

type Term = ratatui::Terminal<backend::WideCellBackend<std::io::Stdout>>;

pub fn run(ws: skills::Workspace, launch_dir: Option<&std::path::Path>) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut app = app::App::new_with_launch_directory(ws, tx.clone(), launch_dir)?;
    let xdg = std::env::var_os("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    if let Some(path) = view_state::state_path(xdg.as_deref(), home.as_deref()) {
        match view_state::Store::new(path, &app.ws.root) {
            Ok(store) => app.enable_view_state(store),
            Err(error) => app.toast(
                format!("Local view preferences unavailable: {error:#}"),
                app::Level::Info,
            ),
        }
    }

    install_panic_hook();
    let mut terminal = enter()?;
    let gate = std::sync::Arc::new(event::InputGate::default());
    event::spawn_input(tx.clone(), gate.clone());
    event::spawn_ticker(tx, app.settings.interaction.tick_interval);

    let result = (|| -> Result<()> {
        loop {
            draw_frame(&mut terminal, &mut app)?;
            if let Some(req) = app.take_external() {
                gate.hold();
                leave(&mut terminal)?;
                let outcome = app.run_external(req);
                terminal = enter()?;
                gate.release();
                app.finish_external(outcome);
                continue;
            }
            let msg = rx.recv()?;
            app.handle(msg);
            // Drain anything else queued so bursts of ticks/keys coalesce into one frame.
            while let Ok(m) = rx.try_recv() {
                app.handle(m);
                if app.should_quit() {
                    break;
                }
            }
            // On quit, main prints any remaining warnings after the terminal is restored.
            if app.should_quit() {
                return Ok(());
            }
            for warning in skills::warnings::take() {
                app.toast(warning, app::Level::Info);
            }
        }
    })();

    leave(&mut terminal)?;
    result
}

/// Frame cannot unset a cursor requested by an underlying text owner. Apply
/// read-only help's cursor policy after Ratatui finishes drawing; a normal
/// frame restores the text owner's caret as soon as the help closes.
fn draw_frame<B: Backend>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut app::App,
) -> Result<(), B::Error> {
    terminal.draw(|frame| app.draw(frame))?;
    if app.context_help_open() {
        terminal.hide_cursor()?;
    }
    Ok(())
}

fn enter() -> Result<Term> {
    let result = (|| -> Result<Term> {
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        let backend = backend::WideCellBackend::new(stdout);
        let mut terminal = ratatui::Terminal::new(backend)?;
        // Fullscreen startup has no cursor position to preserve. Terminal::clear()
        // queries it, which fails on terminals that do not answer cursor reports.
        terminal.backend_mut().clear()?;
        Ok(terminal)
    })();
    // An error after enabling a mode must not leave the shell in that mode.
    if result.is_err() {
        let _ = restore(&mut std::io::stdout());
    }
    result
}

fn restore(writer: &mut impl std::io::Write) -> Result<()> {
    // Try both cleanup steps even if either fails.
    let modes = execute!(
        writer,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let raw = disable_raw_mode();
    modes?;
    raw?;
    Ok(())
}

fn leave(terminal: &mut Term) -> Result<()> {
    restore(terminal.backend_mut())
}

/// Restore the terminal before printing a panic so the message is readable.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore(&mut std::io::stdout());
        default(info);
    }));
}
