mod cli;
#[cfg(test)]
mod test_home;
mod tui;

use clap::Parser;

fn main() {
    // Let `skills list | head` end quietly instead of panicking on a closed pipe.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args = cli::Cli::parse();
    let json = args.json;
    let result = if args.command.is_none() {
        args.tui_workspace().and_then(|ws| {
            let project = args.deployment_project()?;
            tui::run(ws, project.as_deref())
        })
    } else {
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
