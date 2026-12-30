use super::Ctx;
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use skills::{
    Workspace,
    bundle::{self, Bundle, Kind},
    ops::{
        MutationScope,
        paired::{self, Selection},
    },
    util::display_safe,
};
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct Members {
    /// Library keys, including local/... or repos/ALIAS/NAME
    keys: Vec<String>,
    /// Include the current members of this preset
    #[arg(long)]
    preset: Vec<String>,
    /// Subdirectory inside the Router, e.g. docs/review. Omit for the root
    #[arg(long, alias = "dir", default_value = "")]
    branch: String,
}
impl Members {
    fn resolve(self, ws: &Workspace, allow_empty: bool) -> Result<(String, Vec<String>)> {
        let mut keys = self.keys;
        for name in self.preset {
            keys.extend(
                ws.presets
                    .load(&name)?
                    .with_context(|| format!("no such preset: {name}"))?
                    .skills,
            );
        }
        ensure!(
            allow_empty || !keys.is_empty(),
            "pass a Library key or --preset NAME"
        );
        Ok((self.branch, keys))
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List Routers
    List,
    /// Create a Router, empty or from Library keys and/or presets
    ///
    /// A leading `router` or `tree` word from older versions is still accepted.
    Create {
        name: String,
        /// One line describing the responsibility and when to use it
        #[arg(long, short)]
        description: String,
        #[command(flatten)]
        members: Members,
    },
    /// Add members to the root or to a subdirectory
    Add {
        name: String,
        #[command(flatten)]
        members: Members,
    },
    /// Create an empty subdirectory, e.g. docs/review
    Mkdir { name: String, path: String },
    /// Remove keys from every subdirectory, or just the exact --branch.
    /// A subdirectory stays when its last member leaves
    Remove {
        name: String,
        #[arg(required_unless_present = "all")]
        keys: Vec<String>,
        #[arg(long, alias = "dir")]
        branch: Option<String>,
        /// Remove the whole --branch subdirectory and everything below it
        #[arg(long, requires = "branch", conflicts_with = "keys")]
        all: bool,
    },
    /// Move keys between subdirectories, or a whole subdirectory when no key is given
    Move {
        name: String,
        keys: Vec<String>,
        /// Where the keys are now, or the subdirectory to move. Omit for the root
        #[arg(long, alias = "dir", default_value = "")]
        branch: String,
        /// Destination subdirectory. Pass "" for the root
        #[arg(long)]
        to: String,
    },
    /// Rename a Router. Undeploy it first; its links carry the old name
    Rename { name: String, new_name: String },
    /// Change the one-line description and regenerate the entry
    Describe { name: String, description: String },
    /// Delete a Router. Members stay in the Library
    Delete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Show the current index, including unavailable members
    Show { name: String },
    /// Rebuild the local index from source headers
    Refresh { name: String },
    /// List the subdirectories one level below the root or --branch
    Branches {
        name: String,
        #[arg(long, alias = "dir", default_value = "")]
        branch: String,
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// Match a task locally without loading member bodies
    Find {
        name: String,
        task: String,
        /// Search only this subdirectory and everything below it
        #[arg(long, alias = "dir", default_value = "")]
        branch: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Resolve the Library from a deployed entry directory
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// Read exactly one member by Library key
    Load {
        name: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// Link only this entry in .agents/skills and .claude/skills
    Deploy {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove just the links for this entry
    Undeploy {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
}

impl Command {
    pub fn scope(&self) -> Option<MutationScope> {
        match self {
            Self::Create { .. }
            | Self::Add { .. }
            | Self::Mkdir { .. }
            | Self::Remove { .. }
            | Self::Move { .. }
            | Self::Rename { .. }
            | Self::Describe { .. }
            | Self::Delete { .. } => Some(MutationScope::Library),
            Self::Deploy { dry_run: false, .. } | Self::Undeploy { dry_run: false, .. } => {
                Some(MutationScope::Deployment)
            }
            _ => None,
        }
    }
    pub fn entry_root(&self) -> Result<Option<PathBuf>> {
        match self {
            Self::Find {
                name,
                from: Some(path),
                ..
            }
            | Self::Load {
                name,
                from: Some(path),
                ..
            }
            | Self::Branches {
                name,
                from: Some(path),
                ..
            } => {
                let dir = std::fs::canonicalize(path)?;
                let root = dir.ancestors().nth(3).context("invalid bundle path")?;
                ensure!(
                    bundle::directory(root, name)? == dir,
                    "--from must point to this bundle's directory"
                );
                Ok(Some(root.into()))
            }
            _ => Ok(None),
        }
    }
}

pub fn paired_deploy(ctx: &Ctx, selection: Selection, install: bool, dry_run: bool) -> Result<()> {
    ensure!(
        ctx.same_name.is_none() && ctx.choices.is_empty(),
        "use --agent to resolve deployment conflicts explicitly"
    );
    let plan = paired::plan(&ctx.ws, selection, ctx.project.as_deref(), install)?;
    if !dry_run {
        plan.apply(&ctx.ws)?;
    }
    ctx.out(&serde_json::json!({"dry_run":dry_run,"project":plan.project,"destinations":plan.destinations,"notices":plan.notices,"actions":plan.actions}),||{
        for line in plan.lines(){println!("{}",display_safe(&line));}
    })
}

/// Global links plus the ones in the current or given project.
fn installed(ctx: &Ctx, name: &str) -> Result<Vec<String>> {
    let cwd = std::env::current_dir().ok();
    let project = ctx.project.as_deref().or(cwd.as_deref());
    let mut links = paired::installed(&ctx.ws, name, None).unwrap_or_default();
    if let Some(dir) = project {
        links.extend(paired::installed(&ctx.ws, name, Some(dir)).unwrap_or_default());
    }
    links.dedup();
    Ok(links
        .iter()
        .map(|path| path.display().to_string())
        .collect())
}

pub fn run(ctx: &Ctx, command: Command) -> Result<()> {
    let ws = &ctx.ws;
    let root = &ws.root;
    let save = |bundle: Bundle, old: Option<&Bundle>| {
        let index = bundle.save(ws, old)?;
        ctx.out(&bundle, || {
            println!("Router {} · {} members", bundle.name, index.members.len())
        })
    };
    match command {
        Command::List => {
            let list = bundle::list(root)?;
            ctx.out(&list, || {
                for item in &list {
                    println!("Router {} · {}", item.name, item.keys().len())
                }
            })
        }
        Command::Create {
            mut name,
            description,
            mut members,
        } => {
            let mut kind = Kind::Router;
            if !members.keys.is_empty() && matches!(name.as_str(), "router" | "tree") {
                if name == "tree" {
                    kind = Kind::Tree;
                }
                name = members.keys.remove(0);
            }
            let (branch, keys) = members.resolve(ws, true)?;
            let mut bundle = Bundle::new(name, kind, description);
            if !keys.is_empty() {
                bundle.add(&branch, &keys);
            }
            save(bundle, None)
        }
        Command::Add { name, members } => {
            let (branch, keys) = members.resolve(ws, false)?;
            let old = Bundle::open(root, &name)?;
            let mut bundle = old.clone();
            bundle.add(&branch, &keys);
            save(bundle, Some(&old))
        }
        Command::Mkdir { name, path } => {
            let path = path.trim_matches('/');
            let old = Bundle::open(root, &name)?;
            ensure!(
                !path.is_empty() && !old.branches.keys().any(|p| bundle::in_branch(p, path)),
                "subdirectory {path:?} already exists or is not a path like docs/review"
            );
            let mut bundle = old.clone();
            bundle.add(path, &[]);
            save(bundle, Some(&old))
        }
        Command::Remove {
            name,
            keys,
            branch,
            all,
        } => {
            let old = Bundle::open(root, &name)?;
            let mut bundle = old.clone();
            if all {
                bundle.remove_branch(branch.as_deref().unwrap_or_default())?;
            } else {
                bundle.remove(branch.as_deref(), &keys)?;
            }
            save(bundle, Some(&old))
        }
        Command::Move {
            name,
            keys,
            branch,
            to,
        } => {
            let old = Bundle::open(root, &name)?;
            let mut bundle = old.clone();
            if keys.is_empty() {
                bundle.move_branch(&branch, &to)?;
            } else {
                bundle.move_keys(&branch, &to, &keys)?;
            }
            save(bundle, Some(&old))
        }
        Command::Rename { name, new_name } => {
            let links = installed(ctx, &name)?;
            ensure!(
                links.is_empty(),
                "undeploy {name} first: {}",
                display_safe(&links.join(", "))
            );
            let bundle = bundle::replace(ws, &name, &new_name, None)?;
            ctx.out(&bundle, || println!("Renamed {name} to {new_name}"))
        }
        Command::Describe { name, description } => {
            let bundle = bundle::replace(ws, &name, &name, Some(&description))?;
            ctx.out(&bundle, || println!("Updated {name}"))
        }
        Command::Delete { name, yes } => {
            ensure!(yes, "pass --yes to delete Router {name}");
            let links = installed(ctx, &name)?;
            ensure!(
                links.is_empty(),
                "undeploy {name} first: {}",
                display_safe(&links.join(", "))
            );
            bundle::delete(ws, &name)?;
            ctx.out(&serde_json::json!({"deleted": name}), || {
                println!("Deleted Router {name}")
            })
        }
        Command::Show { ref name } | Command::Refresh { ref name } => {
            let bundle = Bundle::open(root, name)?;
            let index = bundle.index(root, matches!(command, Command::Refresh { .. }))?;
            ctx.out(&index, || {
                println!(
                    "Router {name} · {} members · {} refreshed",
                    index.members.len(),
                    index.refreshed
                );
                for m in &index.members {
                    println!(
                        "{}  {}  {:?}\n  {}\n  {}",
                        m.key,
                        m.name,
                        m.branches,
                        display_safe(&m.description),
                        m.path.display()
                    );
                }
                for (key, reason) in &index.unavailable {
                    println!("Unavailable {key}: {reason}");
                }
            })
        }
        Command::Branches { name, branch, .. } => {
            let bundle = Bundle::open(root, &name)?;
            let children = bundle.children(&branch);
            ctx.out(&children, || {
                for (path, count) in &children {
                    println!("{path} · {count}")
                }
            })
        }
        Command::Find {
            name,
            task,
            branch,
            limit,
            ..
        } => {
            ensure!(limit > 0, "limit must be positive");
            let bundle = Bundle::open(root, &name)?;
            let index = bundle.index(root, false)?;
            let matches = index.find(&task, &branch, limit);
            ctx.out(&matches, || {
                println!("{}", matches.status);
                for hit in &matches.hits {
                    let m = hit.member;
                    println!(
                        "{}  {}  {}\n  {}\n  {}",
                        hit.score,
                        display_safe(&m.key),
                        m.name,
                        display_safe(&m.description),
                        display_safe(&m.path.to_string_lossy())
                    );
                }
                if !index.unavailable.is_empty() {
                    println!(
                        "{} unavailable. See skills bundle show {name}",
                        index.unavailable.len()
                    );
                }
            })
        }
        Command::Load { name, key, .. } => {
            let (path, text) = Bundle::open(root, &name)?.load(root, &key)?;
            ctx.out(
                &serde_json::json!({"key":key,"path":path,"content":text}),
                || {
                    eprintln!("Source {}", display_safe(&path.to_string_lossy()));
                    print!("{text}");
                },
            )
        }
        Command::Deploy { name, dry_run } => {
            paired_deploy(ctx, Selection::Bundle(name), true, dry_run)
        }
        Command::Undeploy { name, dry_run } => {
            paired_deploy(ctx, Selection::Bundle(name), false, dry_run)
        }
    }
}
