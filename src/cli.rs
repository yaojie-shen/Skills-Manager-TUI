//! Command-line interface over shared Library workflows. Output is
//! human-readable by default and JSON with `--json`.

mod bundle;
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use skills::history;
use skills::ops::deploy::{self, Action};
use skills::ops::update::Take;
use skills::ops::{edit, install, update};
use skills::reconcile::{AgentDirMode, DeployState, SkillStatus, Snapshot};
use skills::search::{Query, Searcher};
use skills::{Workspace, paths};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Version printed by `--version`. Prerelease builds set `SKILLS_BUILD_VERSION` at compile time.
const VERSION: &str = match option_env!("SKILLS_BUILD_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser, Debug)]
#[command(
    name = "skills",
    version = VERSION,
    about = "Manage agent skills from the terminal"
)]
pub struct Cli {
    /// Skills root (overrides $SKILLS_HOME)
    #[arg(long, global = true, value_name = "DIR")]
    pub root: Option<PathBuf>,
    /// Use the current directory for project deployment targets; keep the central Library
    #[arg(long, global = true, conflicts_with = "project")]
    pub local: bool,
    /// Use DIR for project deployment targets; keep the central Library
    #[arg(long, global = true, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// Machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,
    /// Resolve duplicate frontmatter names when deploying
    #[arg(long, global = true, value_parser = ["replace"])]
    pub same_name: Option<String>,
    /// Choose each deployment conflict (use --dry-run to list selectors and values)
    #[arg(
        long = "choose",
        global = true,
        value_name = "AGENT/NAME=VALUE",
        conflicts_with = "same_name"
    )]
    pub choices: Vec<String>,
    /// Allow explicitly excluded Agent-owned entries to be archived
    #[arg(long, global = true, requires = "choices")]
    pub archive_conflicts: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Write a default config.toml into <root>/.skills-meta
    Init,
    /// Fuzzy search and filter skills
    List(ListArgs),
    /// Show one skill in detail
    Show {
        skill: String,
        /// Verify this skill's content and include its current hash
        #[arg(long)]
        verify: bool,
    },
    /// Full reconciliation report of skills and agents
    #[command(visible_alias = "rescan")]
    Status,
    /// Manage tags
    Tag(TagArgs),
    /// Manage the free-text note of a skill
    Note(NoteArgs),
    /// Record repository skill content as the new baseline (accept changes)
    Accept { skill: String },
    /// Preview deployment-link repairs; --apply executes the plan
    Repair {
        /// Execute repairs (default is a read-only preview)
        #[arg(long)]
        apply: bool,
        /// Point a broken deployment at a current Library skill
        #[arg(long = "deployment", value_name = "AGENT/LINK=SKILL_KEY")]
        deployments: Vec<String>,
    },
    /// Install skills from a Git repository, archive URL, or local path
    #[command(
        long_about = "Install skills from a Git repository, archive URL, or local path.\n\nArchive URLs use curl to download and follow HTTP(S) redirects. ZIP, TAR, TAR.GZ, TAR.BZ2, and TAR.XZ are detected from the downloaded content. Paths inside the archive are preserved, including any top-level directory: use --list to discover paths, then --select or --subpath to choose skills.\n\nUse --source-name NAME to name a URL package before installing. Git sources default to owner/repo. Source names are independent of --repo-alias (storage directory) and --name (one skill's local name)."
    )]
    Install(InstallArgs),
    /// Inspect, rename or remove Git repositories and URL packages
    Repos {
        #[command(subcommand)]
        command: Option<ReposCommand>,
    },
    /// Bring an existing skill directory under management
    Adopt {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a skill: undeploy everywhere, delete directory and metadata
    Remove {
        skill: String,
        #[arg(long)]
        keep_meta: bool,
        #[arg(long, short)]
        yes: bool,
    },
    /// Rename a skill directory, its metadata, and agent links
    Rename { old: String, new: String },
    /// Change the recorded source of a skill without touching its content
    SetSource(SetSourceArgs),
    /// Query upstream for newer revisions
    Check {
        skill: Option<String>,
        #[arg(long, conflicts_with = "skill")]
        all: bool,
        #[arg(long, conflicts_with_all = ["skill", "all"])]
        repo: Option<String>,
    },
    /// Update skills from their remote sources
    Update(UpdateArgs),
    /// Package skills as one Router entry and load members on demand
    #[command(visible_alias = "router")]
    Bundle {
        #[command(subcommand)]
        command: bundle::Command,
    },
    /// Link skills to .agents and .claude globally or with --local/--project. Use --agent for advanced targets
    Deploy(DeployArgs),
    /// Remove matching links in both directories or selected --agent targets
    Undeploy(DeployArgs),
    /// Synchronize the entire root with its Git remote
    #[command(
        long_about = "Synchronize the root as a Git working tree. Configure URL [--branch main] runs a first sync, then turns on automatic backup after Library changes; if it fails, the backup settings stay as they were. The remote must be empty or already have the branch. To add a machine, run configure in a new, empty root: it pulls the Library from the remote. The CLI does not sync at startup or after read-only commands, previews, and Agent-only deployment changes. While automatic backup is on, an open TUI also syncs when it finds remote updates or uncommitted root changes. Skills, metadata, notes, presets and configuration are shared, including machine-specific paths; deletions propagate. Runtime files stay local and normal Git ignore rules apply. Sync saves local changes, merges remote updates, then pushes without force. Conflicts stop synchronization and retain the local backup commit. Legacy per-skill backup repositories are not automatically converted."
    )]
    Sync {
        #[arg(long, global = true)]
        dry_run: bool,
        #[command(subcommand)]
        command: Option<SyncCommand>,
    },
    /// Agent directories
    Agents(AgentsArgs),
    /// Preset packages with fixed skill members
    Preset(PresetArgs),
}

