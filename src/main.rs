mod cli;
#[cfg(test)]
mod test_home;
mod tui;

use clap::Parser;

fn main() {
    let args = cli::Cli::parse();
    let json = args.json;
    let result = if args.command.is_none() {
        args.tui_workspace().and_then(|ws| {
            let project = args.deployment_project()?;
            tui::run(ws, project.as_deref())
        })
    } else {
        // Closed pipes should end CLI pipelines quietly. In the TUI a
        // clipboard helper exiting early must return a recoverable error.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        cli::run(args)
    };
    for warning in skills::warnings::take() {
        eprintln!("warning: {warning}");
    }
    if let Err(e) = result {
        if json {
            eprintln!("{}", serde_json::json!({"error": format!("{e:#}")}));
        } else {
            eprintln!("error: {e:#}");
        }
        std::process::exit(1);
    }
}