impl Command {
    /// Only destination-facing commands scope Agent directories. Library edits,
    /// configuration and backup always retain the central Library context.
    fn deployment_agents(&self) -> Option<Vec<String>> {
        match self {
            Self::List(args) => {
                let mut agents = args.agent.clone();
                agents.extend(Query::parse(&args.query.join(" ")).agents);
                Some(agents)
            }
            Self::Show { .. } | Self::Status => Some(vec![]),
            Self::Repair { deployments, .. } => Some(
                deployments
                    .iter()
                    .filter_map(|mapping| {
                        mapping.split_once('/').map(|(agent, _)| agent.to_string())
                    })
                    .collect(),
            ),
            Self::Deploy(args) | Self::Undeploy(args)
                if !args.agents.is_empty() || args.all_agents =>
            {
                Some(args.agents.clone())
            }
            Self::Install(args) if !args.deploy_to.is_empty() => Some(args.deploy_to.clone()),
            Self::Preset(PresetArgs {
                command:
                    PresetCommand::Deploy { agents, .. } | PresetCommand::Undeploy { agents, .. },
            }) => Some(agents.clone()),
            Self::Agents(AgentsArgs { command }) => match command {
                None | Some(AgentsCommand::List) => Some(vec![]),
                Some(AgentsCommand::Status { agent }) => Some(agent.iter().cloned().collect()),
                Some(
                    AgentsCommand::Clean { agent, .. }
                    | AgentsCommand::Relink { agent, .. }
                    | AgentsCommand::RemoveLink { agent, .. }
                    | AgentsCommand::AdoptLink { agent, .. },
                ) => Some(vec![agent.clone()]),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum SyncCommand {
    /// Make root a Git working tree and enable automatic commit/pull/push
    Configure {
        url: String,
        #[arg(long, default_value = "main")]
        branch: String,
    },
    /// Disable automatic sync without deleting Git history
    Disable,
    /// Show root sync configuration
    Status,
    /// Save local changes and push without pulling
    Push,
    /// Save local changes and merge remote updates without pushing
    Pull,
    /// Save local changes, merge remote updates and push
    Run,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Free text; supports tag:, preset:, repo:, agent:, status:, source: prefixes
    pub query: Vec<String>,
    #[arg(long, short = 't')]
    pub tag: Vec<String>,
    #[arg(long, short = 'a')]
    pub agent: Vec<String>,
    #[arg(long, short = 's')]
    pub status: Vec<String>,
    #[arg(long)]
    pub untagged: bool,
    /// Verify repository content before filtering (for example status:modified)
    #[arg(long)]
    pub verify: bool,
}

#[derive(Args, Debug)]
pub struct TagArgs {
    #[command(subcommand)]
    pub command: TagCommand,
}

#[derive(Subcommand, Debug)]
pub enum TagCommand {
    /// Create an empty tag
    Create {
        name: String,
    },
    /// Set a description; empty or omitted text clears it
    Describe {
        name: String,
        text: Option<String>,
    },
    /// Set a colour name or #rrggbb; empty or omitted text clears it
    Color {
        name: String,
        color: Option<String>,
    },
    Add {
        skill: String,
        tags: Vec<String>,
    },
    Remove {
        skill: String,
        tags: Vec<String>,
    },
    Set {
        skill: String,
        tags: Vec<String>,
    },
    /// List all tags with counts, or the tags of one skill
    List {
        skill: Option<String>,
    },
    Rename {
        old: String,
        new: String,
        #[arg(long)]
        merge: bool,
    },
    Delete {
        tag: String,
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
pub struct NoteArgs {
    #[command(subcommand)]
    pub command: NoteCommand,
}

#[derive(Subcommand, Debug)]
pub enum NoteCommand {
    Get {
        skill: String,
    },
    /// Set the note from an argument, or from stdin with `-`
    Set {
        skill: String,
        text: String,
    },
    Clear {
        skill: String,
    },
    /// Open the note in $EDITOR
    Edit {
        skill: String,
    },
}

#[derive(Args, Debug)]
pub struct InstallArgs {
    /// Internal storage directory alias; independent of the display name
    #[arg(long)]
    pub repo_alias: Option<String>,
    /// Display name; required for new URL packages, defaults to owner/repo for Git
    #[arg(long, value_name = "NAME")]
    pub source_name: Option<String>,
    /// List discovered skill paths without installing
    #[arg(long)]
    pub list: bool,
    /// Install the outermost skills in all independent branches
    #[arg(long)]
    pub all: bool,
    /// Repository-relative skill paths to install (repeatable; . is the root)
    #[arg(long = "select")]
    pub select: Vec<String>,
    /// Override a local name: upstream/path=local-name
    #[arg(long = "local-name")]
    pub local_names: Vec<String>,
    /// Path, owner/repo[/subpath], GitHub tree URL, Git URL, or archive URL
    pub reference: String,
    /// Local name for a single selected skill; does not name the source package
    #[arg(long)]
    pub name: Option<String>,
    /// Git branch or tag (not applicable to archive URLs)
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(long)]
    pub subpath: Option<String>,
    /// Deploy to these agents right after installing
    #[arg(long = "deploy", value_name = "AGENT")]
    pub deploy_to: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum ReposCommand {
    /// Refresh upstream inventory without installing or updating skills
    Refresh { alias: String },
    /// Preview source removal; --yes deletes Library files and references, retaining Agent links
    Remove {
        alias: String,
        #[arg(long, short)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },

    /// Change a source's display name without moving directories or skill links
    Rename { alias: String, name: String },
}

#[derive(Args, Debug)]
pub struct SetSourceArgs {
    pub skill: String,
    pub reference: String,
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(long)]
    pub subpath: Option<String>,
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    #[arg(long, conflicts_with_all = ["skill", "all"])]
    pub repo: Option<String>,
    pub skill: Option<String>,
    #[arg(long, conflicts_with = "skill")]
    pub all: bool,
    /// Which copy to keep when an update would replace local content: local | upstream
    #[arg(long)]
    pub take: Option<Take>,
    /// Removed: updates now require one choice for the whole skill
    #[arg(long = "take-file", value_name = "PATH=SIDE", hide = true)]
    pub take_file: Vec<String>,
    /// Alias for --take upstream
    #[arg(long, conflicts_with = "take")]
    pub force: bool,
    /// Show what would change without touching the root
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct DeployArgs {
    pub skills: Vec<String>,
    #[arg(long = "agent", short = 'a', value_name = "AGENT")]
    pub agents: Vec<String>,
    #[arg(long, conflicts_with = "agents")]
    pub all_agents: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct AgentsArgs {
    #[command(subcommand)]
    pub command: Option<AgentsCommand>,
}

#[derive(Subcommand, Debug)]
pub enum AgentsCommand {
    List,
    /// List built-in agents and their global/project directories
    Catalog,
    /// Register a built-in agent, or a custom agent with --dir
    Add {
        agent: String,
        #[arg(long, value_name = "DIR")]
        dir: Option<String>,
    },
    /// Per-entry reconciliation of one or all agents
    Status {
        agent: Option<String>,
    },
    /// Remove links whose target is gone; all of them when no skill is named
    Clean {
        agent: String,
        skills: Vec<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
    },
    /// Remove one foreign symlink while preserving its external target
    RemoveLink {
        agent: String,
        name: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
    },
    /// Copy a valid foreign skill into the root and repoint its agent link
    AdoptLink {
        agent: String,
        name: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
    },
    /// Replace the agent's own copies that match the root with links to it
    Relink {
        agent: String,
        skills: Vec<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
pub struct PresetArgs {
    #[command(subcommand)]
    pub command: PresetCommand,
}

#[derive(Subcommand, Debug)]
pub enum PresetCommand {
    /// Set a colour name or #rrggbb; empty or omitted text clears it
    Color {
        name: String,
        color: Option<String>,
    },
    List,
    Show {
        name: String,
    },
    Create {
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long = "skill", value_name = "SKILL")]
        skills: Vec<String>,
        /// Add a snapshot of each tag's current members
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
    Delete {
        name: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Add skills, optionally selecting each tag's current members
    Add {
        name: String,
        skills: Vec<String>,
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
    /// Remove skills, optionally selecting each tag's current members
    Remove {
        name: String,
        skills: Vec<String>,
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
    Deploy {
        name: String,
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        #[arg(long, conflicts_with = "agents")]
        all_agents: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Undeploy {
        name: String,
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        #[arg(long, conflicts_with = "agents")]
        all_agents: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Move a preset file to a new name
    Rename {
        old: String,
        new: String,
        #[arg(long)]
        merge: bool,
    },
    /// Set the one-line description; empty or omitted text clears it
    Describe {
        name: String,
        text: Option<String>,
    },
}

// ---------------------------------------------------------------------------

pub struct Ctx {
    pub ws: Workspace,
    pub project: Option<PathBuf>,
    pub same_name: Option<String>,
    pub choices: Vec<String>,
    pub archive_conflicts: bool,
    pub json: bool,
}

impl Ctx {
    fn out<T: Serialize>(&self, value: &T, human: impl FnOnce()) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(value)?);
        } else {
            human();
        }
        Ok(())
    }
}

impl Cli {
    pub fn tui_workspace(&self) -> Result<Workspace> {
        Workspace::open(&paths::resolve_root(self.root.as_deref())?)
    }

    pub fn workspace(&self) -> Result<Workspace> {
        self.tui_workspace()
    }

    pub fn deployment_project(&self) -> Result<Option<PathBuf>> {
        let project = match &self.project {
            Some(path) => Some(path.clone()),
            None if self.local => Some(std::env::current_dir()?),
            None => None,
        };
        project
            .map(|path| {
                let path =
                    std::fs::canonicalize(path).context("project directory does not exist")?;
                anyhow::ensure!(path.is_dir(), "project is not a directory");
                Ok(path)
            })
            .transpose()
    }

    fn mutation_scope(&self) -> Option<skills::ops::MutationScope> {
        use skills::ops::MutationScope::{Deployment, Library};

        match &self.command {
            Some(
                Command::Init
                | Command::Accept { .. }
                | Command::Adopt { .. }
                | Command::Rename { .. }
                | Command::SetSource(_),
            ) => Some(Library),
            Some(Command::Bundle { command }) => command.scope(),
            Some(Command::Tag(a)) if !matches!(a.command, TagCommand::List { .. }) => Some(Library),
            Some(Command::Note(a)) if !matches!(a.command, NoteCommand::Get { .. }) => {
                Some(Library)
            }
            Some(Command::Remove { yes: true, .. }) => Some(Library),
            Some(Command::Install(a)) if !a.list => Some(Library),
            Some(Command::Update(a)) if !a.dry_run => Some(Library),
            Some(Command::Deploy(a) | Command::Undeploy(a)) if !a.dry_run => Some(Deployment),
            Some(Command::Repair { apply: true, .. }) => Some(Deployment),
            Some(Command::Repos {
                command:
                    Some(
                        ReposCommand::Rename { .. }
                        | ReposCommand::Remove {
                            yes: true,
                            dry_run: false,
                            ..
                        },
                    ),
            }) => Some(Library),
            Some(Command::Preset(a)) => match &a.command {
                PresetCommand::List | PresetCommand::Show { .. } => None,
                PresetCommand::Deploy { dry_run, .. } | PresetCommand::Undeploy { dry_run, .. } => {
                    (!dry_run).then_some(Deployment)
                }
                _ => Some(Library),
            },
            Some(Command::Agents(a)) => match &a.command {
                Some(AgentsCommand::Add { .. }) => Some(Library),
                Some(AgentsCommand::AdoptLink { dry_run, yes, .. }) => {
                    (!dry_run && *yes).then_some(Library)
                }
                Some(
                    AgentsCommand::Clean { dry_run, yes, .. }
                    | AgentsCommand::RemoveLink { dry_run, yes, .. }
                    | AgentsCommand::Relink { dry_run, yes, .. },
                ) => (!dry_run && *yes).then_some(Deployment),
                _ => None,
            },
            _ => None,
        }
    }
}

pub fn run(cli: Cli) -> Result<()> {
    if !cli.choices.is_empty() {
        let supported = match &cli.command {
            Some(Command::Deploy(_) | Command::Undeploy(_)) => true,
            Some(Command::Preset(PresetArgs {
                command: PresetCommand::Deploy { .. } | PresetCommand::Undeploy { .. },
            })) => true,
            Some(Command::Install(args)) => !args.list && !args.deploy_to.is_empty(),
            _ => false,
        };
        anyhow::ensure!(
            supported,
            "--choose requires deploy, undeploy, preset deployment, or install --deploy"
        );
    }
    let scope = cli.mutation_scope();

    let ws = if scope.is_some() {
        Some(cli.workspace()?)
    } else {
        None
    };
    if let Some(ws) = &ws {
        print_migration_notice(ws.migration.as_ref());
    }
    let guard = scope
        .zip(ws.as_ref())
        .map(|(scope, ws)| scope.guard(ws, "CLI Library mutation"))
        .transpose()?
        .flatten();
    let mut changed = false;
    let result = run_command(cli, &mut changed);
    drop(guard);
    if (result.is_ok() || changed)
        && scope.is_some_and(skills::ops::MutationScope::changes_library)
        && let Some(ws) = &ws
        && let Err(e) = skills::ops::sync::automatic(ws)
    {
        eprintln!("Root backup pending: {e:#}; local changes retained");
    }
    result
}

fn print_migration_notice(report: Option<&skills::migration::MigrationReport>) {
    let Some(report) = report else { return };
    eprintln!("Metadata migration recovery:");
    for line in report.recovery_lines() {
        eprintln!("{line}");
    }
}

fn run_command(cli: Cli, changed: &mut bool) -> Result<()> {
    if matches!(
        &cli.command,
        Some(Command::Agents(AgentsArgs {
            command: Some(AgentsCommand::Catalog)
        }))
    ) {
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(skills::agents::BUILTINS)?
            );
        } else {
            for a in skills::agents::BUILTINS {
                println!("{:<18} {:<28} {}", a.key, a.global_dir, a.local_dir);
            }
        }
        return Ok(());
    }

    let mut ws = if let Some(Command::Bundle { command }) = &cli.command
        && let Some(root) = command.entry_root()?
    {
        anyhow::ensure!(cli.root.is_none(), "use --from or --root, not both");
        Workspace::open(&root)?
    } else {
        cli.workspace()?
    };
    let project = cli.deployment_project()?;
    if let Some(requested) = cli.command.as_ref().and_then(Command::deployment_agents) {
        ws = skills::ops::targets::deployment_workspace(&ws, project.as_deref(), &requested)?;
    }
    print_migration_notice(ws.migration.as_ref());
    let command = cli
        .command
        .expect("dispatcher only calls run with a subcommand");
    if let Command::Init = command {
        return cmd_init(&ws.root, cli.json, false);
    }
    let ctx = Ctx {
        ws,
        project,
        json: cli.json,
        same_name: cli.same_name,
        choices: cli.choices,
        archive_conflicts: cli.archive_conflicts,
    };
    match command {
        Command::Init => unreachable!(),
        Command::List(a) => cmd_list(&ctx, a),
        Command::Show { skill, verify } => cmd_show(&ctx, &skill, verify),
        Command::Status => cmd_status(&ctx),
        Command::Repair {
            apply, deployments, ..
        } => {
            let mut ws = ctx.ws.clone();
            if ctx.project.is_none() {
                skills::ops::targets::discover(&mut ws, &std::env::current_dir()?)?;
            }
            let mut options = skills::ops::repair::Options::default();
            fn mappings(
                values: Vec<String>,
                flag: &str,
            ) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
                let mut out = std::collections::BTreeMap::new();
                for mapping in values {
                    let (old, new) = mapping
                        .split_once('=')
                        .with_context(|| format!("expected {flag} LEFT=RIGHT"))?;
                    anyhow::ensure!(
                        !old.is_empty() && !new.is_empty(),
                        "expected {flag} LEFT=RIGHT"
                    );
                    anyhow::ensure!(
                        out.insert(old.into(), new.into()).is_none(),
                        "duplicate mapping for {old}"
                    );
                }
                Ok(out)
            }
            options.deployments = mappings(deployments, "--deployment")?;
            let report = skills::ops::repair::run_with_options(&ws, apply, &options)?;
            ctx.out(&report, || {
                for line in report.lines() {
                    println!("{line}");
                }
                if !apply && report.planned > 0 {
                    println!("Preview only. Add --apply to execute these changes.");
                }
            })?;
            if report.failed > 0 {
                bail!(
                    "{} repair(s) failed; successful repairs were retained; inspect status before retrying",
                    report.failed
                );
            }
            Ok(())
        }
        Command::Tag(a) => cmd_tag(&ctx, a.command),
        Command::Note(a) => cmd_note(&ctx, a.command),
        Command::Accept { skill } => {
            let m = edit::accept(&ctx.ws, &skill)?;
            ctx.out(&m, || println!("baseline updated for {skill}"))
        }
        Command::Install(a) => cmd_install(&ctx, a, changed),
        Command::Adopt { path, name } => {
            let key = install::adopt(&ctx.ws, &path, name.as_deref())?;
            ctx.out(&serde_json::json!({"adopted": key}), || {
                println!("adopted {key}")
            })
        }
        Command::Remove {
            skill,
            keep_meta,
            yes,
        } => {
            if !yes {
                bail!("refusing to remove {skill} without --yes");
            }
            let snap = ctx.ws.scan_for_links()?;
            let log = edit::remove(&ctx.ws, &snap, &skill, keep_meta)?;
            ctx.out(&serde_json::json!({"removed": skill, "log": log}), || {
                for l in &log {
                    println!("{l}");
                }
            })
        }
        Command::Rename { old, new } => {
            let snap = ctx.ws.scan_for_links()?;
            let log = edit::rename(&ctx.ws, &snap, &old, &new)?;
            ctx.out(
                &serde_json::json!({"renamed": {"from": old, "to": new}, "log": log}),
                || {
                    for l in &log {
                        println!("{l}");
                    }
                },
            )
        }
        Command::SetSource(a) => {
            let r = install::parse_ref(&a.reference, a.branch.as_deref(), a.subpath.as_deref())?;
            let m = install::set_source(&ctx.ws, &a.skill, &r)?;
            ctx.out(&m, || {
                println!(
                    "source of {} set to {}",
                    a.skill,
                    plain_text(
                        &m.source.as_ref().map(|s| s.summary()).unwrap_or_default(),
                        true,
                    )
                )
            })
        }
        Command::Check { skill, all, repo } => cmd_check(&ctx, skill, all, repo),
        Command::Repos {
            command: Some(ReposCommand::Refresh { alias }),
        } => {
            let inventory =
                skills::repository::Repository::refresh_inventory(&ctx.ws, &alias, &mut |m| {
                    eprintln!("{m}")
                })?;
            let entries: Vec<_> = inventory.entries.iter().map(|e| serde_json::json!({"path": e.path, "name": e.skill.as_ref().map(|s| &s.name), "description": e.skill.as_ref().map(|s| &s.description), "state": e.state})).collect();
            ctx.out(
                &serde_json::json!({"alias": alias, "entries": entries}),
                || {
                    for entry in &entries {
                        println!(
                            "{}: {}",
                            plain_text(
                                entry["path"]
                                    .as_str()
                                    .filter(|p| !p.is_empty())
                                    .unwrap_or("."),
                                true
                            ),
                            entry["state"]["kind"].as_str().unwrap_or("")
                        );
                    }
                },
            )
        }
        Command::Repos {
            command:
                Some(ReposCommand::Remove {
                    alias,
                    yes,
                    dry_run,
                }),
        } => {
            let preview = dry_run || !yes;
            let summary = if preview {
                edit::review_repository_removal(&ctx.ws, &alias)?
            } else {
                edit::remove_repository(&ctx.ws, &alias)?
            };
            ctx.out(&serde_json::json!({"dry_run": preview, "summary": summary}), || {
                println!("{} source {}: {} skill(s), {} modified, {} missing, {} needing attention", if preview { "Would remove" } else { "Removed" }, alias, summary.keys.len(), summary.modified, summary.missing, summary.attention);
                println!("Existing Agent links are retained; links to removed skills become broken. Remote content is unchanged.");
                if preview { println!("Pass --yes without --dry-run to remove source files, metadata and group references."); }
            })
        }
        Command::Repos {
            command: Some(ReposCommand::Rename { alias, name }),
        } => {
            let repo = skills::repository::Repository::rename(&ctx.ws, &alias, &name)?;
            ctx.out(&repo, || {
                println!(
                    "{}: {}",
                    plain_text(&repo.alias, true),
                    plain_text(&repo.display_name(), true)
                )
            })
        }
        Command::Repos { command: None } => {
            let repositories = skills::repository::Repository::list(&ctx.ws.root)?;
            ctx.out(&repositories, || {
                for repo in &repositories {
                    println!(
                        "{} [{}]  {}",
                        plain_text(&repo.display_name(), true),
                        plain_text(&repo.alias, true),
                        plain_text(&repo.source("", None).summary(), true)
                    );
                }
            })
        }
        Command::Update(a) => cmd_update(&ctx, a, changed),
        Command::Bundle { command } => bundle::run(&ctx, command),
        Command::Deploy(a) => cmd_deploy(&ctx, a, true),
        Command::Undeploy(a) => cmd_deploy(&ctx, a, false),
        Command::Sync { dry_run, command } => {
            let command = command.unwrap_or(SyncCommand::Run);
            cmd_sync(&ctx, command, dry_run)
        }
        Command::Agents(a) => cmd_agents(&ctx, a.command),
        Command::Preset(a) => cmd_preset(&ctx, a.command),
    }
}

fn cmd_sync(ctx: &Ctx, command: SyncCommand, dry_run: bool) -> Result<()> {
    use skills::ops::sync::{self, Mode, Settings};
    anyhow::ensure!(
        !dry_run
            || !matches!(
                command,
                SyncCommand::Configure { .. } | SyncCommand::Disable
            ),
        "configuration commands do not support --dry-run"
    );
    match command {
        SyncCommand::Configure { url, branch } => {
            let report =
                sync::configure_and_sync(&ctx.ws, &url, &branch, &mut |s| eprintln!("{s}"))?;
            ctx.out(&report, || println!("Root auto-sync enabled: {report:?}"))
        }
        SyncCommand::Disable => {
            sync::disable(&ctx.ws)?;
            ctx.out(&serde_json::json!({"enabled": false}), || {
                println!("Automatic root sync disabled")
            })
        }
        SyncCommand::Status => {
            let settings = Settings::load(&ctx.ws)?;
            ctx.out(&settings, || {
                println!("{}", serde_json::to_string_pretty(&settings).unwrap())
            })
        }
        command => {
            let mode = match command {
                SyncCommand::Push => Mode::Push,
                SyncCommand::Pull => Mode::Pull,
                _ => Mode::Sync,
            };
            let report = sync::run(&ctx.ws, mode, dry_run, &mut |s| eprintln!("{s}"))?;
            ctx.out(&report, || println!("{report:?}"))
        }
    }
}

fn cmd_init(root: &std::path::Path, json: bool, local: bool) -> Result<()> {
    use skills::config::Config;
    if Config::exists(root) {
        bail!("config already exists: {}", Config::path(root).display());
    }
    let cfg = if local {
        Config::local_default()
    } else {
        Config::default()
    };
    cfg.save_commented(root)?;
    if json {
        println!("{}", serde_json::json!({"created": Config::path(root)}));
    } else {
        println!("wrote {}", Config::path(root).display());
    }
    Ok(())
}

#[derive(Serialize)]
struct ListRow<'a> {
    key: &'a str,
    name: Option<&'a str>,
    status: &'static str,
    tags: &'a [String],
    presets: &'a [String],
    deployed: Vec<&'a str>,
    source: Option<&'static str>,
    source_name: Option<&'a str>,
    description: Option<&'a str>,
    score: f32,
    matched: Vec<skills::search::Field>,
    excerpt: Option<&'a str>,
}

fn cmd_list(ctx: &Ctx, a: ListArgs) -> Result<()> {
    let snap = if a.verify {
        ctx.ws.scan()?
    } else {
        ctx.ws.inventory()?
    };
    let mut input = a.query.join(" ");
    for t in &a.tag {
        input.push_str(&format!(" tag:{}", serde_json::to_string(t)?));
    }
    for g in &a.agent {
        input.push_str(&format!(" agent:{g}"));
    }
    for s in &a.status {
        input.push_str(&format!(" status:{s}"));
    }
    if a.untagged {
        input.push_str(" untagged");
    }
    let q = Query::parse(&input);
    let hits = Searcher::for_workspace(&ctx.ws).search(&snap.skills, &q);
    let rows: Vec<ListRow> = hits
        .iter()
        .map(|h| {
            let r = &snap.skills[h.index];
            ListRow {
                key: &r.key,
                name: r.name.as_deref(),
                status: r.status.label(),
                tags: &r.tags,
                presets: &r.presets,
                deployed: r.deployed_to(),
                source: r.source.as_ref().map(|s| s.kind()),
                source_name: r.source_display_name(),
                description: r.description.as_deref(),
                score: h.score,
                matched: h.fields.clone(),
                excerpt: h.excerpt.as_ref().map(|e| e.text.as_str()),
            }
        })
        .collect();
    ctx.out(&rows, || {
        let w = rows.iter().map(|r| r.key.len()).max().unwrap_or(4).max(4);
        for r in &rows {
            let tags = if r.tags.is_empty() {
                String::new()
            } else {
                format!("[{}]", r.tags.join(","))
            };
            let dep = r.deployed.join(",");
            println!(
                "{:<w$}  {:<10} {:<14} {:<12} {}",
                r.key,
                r.status,
                dep,
                tags,
                truncate(r.description.unwrap_or(""), 70),
                w = w
            );
            if let Some(e) = r.excerpt {
                let fields: Vec<&str> = r.matched.iter().map(|f| f.label()).collect();
                println!(
                    "{:<w$}  ↳ [{}] {}",
                    "",
                    fields.join(","),
                    truncate(e, 110),
                    w = w
                );
            }
        }
    })
}

fn plain_text(s: &str, single_line: bool) -> Cow<'_, str> {
    let safe = skills::util::display_safe(s);
    if single_line && safe.contains(['\n', '\t']) {
        Cow::Owned(
            safe.chars()
                .map(|c| if matches!(c, '\n' | '\t') { ' ' } else { c })
                .collect(),
        )
    } else {
        safe
    }
}

fn truncate(s: &str, n: usize) -> String {
    let safe = plain_text(s, true);
    let mut chars = safe.chars();
    let mut out: String = chars.by_ref().take(n).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn cmd_show(ctx: &Ctx, key: &str, verify: bool) -> Result<()> {
    let snap = if verify {
        ctx.ws.scan_selected(&[key.to_string()])?
    } else {
        ctx.ws.inventory()?
    };
    let r = snap
        .get(key)
        .with_context(|| format!("no such skill: {key}"))?;
    // A detail request may display the hash; compute only this skill when the
    // reconciliation did not need its content for a status comparison.
    let mut detail = r.clone();
    if verify && detail.name.is_some() && detail.current_hash.is_none() {
        detail.current_hash = Some(
            skills::hash::hash_directory(&detail.path)
                .with_context(|| format!("verifying {key}"))?,
        );
    }
    let r = &detail;
    ctx.out(r, || {
        println!("key:         {}", r.key);
        if let Some(n) = &r.name {
            println!("name:        {n}");
        }
        println!(
            "path:        {}{}",
            r.path.display(),
            if r.external { "  (symlink)" } else { "" }
        );
        println!("status:      {}", status_detail(&r.status));
        println!(
            "tags:        {}",
            if r.tags.is_empty() {
                "-".into()
            } else {
                r.tags.join(", ")
            }
        );
        println!(
            "source:      {}",
            plain_text(
                &r.source
                    .as_ref()
                    .map(|s| s.summary())
                    .unwrap_or_else(|| "-".into()),
                true,
            )
        );
        if let Some(name) = r.source_display_name() {
            println!("source name: {}", plain_text(name, true));
        }
        let dep: Vec<String> = r
            .deploy
            .iter()
            .map(|(a, s)| format!("{a}={}", deploy_label(s)))
            .collect();
        println!("deploy:      {}", dep.join("  "));
        if let Some(h) = &r.current_hash {
            println!("hash:        {}", &h[..std::cmp::min(h.len(), 23)]);
        }
        if let Some(n) = &r.note {
            println!("note:\n{}", indent(n));
        }
        if let Some(d) = &r.description {
            println!("description:\n{}", indent(d));
        }
    })
}

fn indent(s: &str) -> String {
    plain_text(s, false)
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn status_detail(s: &SkillStatus) -> String {
    match s {
        SkillStatus::MissingBaseline => "missing-baseline".into(),
        SkillStatus::Renamed { to } => format!("renamed? -> {to}"),
        SkillStatus::Invalid { reason } => format!("invalid: {reason}"),
        SkillStatus::CorruptMeta { error } => format!("corrupt-meta: {error}"),
        other => other.label().into(),
    }
}

fn deploy_label(s: &DeployState) -> &'static str {
    match s {
        DeployState::Deployed => "yes",
        DeployState::NotDeployed => "no",
        DeployState::Shadow { same_content: true } => "shadow(same)",
        DeployState::Shadow {
            same_content: false,
        } => "shadow(differs)",
        DeployState::Foreign => "foreign",
        DeployState::Broken => "broken",
        DeployState::NoAgentDir => "no-dir",
    }
}

fn cmd_status(ctx: &Ctx) -> Result<()> {
    let mut ws = ctx.ws.clone();
    if ctx.project.is_none() {
        skills::ops::targets::discover(&mut ws, &std::env::current_dir()?)?;
    }
    let snap = ws.scan()?;
    ctx.out(&snap, || print_status(&snap))
}

fn print_status(snap: &Snapshot) {
    println!("root: {}", snap.root.display());
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for s in &snap.skills {
        *counts.entry(s.status.label()).or_default() += 1;
    }
    let summary: Vec<String> = counts.iter().map(|(k, v)| format!("{v} {k}")).collect();
    println!("skills: {} ({})", snap.skills.len(), summary.join(", "));
    for s in snap.skills.iter().filter(|s| !s.status.is_healthy()) {
        println!("  {:<24} {}", s.key, status_detail(&s.status));
    }
    println!();
    for a in &snap.agents {
        print_agent(a);
    }
}

fn print_agent(a: &skills::reconcile::AgentReport) {
    let mode = match &a.mode {
        AgentDirMode::Missing => "missing".to_string(),
        AgentDirMode::ReadOnly { reason, resolved } => format!(
            "read-only: {reason}{}",
            resolved
                .as_ref()
                .map(|path| format!(" -> {}", path.display()))
                .unwrap_or_default()
        ),
        AgentDirMode::Real => {
            let d = a.valid_count(|s| matches!(s, skills::reconcile::EntryState::Deployed));
            let other = a.documents.len() - d;
            format!(
                "real dir, {d} deployed{}",
                if other > 0 {
                    format!(", {other} other")
                } else {
                    String::new()
                }
            )
        }
    };
    println!("agent {} ({}): {}", a.key, a.skills_dir.display(), mode);
    for (name, st) in &a.entries {
        if !matches!(st, skills::reconcile::EntryState::Deployed) {
            println!("  {:<24} {}", name, entry_detail(st));
        }
    }
}

fn entry_detail(s: &skills::reconcile::EntryState) -> String {
    use skills::reconcile::EntryState::*;
    match s {
        Deployed => "deployed".into(),
        Broken { target } => format!("broken -> {}", target.display()),
        Foreign { target } => format!("foreign -> {}", target.display()),
        Shadow { same_content } => format!(
            "shadow ({})",
            if *same_content {
                "same content"
            } else {
                "differs"
            }
        ),
        AgentOnly => "agent-only (not in root)".into(),
    }
}

fn cmd_tag(ctx: &Ctx, c: TagCommand) -> Result<()> {
    anyhow::ensure!(ctx.ws.config.tags_enabled, "Tags are disabled in settings");
    match c {
        TagCommand::Create { name } => {
            let message = edit::tag_create(&ctx.ws, &name)?;
            ctx.out(
                &serde_json::json!({"tag": ctx.ws.tags.load(name.trim())?, "message": message}),
                || println!("{message}"),
            )
        }
        TagCommand::Describe { name, text } => {
            let message = edit::tag_description(&ctx.ws, &name, text.as_deref())?;
            ctx.out(
                &serde_json::json!({"tag": ctx.ws.tags.load(&name)?, "message": message}),
                || println!("{message}"),
            )
        }
        TagCommand::Color { name, color } => {
            anyhow::ensure!(ctx.ws.tags.load(&name)?.is_some(), "no such tag: {name}");
            skills::config::Config::set_tag_color(&ctx.ws.root, &name, color.as_deref())?;
            ctx.out(
                &serde_json::json!({"tag": ctx.ws.tags.load(&name)?}),
                || println!("Updated colour of {name}"),
            )
        }

        TagCommand::Add { skill, tags } => {
            let m = edit::tag_add(&ctx.ws, &skill, &tags)?;
            ctx.out(&m, || println!("{skill}: {}", m.join(", ")))
        }
        TagCommand::Remove { skill, tags } => {
            let m = edit::tag_remove(&ctx.ws, &skill, &tags)?;
            ctx.out(&m, || println!("{skill}: {}", m.join(", ")))
        }
        TagCommand::Set { skill, tags } => {
            let m = edit::tag_set(&ctx.ws, &skill, &tags)?;
            ctx.out(&m, || println!("{skill}: {}", m.join(", ")))
        }
        TagCommand::List { skill: Some(skill) } => {
            let m = skills::config::Config::load(&ctx.ws.root)?.skill_tags(&skill);
            ctx.out(&m, || println!("{}", m.join("\n")))
        }
        TagCommand::List { skill: None } => {
            let snap = ctx.ws.inventory()?;
            let mut tags = snap.all_tags();
            for tag in &ctx.ws.config.tags {
                tags.entry(tag.name.clone()).or_insert(0);
            }
            ctx.out(&tags, || {
                for (t, n) in &tags {
                    println!("{t:<20} {n}");
                }
            })
        }
        TagCommand::Rename { old, new, merge } => {
            let exists = ctx.ws.tags.conflicts(&old, &new)?;
            if exists && !merge {
                bail!("Tag {new} already exists; pass --merge to merge {old} into it");
            }
            let n = if exists {
                edit::tag_merge(&ctx.ws, &old, &new)?
            } else {
                edit::tag_rename(&ctx.ws, &old, &new)?
            };
            ctx.out(
                &serde_json::json!({"renamed": {"from": old, "to": new}, "skills": n}),
                || println!("renamed tag on {n} skill(s)"),
            )
        }
        TagCommand::Delete { tag, yes } => {
            if !yes {
                bail!("refusing to delete tag {tag:?} from every skill without --yes");
            }
            let n = edit::tag_delete(&ctx.ws, &tag)?;
            ctx.out(&serde_json::json!({"deleted": tag, "skills": n}), || {
                println!("removed tag from {n} skill(s)")
            })
        }
    }
}

fn cmd_note(ctx: &Ctx, c: NoteCommand) -> Result<()> {
    match c {
        NoteCommand::Get { skill } => {
            ctx.ws
                .inventory()?
                .get(&skill)
                .with_context(|| format!("no such skill: {skill}"))?;
            let m = ctx.ws.meta.load(&skill)?.unwrap_or_default();
            ctx.out(&m.note, || {
                if let Some(n) = &m.note {
                    println!("{}", plain_text(n, false));
                }
            })
        }
        NoteCommand::Set { skill, text } => {
            let text = if text == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                s
            } else {
                text
            };
            let m = edit::note_set(&ctx.ws, &skill, Some(&text))?;
            ctx.out(&m, || println!("note set on {skill}"))
        }
        NoteCommand::Clear { skill } => {
            let m = edit::note_set(&ctx.ws, &skill, None)?;
            ctx.out(&m, || println!("note cleared on {skill}"))
        }
        NoteCommand::Edit { skill } => {
            let m = edit::note_metadata(&ctx.ws, &skill)?;
            match edit_in_editor(m.note.as_deref().unwrap_or(""))? {
                Some(text) => {
                    let m = edit::note_set(&ctx.ws, &skill, Some(&text))?;
                    ctx.out(&m, || println!("note saved on {skill}"))
                }
                None => ctx.out(&m, || println!("note unchanged on {skill}")),
            }
        }
    }
}

/// An unchanged temporary file is a no-op, including an editor's successful
/// discard command (such as `:q!`). Failed editors never supply text to save.
pub fn edit_in_editor(initial: &str) -> Result<Option<String>> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    let temp = skills::ops::DownloadDir::new("note")?;
    let path = temp.path().join("note.md");
    std::fs::write(&path, initial)?;
    let outcome = (|| {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&path)
            .status()
            .with_context(|| format!("launching editor {editor}"))?;
        if !status.success() {
            bail!("editor exited with {status}; note edit abandoned");
        }
        let text = std::fs::read_to_string(&path)?;
        Ok((text != initial).then_some(text))
    })();
    let _ = std::fs::remove_file(&path);
    outcome
}

fn cmd_install(ctx: &Ctx, a: InstallArgs, changed: &mut bool) -> Result<()> {
    let r = install::parse_ref(&a.reference, a.branch.as_deref(), a.subpath.as_deref())?;
    if r.is_remote() {
        if let Some(name) = &a.source_name {
            skills::repository::validate_name(name)?;
        } else if !a.list && matches!(&r, install::InstallRef::Archive { .. }) {
            let named = skills::repository::Repository::list(&ctx.ws.root)?
                .iter()
                .any(|repo| {
                    repo.kind == skills::meta::SourceKind::Archive
                        && Some(repo.url.as_str()) == r.url()
                        && repo
                            .name
                            .as_ref()
                            .is_some_and(|name| !name.trim().is_empty())
                });
            anyhow::ensure!(
                named,
                "URL packages need a display name: use --source-name NAME (or --list to inspect the archive first)"
            );
        }
        let mut fetched =
            skills::repository::FetchedRepository::fetch(&ctx.ws, &r, a.repo_alias.as_deref())?;
        let result = (|| {
            if let Some(name) = &a.source_name {
                fetched.repository.set_name(name)?;
            }
            let paths: Vec<String> = if a.all {
                fetched
                    .choices
                    .iter()
                    .filter(|p| {
                        !fetched.invalid.contains_key(*p)
                            && !fetched.choices.iter().any(|ancestor| {
                                !fetched.invalid.contains_key(ancestor)
                                    && skills::repository::overlaps(ancestor, p)
                            })
                    })
                    .cloned()
                    .collect()
            } else if !a.select.is_empty() {
                a.select
                    .iter()
                    .map(|s| if s == "." { String::new() } else { s.clone() })
                    .collect()
            } else if let Some(path) = r.subpath() {
                if fetched.choices.iter().any(|choice| choice == path) {
                    vec![path.to_string()]
                } else {
                    vec![]
                }
            } else if fetched.choices.len() == 1 {
                fetched.choices.clone()
            } else {
                vec![]
            };
            if a.list || paths.is_empty() {
                return print_listing(
                    ctx,
                    Some(&fetched.repository),
                    &format!(
                        "{} — select paths with --select PATH or --all",
                        fetched.repository.display_name()
                    ),
                    &fetched.choices,
                    &fetched.invalid,
                );
            }
            let mut names = BTreeMap::new();
            for pair in &a.local_names {
                let (path, name) = pair.split_once('=').context("expected PATH=NAME")?;
                let path = if path == "." { "" } else { path };
                anyhow::ensure!(
                    paths.iter().any(|p| p == path),
                    "{path} is not a selected skill path"
                );
                names.insert(path.to_owned(), name.into());
            }
            if let Some(name) = &a.name {
                if paths.len() != 1 {
                    bail!("--name requires exactly one selection")
                }
                names.insert(paths[0].clone(), name.clone());
            }
            let mut notices = Vec::new();
            let keys = fetched.install_with_progress(&ctx.ws, &paths, &names, &mut |message| {
                if message.starts_with("Warning:") || message.starts_with("Already installed:") {
                    notices.push(message.to_string());
                }
            })?;

            *changed = !keys.is_empty();
            let deployment = if a.deploy_to.is_empty() {
                None
            } else {
                let snap = ctx.ws.scan_for_links()?;
                let selected: Vec<_> = snap
                    .skills
                    .iter()
                    .filter(|r| {
                        r.status.is_present()
                            && (keys.contains(&r.key)
                                || r.source.as_ref().is_some_and(|s| {
                                    paths
                                        .iter()
                                        .any(|path| fetched.repository.matches_source(s, path))
                                }))
                    })
                    .map(|r| r.key.clone())
                    .collect();
                let plan = deploy::plan_deploy(&ctx.ws, &snap, &selected, &a.deploy_to)?;
                Some(execute_actions(ctx, &snap, &plan, false)?)
            };
            ctx.out(
                &serde_json::json!({"installed": keys, "actions": deployment.as_ref().map(|r| &r.actions).cloned().unwrap_or_default(), "deployment": deployment, "notices": notices}),
                || {
                    for notice in &notices {
                        println!("{notice}");
                    }
                    for key in &keys {
                        println!("installed {key}");
                    }
                    if let Some(report) = &deployment { print_deployment(report); }
                },
            )
        })();
        fetched.cleanup();
        return result;
    }
    anyhow::ensure!(
        a.source_name.is_none(),
        "--source-name applies to Git repositories and URL packages, not local skills"
    );
    if a.list
        && let install::InstallRef::Local(path) = &r
    {
        let shown = path.display();
        anyhow::ensure!(path.is_dir(), "{shown} is not a directory");
        let (choices, invalid) = skills::repository::find_skills(path, None, &mut |_| {})?;
        anyhow::ensure!(
            !choices.is_empty(),
            "no SKILL.md found in {shown}; dot-directories and symlinks are not searched"
        );
        // A local install takes one skill directory; --select and --all do not apply.
        let mut valid = choices.iter().filter(|p| !invalid.contains_key(*p));
        let hint = match (valid.next(), valid.next()) {
            (None, _) => "no valid skill to install".to_string(),
            (Some(only), None) if only.is_empty() => {
                format!("install it with: skills install {shown}")
            }
            _ => format!("install one by passing its directory: skills install {shown}/SKILL"),
        };
        return print_listing(ctx, None, &format!("{shown} — {hint}"), &choices, &invalid);
    }
    let key = install::install(&ctx.ws, &r, a.name.as_deref())?;
    *changed = true;
    let deployment = if a.deploy_to.is_empty() {
        None
    } else {
        let snap = ctx.ws.scan_for_links()?;
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, std::slice::from_ref(&key), &a.deploy_to)?;
        Some(execute_actions(ctx, &snap, &actions, false)?)
    };
    ctx.out(
        &serde_json::json!({"installed": key, "actions": deployment.as_ref().map(|r| &r.actions).cloned().unwrap_or_default(), "deployment": deployment}),
        || {
            println!("installed {key}");
            if let Some(report) = &deployment { print_deployment(report); }
        },
    )
}

fn print_listing(
    ctx: &Ctx,
    repository: Option<&skills::repository::Repository>,
    heading: &str,
    choices: &[String],
    invalid: &BTreeMap<String, String>,
) -> Result<()> {
    ctx.out(
        &serde_json::json!({"repository": repository, "choices": choices, "invalid": invalid, "installed": []}),
        || {
            println!("{heading}");
            for path in choices {
                let display = if path.is_empty() { "." } else { path };
                if let Some(error) = invalid.get(path) {
                    println!("{display} [invalid: {error}]");
                } else {
                    println!("{display}");
                }
            }
        },
    )
}

fn cmd_check(ctx: &Ctx, skill: Option<String>, all: bool, repo: Option<String>) -> Result<()> {
    let keys: Vec<String> = if let Some(alias) = repo {
        let snap = ctx.ws.inventory()?;
        anyhow::ensure!(
            snap.repositories.contains_key(&alias),
            "source not found: {alias}"
        );
        snap.skills
            .iter()
            .filter(|s| skills::repository::alias_of(&s.key) == Some(alias.as_str()))
            .map(|s| s.key.clone())
            .collect()
    } else if all {
        let snap = ctx.ws.inventory()?;
        snap.skills
            .iter()
            .filter(|s| {
                s.source
                    .as_ref()
                    .is_some_and(skills::meta::Source::is_remote)
            })
            .map(|s| s.key.clone())
            .collect()
    } else {
        vec![skill.context("pass a skill or --all")?]
    };
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for item in update::check_batch(&ctx.ws, &keys, &mut |message| eprintln!("{message}")) {
        match item.result {
            Ok(r) => results.push(r),
            Err(e) => {
                errors.push(serde_json::json!({"skill": item.key, "error": format!("{e:#}")}))
            }
        }
    }
    ctx.out(
        &serde_json::json!({"results": results, "errors": errors}),
        || {
            for r in &results {
                println!(
                    "{:<24} {}  {} -> {}",
                    r.skill,
                    if r.update_available {
                        "UPDATE"
                    } else {
                        "ok    "
                    },
                    r.installed
                        .as_deref()
                        .map(skills::meta::short_rev)
                        .unwrap_or("-"),
                    skills::meta::short_rev(&r.remote)
                );
            }
            for e in &errors {
                println!(
                    "{:<24} error: {}",
                    e["skill"].as_str().unwrap_or(""),
                    e["error"].as_str().unwrap_or("")
                );
            }
        },
    )?;
    anyhow::ensure!(errors.is_empty(), "{} skill check(s) failed", errors.len());
    Ok(())
}

fn cmd_update(ctx: &Ctx, a: UpdateArgs, changed: &mut bool) -> Result<()> {
    eprintln!("Scanning installed skills …");
    let snap = ctx.ws.inventory()?;
    let keys: Vec<String> = if let Some(alias) = &a.repo {
        anyhow::ensure!(
            snap.repositories.contains_key(alias),
            "source not found: {alias}"
        );
        snap.skills
            .iter()
            .filter(|s| skills::repository::alias_of(&s.key) == Some(alias.as_str()))
            .map(|s| s.key.clone())
            .collect()
    } else if a.all {
        snap.skills
            .iter()
            .filter(|s| {
                s.source
                    .as_ref()
                    .is_some_and(skills::meta::Source::is_remote)
            })
            .filter(|s| {
                matches!(
                    s.status,
                    SkillStatus::Repository
                        | SkillStatus::MissingBaseline
                        | SkillStatus::Modified
                        | SkillStatus::Unchecked
                )
            })
            .map(|s| s.key.clone())
            .collect()
    } else {
        vec![a.skill.clone().context("pass a skill or --all")?]
    };
    let take = if a.force {
        Some(Take::Upstream)
    } else {
        a.take
    };
    anyhow::ensure!(
        a.take_file.is_empty(),
        "choose --take local or --take upstream for the whole skill; per-file merging is not supported"
    );
    let per_file = BTreeMap::new();
    let mut report = Vec::new();
    let mut session = update::UpdateSession::default();
    let mut failed = 0;
    for (index, k) in keys.iter().enumerate() {
        eprintln!("[{}/{}] Updating {k} …", index + 1, keys.len());
        let prepared = match session.prepare(&snap, k, &mut |message| eprintln!("  {message}")) {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("  {k}: {error:#}");
                report.push(serde_json::json!({"skill": k, "result": "error", "error": format!("{error:#}")}));
                failed += 1;
                continue;
            }
        };
        let up_to_date = prepared.from_revision.as_deref() == Some(prepared.to_revision.as_str())
            && !prepared.needs_resolution();
        let mut entry = serde_json::to_value(&prepared)?;
        if up_to_date {
            entry["result"] = "up-to-date".into();
            prepared.cleanup();
        } else if a.dry_run {
            entry["result"] = "dry-run".into();
            prepared.cleanup();
        } else if prepared.needs_resolution() && take.is_none() {
            entry["result"] = "needs-resolution".into();
            failed += 1;
            prepared.cleanup();
        } else {
            let take = if prepared.status == "repository" {
                None
            } else {
                take
            };
            match update::apply(&ctx.ws, &prepared, take.unwrap_or_default(), &per_file) {
                Ok(()) => {
                    *changed |= take != Some(Take::Local);
                    entry["result"] = if take == Some(Take::Local) {
                        "skipped-local"
                    } else {
                        "updated"
                    }
                    .into()
                }
                Err(error) => {
                    prepared.cleanup();
                    entry["result"] = "error".into();
                    eprintln!("  {k}: {error:#}");
                    entry["error"] = format!("{error:#}").into();
                    failed += 1;
                }
            }
        }
        eprintln!("  {k}: {}", entry["result"].as_str().unwrap_or(""));
        report.push(entry);
    }
    ctx.out(&report, || {
        for e in &report {
            if let Some(new) = e["new_skills"].as_array()
                && !new.is_empty()
            {
                println!(
                    "New upstream skills (not installed): {}",
                    new.iter()
                        .filter_map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let skill = e["skill"].as_str().unwrap_or("");
            let result = e["result"].as_str().unwrap_or("");
            println!(
                "{skill:<24} {result}  {} -> {}",
                e["from_revision"]
                    .as_str()
                    .map(skills::meta::short_rev)
                    .unwrap_or("-"),
                e["to_revision"]
                    .as_str()
                    .map(skills::meta::short_rev)
                    .unwrap_or("-")
            );
            if result == "needs-resolution" || result == "dry-run" {
                if let Some(files) = e["files"].as_object() {
                    for (f, c) in files {
                        if c != "unchanged" {
                            println!("    {:<16} {f}", c.as_str().unwrap_or(""));
                        }
                    }
                }
                if result == "needs-resolution" {
                    println!("    pass --take local|upstream to choose for the whole skill");
                }
            }
        }
    })?;
    anyhow::ensure!(
        failed == 0,
        "{failed} skill update(s) failed or need a resolution choice"
    );
    Ok(())
}

fn resolve_agents(ctx: &Ctx, agents: &[String], all: bool) -> Result<Vec<String>> {
    if all {
        return Ok(ctx.ws.config.agent_keys());
    }
    if agents.is_empty() {
        bail!("pass --agent <key> or --all-agents");
    }
    Ok(agents.to_vec())
}

fn cmd_deploy(ctx: &Ctx, a: DeployArgs, on: bool) -> Result<()> {
    if a.skills.is_empty() {
        bail!("pass at least one skill");
    }
    if a.agents.is_empty() && !a.all_agents {
        return bundle::paired_deploy(
            ctx,
            skills::ops::paired::Selection::Skills(a.skills),
            on,
            a.dry_run,
        );
    }
    let agents = resolve_agents(ctx, &a.agents, a.all_agents)?;
    let snap = ctx.ws.scan_for_links()?;
    let actions = if on {
        deploy::plan_deploy(&ctx.ws, &snap, &a.skills, &agents)?
    } else {
        deploy::plan_undeploy(&ctx.ws, &snap, &a.skills, &agents)?
    };
    run_actions(ctx, &snap, &actions, a.dry_run)
}

#[derive(Debug, Serialize)]
struct DeploymentReport {
    dry_run: bool,
    applied: Option<usize>,
    actions: Vec<Action>,
    name_conflicts: Vec<deploy::NameConflict>,
    choices: Vec<serde_json::Value>,
    message: Option<String>,
}

fn execute_actions(
    ctx: &Ctx,
    planning_snap: &Snapshot,
    actions: &[Action],
    dry_run: bool,
) -> Result<DeploymentReport> {
    let fresh_snap;
    let snap = if dry_run {
        planning_snap
    } else {
        fresh_snap = ctx.ws.scan_for_links()?;
        &fresh_snap
    };
    if let Some(project) = &ctx.project {
        for agent in &ctx.ws.config.agents {
            paths::ensure_local_path(project, &agent.skills_path())?;
        }
    }
    let conflicts = deploy::name_conflicts(snap, actions);
    let mut pending = skills::ops::name_choices::Pending::for_actions(&ctx.ws, snap, actions)?;
    let mut rows = Vec::new();
    let mut selected = Vec::new();
    if let Some(pending) = &mut pending {
        for change in &mut pending.changes {
            change.project = ctx.project.clone();
        }
        let mut supplied = BTreeMap::new();
        for input in &ctx.choices {
            let (selector, value) = input
                .split_once('=')
                .context("expected --choose AGENT/NAME=VALUE")?;
            anyhow::ensure!(
                supplied.insert(selector, value).is_none(),
                "duplicate choice: {selector}"
            );
        }
        for group in &pending.groups {
            let agent = pending
                .changes
                .iter()
                .find(|c| {
                    std::fs::canonicalize(c.agent.skills_path())
                        .unwrap_or_else(|_| c.agent.skills_path())
                        == group.directory
                })
                .context("conflict target is unavailable")?;
            let selector = format!("{}/{}", agent.agent.key, group.name);
            let options: Vec<_> = group.candidates.iter().map(|candidate| {
                let value = match &candidate.key {
                    Some(key) => format!("skill:{key}"),
                    None => format!("entry:{}", candidate.path.file_name().unwrap().to_string_lossy()),
                };
                serde_json::json!({"value": value, "skill": candidate.key, "path": candidate.path, "agent_owned": candidate.archive_hash.is_some()})
            }).collect();
            let choice = supplied.remove(selector.as_str());
            let index = if let Some(value) = choice {
                if value == "none" {
                    None
                } else {
                    Some(options.iter().position(|option| option["value"] == value)
                        .with_context(|| format!("invalid choice for {selector}: {value}; use --dry-run to list values"))?)
                }
            } else {
                None
            };
            if !ctx.choices.is_empty() {
                anyhow::ensure!(
                    choice.is_some(),
                    "missing --choose {selector}=VALUE; choose every conflict"
                );
                let archives = group
                    .candidates
                    .iter()
                    .enumerate()
                    .any(|(i, c)| c.archive_hash.is_some() && index != Some(i));
                anyhow::ensure!(
                    dry_run || !archives || ctx.archive_conflicts,
                    "{selector} excludes Agent-owned content; pass --archive-conflicts to move it into .skills-manager-backups"
                );
            }
            selected.push(index);
            rows.push(serde_json::json!({"selector": selector, "directory": group.directory, "candidates": options, "none": "none", "selected": choice}));
        }
        anyhow::ensure!(
            supplied.is_empty(),
            "unknown conflict selector(s): {}",
            supplied.keys().copied().collect::<Vec<_>>().join(", ")
        );
        if !dry_run && !ctx.choices.is_empty() {
            let (message, _) = pending.apply(&ctx.ws, &selected)?;
            return Ok(DeploymentReport {
                dry_run,
                applied: None,
                actions: vec![],
                name_conflicts: conflicts,
                choices: rows,
                message: Some(message),
            });
        }
    } else {
        anyhow::ensure!(
            ctx.choices.is_empty(),
            "no matching deployment conflicts; remove --choose and review the current plan"
        );
    }
    let resolved = if dry_run && ctx.same_name.is_none() {
        actions.to_vec()
    } else {
        deploy::resolve_names(snap, actions, ctx.same_name.as_deref())?
    };
    let applied = if dry_run {
        if pending.is_none() {
            deploy::preflight(&resolved)?;
        } else {
            // Links that take part in a name conflict are left out: a choice
            // may drop them or remove the entry they collide with, and
            // --same-name replace unlinks that entry in this same plan, so
            // their destination cannot be judged here. Every other action
            // applies whatever is chosen and has to pass now. A blocker at a
            // contested destination itself is therefore reported only by the
            // real run.
            let settled: Vec<_> = resolved
                .iter()
                .filter(|action| {
                    !matches!(action, Action::Link { agent, skill, .. }
                        if conflicts.iter().any(|c| &c.agent == agent && &c.skill == skill))
                })
                .cloned()
                .collect();
            deploy::preflight(&settled)?;
        }
        0
    } else {
        deploy::apply(&resolved)?
    };
    Ok(DeploymentReport {
        dry_run,
        applied: Some(applied),
        actions: resolved,
        name_conflicts: conflicts,
        choices: rows,
        message: None,
    })
}

fn print_deployment(report: &DeploymentReport) {
    if let Some(message) = &report.message {
        println!("{}", plain_text(message, true));
        return;
    }
    for action in &report.actions {
        println!("{}", plain_text(&action.describe(), true));
    }
    for group in &report.choices {
        println!(
            "conflict {}: choose {} or none",
            plain_text(group["selector"].as_str().unwrap_or(""), true),
            group["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["value"].as_str())
                .map(|value| plain_text(value, true))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    if report.dry_run {
        println!(
            "dry run: {} change(s) not applied",
            report.actions.iter().filter(|a| a.is_change()).count()
        );
    } else {
        println!("applied {} change(s)", report.applied.unwrap_or_default());
    }
}

fn run_actions(
    ctx: &Ctx,
    planning_snap: &Snapshot,
    actions: &[Action],
    dry_run: bool,
) -> Result<()> {
    let report = execute_actions(ctx, planning_snap, actions, dry_run)?;
    ctx.out(&report, || print_deployment(&report))
}

fn cmd_agents(ctx: &Ctx, c: Option<AgentsCommand>) -> Result<()> {
    match c.unwrap_or(AgentsCommand::List) {
        AgentsCommand::Catalog => ctx.out(&skills::agents::BUILTINS, || {
            for a in skills::agents::BUILTINS {
                println!("{:<18} {:<28} {}", a.key, a.global_dir, a.local_dir);
            }
        }),
        AgentsCommand::Add { agent, dir } => {
            let entry = match (&ctx.project, dir) {
                (Some(project), Some(dir)) => {
                    let path = project.join(paths::expand_tilde(&dir));
                    paths::ensure_local_path(project, &path)?;
                    skills::config::AgentConfig {
                        key: agent.clone(),
                        name: agent,
                        skills_dir: path.display().to_string(),
                    }
                }
                (Some(project), None) => skills::ops::targets::candidates(&ctx.ws, Some(project))?
                    .into_iter()
                    .find(|a| skills::ops::targets::product_key(a) == agent)
                    .with_context(|| {
                        format!("unknown built-in agent: {agent}; use agents catalog or --dir")
                    })?,
                (None, Some(skills_dir)) => skills::config::AgentConfig {
                    key: agent.clone(),
                    name: agent,
                    skills_dir: paths::contract_tilde(&skills::util::normalize(
                        &std::env::current_dir()?.join(paths::expand_tilde(&skills_dir)),
                    )),
                },
                (None, None) => skills::agents::BUILTINS
                    .iter()
                    .find(|a| a.key == agent)
                    .with_context(|| {
                        format!("unknown built-in agent: {agent}; use agents catalog or --dir")
                    })?
                    .config(false),
            };
            skills::config::Config::add_agent(&ctx.ws.root, &entry, false)?;
            ctx.out(&entry, || {
                println!("added {}: {}", entry.key, entry.skills_dir)
            })
        }
        AgentsCommand::List => {
            let rows: Vec<serde_json::Value> = ctx
                .ws
                .config
                .agents
                .iter()
                .map(|a| serde_json::json!({"key": a.key, "name": a.display_name(), "skills_dir": a.skills_dir}))
                .collect();
            ctx.out(&rows, || {
                for a in &ctx.ws.config.agents {
                    println!("{:<10} {:<14} {}", a.key, a.display_name(), a.skills_dir);
                }
            })
        }
        AgentsCommand::Status { agent } => {
            let snap = ctx.ws.inventory()?;
            let reports: Vec<_> = snap
                .agents
                .iter()
                .filter(|a| agent.as_deref().map(|k| k == a.key).unwrap_or(true))
                .collect();
            if agent.is_some() && reports.is_empty() {
                bail!("unknown agent");
            }
            ctx.out(&reports, || {
                for a in &reports {
                    print_agent(a);
                }
            })
        }
        AgentsCommand::Clean {
            agent,
            skills,
            dry_run,
            yes,
        } => {
            let snap = ctx.ws.scan_for_links()?;
            let actions = deploy::plan_clean(&ctx.ws, &snap, &agent, &skills)?;
            gate(&actions, dry_run, yes, "cleaning removes links")?;
            run_actions(ctx, &snap, &actions, dry_run)
        }
        AgentsCommand::RemoveLink {
            agent,
            name,
            dry_run,
            yes,
        } => run_foreign_link(
            ctx,
            &agent,
            &name,
            skills::ops::agent_links::Repair::Remove,
            dry_run,
            yes,
        ),
        AgentsCommand::AdoptLink {
            agent,
            name,
            dry_run,
            yes,
        } => run_foreign_link(
            ctx,
            &agent,
            &name,
            skills::ops::agent_links::Repair::Adopt,
            dry_run,
            yes,
        ),
        AgentsCommand::Relink {
            agent,
            skills,
            dry_run,
            yes,
        } => {
            let snap = ctx.ws.scan_for_links()?;
            let actions = deploy::plan_relink(&ctx.ws, &snap, &agent, &skills)?;
            gate(
                &actions,
                dry_run,
                yes,
                "relinking deletes the agent's own copies",
            )?;
            run_actions(ctx, &snap, &actions, dry_run)
        }
    }
}

fn run_foreign_link(
    ctx: &Ctx,
    agent: &str,
    name: &str,
    operation: skills::ops::agent_links::Repair,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    let plan = skills::ops::agent_links::plan(&ctx.ws, agent, name, operation)?;
    if dry_run {
        return ctx.out(&plan, || {
            println!(
                "{operation:?} {} -> {}; external target will be preserved",
                plan.path.display(),
                plan.target.display()
            )
        });
    }
    if !yes {
        bail!("changing an agent link requires --yes (or --dry-run to preview)");
    }
    let message = plan.apply(&ctx.ws)?;
    ctx.out(
        &serde_json::json!({"message": message, "plan": plan}),
        || println!("{message}"),
    )
}

/// The `--yes` check for a plan that deletes something. A plan with nothing
/// in it but skips is let through without the flag: there is nothing to
/// consent to, and the skips are the answer being asked for.
fn gate(actions: &[Action], dry_run: bool, yes: bool, what: &str) -> Result<()> {
    if !dry_run && !yes && actions.iter().any(|a| a.is_change()) {
        bail!("{what}; re-run with --yes (or --dry-run to preview)");
    }
    Ok(())
}

fn cmd_preset(ctx: &Ctx, c: PresetCommand) -> Result<()> {
    let store = &ctx.ws.presets;
    match c {
        PresetCommand::Color { name, color } => {
            let message = edit::preset_color(&ctx.ws, &name, color.as_deref())?;
            ctx.out(
                &serde_json::json!({"preset": store.load(&name)?, "message": message}),
                || println!("{message}"),
            )
        }

        PresetCommand::List => {
            let list = store.list()?;
            ctx.out(&list, || {
                for p in &list {
                    println!("{:<20} {:>3} skills", p.name, p.members().len());
                }
            })
        }
        PresetCommand::Show { name } => {
            let p = store
                .load(&name)?
                .with_context(|| format!("no such preset: {name}"))?;
            ctx.out(&p, || {
                println!("{}", toml::to_string_pretty(&p).unwrap_or_default());
            })
        }
        PresetCommand::Create {
            name,
            description,
            skills,
            tags,
        } => {
            let mut selected = skills;
            selected.extend(skills::preset::tag_members(&ctx.ws.load_config()?, &tags)?);
            history::preset_create_with(&ctx.ws, &name, description.as_deref(), selected)?;
            let p = store.load(&name)?.context("preset was not saved")?;
            ctx.out(&p, || println!("created preset {name}"))
        }
        PresetCommand::Delete { name, yes } => {
            if !yes {
                bail!("refusing to delete preset {name} without --yes");
            }
            history::preset_delete(&ctx.ws, &name)?;
            ctx.out(&serde_json::json!({"deleted": name}), || {
                println!("deleted preset {name}")
            })
        }
        PresetCommand::Add { name, skills, tags } => {
            let mut selected = skills;
            selected.extend(skills::preset::tag_members(&ctx.ws.load_config()?, &tags)?);
            history::preset_edit(&ctx.ws, &name, |members| members.extend(selected))?;
            let p = store.load(&name)?.context("preset was not saved")?;
            ctx.out(&p, || println!("{name}: {}", p.skills.join(", ")))
        }
        PresetCommand::Remove { name, skills, tags } => {
            let mut selected = skills;
            selected.extend(skills::preset::tag_members(&ctx.ws.load_config()?, &tags)?);
            history::preset_edit(&ctx.ws, &name, |members| {
                members.retain(|s| !selected.contains(s))
            })?;
            let p = store.load(&name)?.context("preset was not saved")?;
            ctx.out(&p, || println!("{name}: {}", p.skills.join(", ")))
        }
        PresetCommand::Deploy {
            name,
            agents,
            all_agents,
            dry_run,
        } => preset_links(ctx, &name, &agents, all_agents, dry_run, true),
        PresetCommand::Undeploy {
            name,
            agents,
            all_agents,
            dry_run,
        } => preset_links(ctx, &name, &agents, all_agents, dry_run, false),
        // Both go through the same functions the TUI uses, so the message and
        // the config follow-through are the same from either side.
        PresetCommand::Rename { old, new, merge } => {
            let exists = store.conflicts(&old, &new)?;
            if exists && !merge {
                bail!("preset {new} already exists; pass --merge to merge {old} into it");
            }
            let (message, _) = if exists {
                history::preset_merge(&ctx.ws, &old, &new)?
            } else {
                history::preset_rename(&ctx.ws, &old, &new)?
            };
            ctx.out(
                &serde_json::json!({"renamed": {"from": old, "to": new}, "message": message}),
                || println!("{message}"),
            )
        }
        PresetCommand::Describe { name, text } => {
            let (message, _) = history::preset_description_edit(&ctx.ws, &name, text.as_deref())?;
            let p = store
                .load(&name)?
                .with_context(|| format!("no such preset: {name}"))?;
            ctx.out(
                &serde_json::json!({"preset": p, "message": message}),
                || println!("{message}"),
            )
        }
    }
}

fn preset_links(
    ctx: &Ctx,
    name: &str,
    agents: &[String],
    all_agents: bool,
    dry_run: bool,
    on: bool,
) -> Result<()> {
    let p = ctx
        .ws
        .presets
        .load(name)?
        .with_context(|| format!("no such preset: {name}"))?;
    let targets = resolve_agents(ctx, agents, all_agents)?;
    let snap = ctx.ws.scan_for_links()?;
    let actions = if on {
        deploy::plan_preset_activate(&ctx.ws, &snap, &p, &targets)?
    } else {
        deploy::plan_preset_deactivate(&ctx.ws, &snap, &p, &targets)?
    };
    run_actions(ctx, &snap, &actions, dry_run)
}

#[cfg(test)]
mod tui_library_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn init_writes_a_commented_config_and_refuses_to_replace_it() {
        let temp = skills::ops::DownloadDir::new("cli-commented-init").unwrap();
        cmd_init(temp.path(), false, false).unwrap();
        let path = skills::config::Config::path(temp.path());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Skills Manager configuration"));
        assert!(text.contains("[sync]"));
        assert!(
            cmd_init(temp.path(), false, false)
                .unwrap_err()
                .to_string()
                .contains("config already exists")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    fn deploy_fixture(name: &str) -> (skills::ops::DownloadDir, Ctx, PathBuf) {
        let temp = skills::ops::DownloadDir::new(name).unwrap();
        let root = temp.path().join("library");
        let agent = temp.path().join("agent");
        std::fs::create_dir(&root).unwrap();
        skills::config::Config {
            agents: vec![skills::config::AgentConfig {
                key: "agent".into(),
                name: "Agent".into(),
                skills_dir: agent.display().to_string(),
            }],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let skill = root.join("one");
        std::fs::create_dir(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: shared\n---\n").unwrap();
        let ctx = Ctx {
            project: None,
            ws: Workspace::open(&root).unwrap(),
            same_name: None,
            choices: vec![],
            archive_conflicts: false,
            json: false,
        };
        (temp, ctx, agent)
    }

    #[test]
    fn apply_revalidation_catches_a_name_conflict_introduced_after_planning() {
        let (_temp, ctx, agent) = deploy_fixture("cli-fresh-conflict");
        let snap = ctx.ws.scan().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        std::fs::create_dir_all(agent.join("other")).unwrap();
        std::fs::write(agent.join("other/SKILL.md"), "---\nname: shared\n---\n").unwrap();

        let error = run_actions(&ctx, &snap, &actions, false).unwrap_err();
        assert!(error.to_string().contains("skill name conflict"));
        assert!(!agent.join("shared").exists());
    }

    #[test]
    fn apply_revalidation_catches_a_skill_removed_after_planning() {
        let (_temp, ctx, agent) = deploy_fixture("cli-fresh-removed");
        let snap = ctx.ws.scan().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        std::fs::remove_dir_all(ctx.ws.root.join("one")).unwrap();

        assert!(run_actions(&ctx, &snap, &actions, false).is_err());
        assert!(!agent.join("shared").exists());
    }

    #[test]
    fn apply_revalidation_refuses_agent_directory_symlink_before_deploying() {
        let (temp, ctx, agent) = deploy_fixture("cli-fresh-agent-deploy");
        let snap = ctx.ws.scan().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        let redirected = temp.path().join("redirected");
        std::fs::create_dir(&redirected).unwrap();
        std::os::unix::fs::symlink(&redirected, &agent).unwrap();

        let error = run_actions(&ctx, &snap, &actions, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Agent directory became a symlink; refresh before deploying"
        );
        assert!(!redirected.join("shared").exists());
    }

    #[test]
    fn apply_revalidation_refuses_agent_directory_symlink_before_relinking() {
        let (temp, ctx, agent) = deploy_fixture("cli-fresh-agent-relink");
        std::fs::create_dir_all(agent.join("shared")).unwrap();
        std::fs::copy(
            ctx.ws.root.join("one/SKILL.md"),
            agent.join("shared/SKILL.md"),
        )
        .unwrap();
        let snap = ctx.ws.scan().unwrap();
        let actions = deploy::plan_relink(&ctx.ws, &snap, "agent", &["shared".into()]).unwrap();
        let redirected = temp.path().join("redirected");
        std::fs::rename(&agent, &redirected).unwrap();
        std::os::unix::fs::symlink(&redirected, &agent).unwrap();

        let error = run_actions(&ctx, &snap, &actions, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Agent directory became a symlink; refresh before deploying"
        );
        assert!(redirected.join("shared").is_dir());
        assert!(!redirected.join("shared").is_symlink());
    }

    #[test]
    fn apply_revalidation_refuses_agent_directory_symlink_before_undeploying() {
        let (temp, ctx, agent) = deploy_fixture("cli-fresh-agent-undeploy");
        std::fs::create_dir(&agent).unwrap();
        std::os::unix::fs::symlink(ctx.ws.root.join("one"), agent.join("shared")).unwrap();
        let snap = ctx.ws.scan().unwrap();
        let actions =
            deploy::plan_undeploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        let redirected = temp.path().join("redirected");
        std::fs::rename(&agent, &redirected).unwrap();
        std::os::unix::fs::symlink(&redirected, &agent).unwrap();

        let error = run_actions(&ctx, &snap, &actions, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Agent directory became a symlink; refresh before undeploying"
        );
        assert!(redirected.join("shared").is_symlink());
    }

    #[test]
    fn explicit_choices_match_tui_keep_archive_and_keep_none() {
        let (_temp, mut ctx, agent) = deploy_fixture("cli-explicit-choices");
        std::fs::create_dir_all(agent.join("owned")).unwrap();
        std::fs::write(
            agent.join("owned/SKILL.md"),
            "---\nname: shared\n---\nowned",
        )
        .unwrap();
        let snap = ctx.ws.scan_for_links().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        let report = execute_actions(&ctx, &snap, &actions, true).unwrap();
        assert_eq!(report.choices[0]["selector"], "agent/shared");
        assert!(agent.join("owned/SKILL.md").exists());
        ctx.choices = vec!["agent/shared=entry:owned".into()];
        execute_actions(&ctx, &snap, &actions, false).unwrap();
        assert!(!agent.join("shared").exists());
        ctx.choices = vec!["agent/shared=skill:one".into()];
        assert!(
            execute_actions(&ctx, &snap, &actions, false)
                .unwrap_err()
                .to_string()
                .contains("--archive-conflicts")
        );
        assert!(agent.join("owned/SKILL.md").exists());
        ctx.archive_conflicts = true;
        execute_actions(&ctx, &snap, &actions, false).unwrap();
        assert!(!agent.join("owned").exists());
        assert_eq!(
            agent.join("shared").canonicalize().unwrap(),
            ctx.ws.root.join("one")
        );
        assert!(
            agent
                .parent()
                .unwrap()
                .join(".skills-manager-backups")
                .exists()
        );
        std::fs::create_dir(ctx.ws.root.join("two")).unwrap();
        std::fs::copy(
            ctx.ws.root.join("one/SKILL.md"),
            ctx.ws.root.join("two/SKILL.md"),
        )
        .unwrap();
        let snap = ctx.ws.scan_for_links().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["two".into()], &["agent".into()]).unwrap();
        ctx.choices = vec!["agent/shared=none".into()];
        execute_actions(&ctx, &snap, &actions, false).unwrap();
        assert!(!agent.join("shared").exists());
        assert!(ctx.ws.root.join("one/SKILL.md").exists());
        assert!(ctx.ws.root.join("two/SKILL.md").exists());
    }

    #[test]
    fn incomplete_or_unknown_conflict_choices_make_no_changes() {
        let (_temp, mut ctx, agent) = deploy_fixture("cli-invalid-choices");
        std::fs::create_dir_all(agent.join("owned")).unwrap();
        std::fs::write(
            agent.join("owned/SKILL.md"),
            "---\nname: shared\n---\nowned",
        )
        .unwrap();
        let snap = ctx.ws.scan_for_links().unwrap();
        let actions =
            deploy::plan_deploy(&ctx.ws, &snap, &["one".into()], &["agent".into()]).unwrap();
        for choice in [
            "unknown/shared=none",
            "agent/shared=skill:missing",
            "invalid",
        ] {
            ctx.choices = vec![choice.into()];
            assert!(execute_actions(&ctx, &snap, &actions, false).is_err());
            assert!(agent.join("owned/SKILL.md").exists());
            assert!(!agent.join("shared").exists());
        }
    }

    #[test]
    fn project_launch_selects_deployment_context_without_opening_a_second_library() {
        let base = std::env::temp_dir().join(format!("skills-tui-library-{}", std::process::id()));
        let root = base.join("library");
        let project = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        skills::config::Config {
            agents: vec![],
            ..Default::default()
        }
        .save(&root)
        .unwrap();
        let cli = Cli::parse_from([
            "skills",
            "--root",
            root.to_str().unwrap(),
            "--project",
            project.to_str().unwrap(),
        ]);
        assert_eq!(cli.workspace().unwrap().root, root.canonicalize().unwrap());
        let ws = cli.tui_workspace().unwrap();
        assert_eq!(ws.root, root.canonicalize().unwrap());
        assert!(ws.project.is_none());
        assert!(!project.join(".agents").exists());
        std::fs::remove_dir_all(base).unwrap();
    }
}
