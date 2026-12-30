//! Router tab: every Router with its subdirectories and members.
//!
//! Creating, filling, moving, testing, reading and deploying all start here,
//! with or without a Library selection. Writes go through the same `Bundle`
//! operations as the CLI; this page only keeps a cursor and the open index.

use super::{SplitFocus, View, filter::Filter, wheel};
use crate::tui::{
    app::{Action, Ctx, Hints},
    components::{
        context_menu::{Command, Item, Request, Target},
        layout::split_panes,
    },
    deploy_picker::DeployPicker,
    modal::Modal,
    reader::Reader,
    widgets::{self, Input, ListNav, PopupClass, PopupSurface, fit},
};
use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{List, ListItem, Paragraph, Wrap},
};
use skills::{
    bundle::{self, Bundle, Index, Kind, in_branch},
    history,
    ops::paired,
    paths,
    reconcile::DeployState,
    search::TextDocument,
    util::display_safe,
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
};

#[derive(Clone, PartialEq, Eq, Debug)]
enum Row {
    Up,
    Dir(String, usize),
    /// Key, the subdirectory to show beside it in flattened results, and a match score.
    Member(String, Option<String>, Option<u64>),
}

enum Ask {
    Name,
    Purpose(String),
    Rename(String),
    Describe(String),
    NewDir,
    MoveKeys(Vec<String>),
    MoveDir(String),
    Filter,
    Test,
}
impl Ask {
    fn label(&self) -> String {
        match self {
            Self::Name => "New Router · name, e.g. writing-tools".into(),
            Self::Purpose(_) => "What does it do? When should an agent use it?".into(),
            Self::Rename(name) => format!("Rename Router {name}"),
            Self::Describe(name) => format!("Description of {name}"),
            Self::NewDir => "New subdirectory · e.g. docs/review".into(),
            Self::MoveKeys(keys) => format!(
                "Move {} to subdirectory · empty for the root",
                count(keys.len(), "skill")
            ),
            Self::MoveDir(dir) => format!("Move or rename {dir} · new path, empty for the root"),
            Self::Filter => "Filter members by name, key or description".into(),
            Self::Test => "Test a task · which member would an agent get?".into(),
        }
    }
}

/// Task text, verdict and ranked `(score, key)` pairs.
type Hits = (String, &'static str, Vec<(u64, String)>);

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

#[derive(Default)]
pub struct RouterView {
    all: Vec<Bundle>,
    /// Global and Local link state, by position in `all`.
    deployed: Vec<(bool, bool)>,
    /// Distinct member keys, by position in `all`; counted once per reload.
    sizes: Vec<usize>,
    broken: Vec<(String, String)>,
    shown: Vec<usize>,
    filter: Filter,
    list: ListNav,
    focus: SplitFocus,
    /// A Router to land on once it shows up, by name: the list is sorted.
    pending: Option<String>,
    project: PathBuf,

    /// The Router whose contents the right pane shows.
    loaded: Option<String>,
    index: Index,
    by_key: HashMap<String, usize>,
    branch: String,
    query: String,
    /// Task text, verdict and ranked keys of the last match test.
    hits: Option<Hits>,
    rows: Vec<Row>,
    members: ListNav,
    marked: BTreeSet<String>,

    reader: Option<Reader>,
    ask: Option<(Ask, Input, String)>,
    left: Rect,
    right: Rect,
}

impl RouterView {
    pub fn input_focused(&self) -> bool {
        self.filter.editing || self.ask.is_some()
    }

    pub fn paste(&mut self, text: &str, ctx: &Ctx) -> Vec<Action> {
        if let Some((_, input, error)) = self.ask.as_mut() {
            if let Err(e) = input.paste(text) {
                *error = e.into();
            }
            return vec![];
        }
        if self.filter.editing {
            let actions = self.filter.paste(text);
            self.refilter(ctx);
            return actions;
        }
        vec![]
    }

    fn selected(&self) -> Option<&Bundle> {
        let i = *self.shown.get(self.list.selected()?)?;
        self.all.get(i)
    }

    fn refilter(&mut self, ctx: &Ctx) {
        let keep = self.selected().map(|b| b.name.clone());
        let documents: Vec<_> = self
            .all
            .iter()
            .map(|b| TextDocument {
                name: b.name.clone(),
                description: b.description.clone(),
                body: String::new(),
            })
            .collect();
        self.shown = self.filter.rank(&documents, ctx);
        let at = keep.and_then(|name| self.shown.iter().position(|&i| self.all[i].name == name));
        self.list.select(at);
        self.list.clamp(self.shown.len());
        self.load(ctx);
    }

    fn exists(bundle: &Bundle, branch: &str) -> bool {
        branch.is_empty() || bundle.branches.keys().any(|path| in_branch(path, branch))
    }

    /// Bring the right pane in line with the selected Router.
    fn load(&mut self, ctx: &Ctx) {
        let Some(bundle) = self.selected().cloned() else {
            self.loaded = None;
            self.rows.clear();
            self.members.select(None);
            return;
        };
        if self.loaded.as_deref() != Some(&bundle.name) {
            self.loaded = Some(bundle.name.clone());
            self.branch.clear();
            self.query.clear();
            self.hits = None;
            self.marked.clear();
            self.members.select(None);
        }
        self.index = bundle.index(&ctx.ws.root, false).unwrap_or_else(|e| Index {
            unavailable: [(String::new(), format!("{e:#}"))].into(),
            ..Index::default()
        });
        self.by_key.clear();
        for (i, member) in self.index.members.iter().enumerate() {
            self.by_key.insert(member.key.clone(), i);
            for alias in &member.aliases {
                self.by_key.insert(alias.clone(), i);
            }
        }
        // The subdirectory may have been removed or moved since.
        while !Self::exists(&bundle, &self.branch) {
            self.branch = self
                .branch
                .rsplit_once('/')
                .map_or_else(String::new, |(parent, _)| parent.into());
        }
        let placed = bundle.keys();
        self.marked.retain(|key| placed.contains(key));
        if let Some((task, ..)) = self.hits.take() {
            self.test(&task);
        }
        self.rebuild(&bundle);
    }

    fn test(&mut self, task: &str) {
        let found = self.index.find(task, &self.branch, 20);
        self.hits = Some((
            task.into(),
            found.status,
            found
                .hits
                .iter()
                .map(|hit| (hit.score, hit.member.key.clone()))
                .collect(),
        ));
    }

    fn rebuild(&mut self, bundle: &Bundle) {
        let keep = self
            .members
            .selected()
            .and_then(|i| self.rows.get(i))
            .cloned();
        self.rows.clear();
        let place = |key: &str| {
            bundle
                .branches
                .iter()
                .find(|(path, keys)| in_branch(path, &self.branch) && keys.contains(key))
                .map(|(path, _)| path.clone())
        };
        if let Some((_, _, hits)) = &self.hits {
            for (score, key) in hits {
                self.rows
                    .push(Row::Member(key.clone(), place(key), Some(*score)));
            }
        } else if !self.query.is_empty() {
            let query = self.query.to_lowercase();
            for (path, keys) in &bundle.branches {
                if !in_branch(path, &self.branch) {
                    continue;
                }
                for key in keys {
                    let text = self.by_key.get(key).map_or_else(String::new, |&i| {
                        let m = &self.index.members[i];
                        format!("{} {}", m.name, m.description).to_lowercase()
                    });
                    if key.to_lowercase().contains(&query) || text.contains(&query) {
                        self.rows
                            .push(Row::Member(key.clone(), Some(path.clone()), None));
                    }
                }
            }
        } else {
            if !self.branch.is_empty() {
                self.rows.push(Row::Up);
            }
            for (path, n) in bundle.children(&self.branch) {
                self.rows.push(Row::Dir(path, n));
            }
            for key in bundle.branches.get(&self.branch).into_iter().flatten() {
                self.rows.push(Row::Member(key.clone(), None, None));
            }
        }
        let at = keep.and_then(|row| self.rows.iter().position(|r| *r == row));
        if at.is_some() {
            self.members.select(at);
        }
        self.members.clamp(self.rows.len());
    }

    fn reload_rows(&mut self) {
        if let Some(bundle) = self.selected().cloned() {
            self.rebuild(&bundle);
        }
    }

    fn row(&self) -> Option<&Row> {
        self.rows.get(self.members.selected()?)
    }

    /// The marked members, or the one under the cursor.
    fn targets(&self) -> Vec<String> {
        if !self.marked.is_empty() {
            return self.marked.iter().cloned().collect();
        }
        match self.row() {
            Some(Row::Member(key, ..)) => vec![key.clone()],
            _ => vec![],
        }
    }

    fn open_ask(&mut self, ask: Ask, value: &str) -> Vec<Action> {
        self.ask = Some((ask, Input::with_value(value), String::new()));
        vec![]
    }

    fn links(&self, ctx: &Ctx, name: &str) -> Vec<PathBuf> {
        let mut links = paired::installed(ctx.ws, name, None).unwrap_or_default();
        links.extend(paired::installed(ctx.ws, name, Some(&self.project)).unwrap_or_default());
        links
    }

    /// One membership edit against the Router as this page last saw it.
    fn edit(
        &self,
        done: String,
        change: impl FnOnce(&mut Bundle) -> Result<()> + Send + 'static,
    ) -> Vec<Action> {
        let Some(old) = self.selected().cloned() else {
            return vec![Action::Error("Select a Router first".into())];
        };
        vec![Action::WriteMeta(Box::new(move |ws| {
            history::router_edit(ws, Some(&old.name), Some(&old.name), |ws| {
                let mut bundle = old.clone();
                change(&mut bundle)?;
                bundle.save(ws, Some(&old))?;
                Ok(done)
            })
        }))]
    }

    fn submit(&mut self, ctx: &Ctx) -> Result<Vec<Action>> {
        let Some((ask, input, _)) = self.ask.as_ref() else {
            return Ok(vec![]);
        };
        let text = input.value().trim().to_string();
        let value = if matches!(
            ask,
            Ask::Name | Ask::Rename(_) | Ask::NewDir | Ask::MoveKeys(_) | Ask::MoveDir(_)
        ) {
            text.trim_matches('/').to_string()
        } else {
            text
        };
        let actions = match ask {
            Ask::Name => {
                ensure!(
                    !bundle::directory(&ctx.ws.root, &value)?.try_exists()?,
                    "Router {value} already exists"
                );
                return Ok(self.open_ask(Ask::Purpose(value), ""));
            }
            Ask::Purpose(name) => {
                ensure!(!value.is_empty(), "Enter a one-line description");
                let bundle = Bundle::new(name.clone(), Kind::Router, value);
                self.pending = Some(name.clone());
                self.focus = SplitFocus::Members;
                self.filter.input.clear();
                vec![Action::WriteMeta(Box::new(move |ws| {
                    history::router_edit(ws, None, Some(&bundle.name), |ws| {
                        bundle.save(ws, None)?;
                        Ok(format!(
                            "Created Router {} · press e to add skills",
                            bundle.name
                        ))
                    })
                }))]
            }
            Ask::Rename(name) => {
                let (old, new) = (name.clone(), value);
                if old == new {
                    vec![]
                } else {
                    self.pending = Some(new.clone());
                    vec![Action::WriteMeta(Box::new(move |ws| {
                        history::router_edit(ws, Some(&old), Some(&new), |ws| {
                            bundle::replace(ws, &old, &new, None)?;
                            Ok(format!("Renamed {old} to {new}"))
                        })
                    }))]
                }
            }
            Ask::Describe(name) => {
                ensure!(!value.is_empty(), "Enter a one-line description");
                let name = name.clone();
                vec![Action::WriteMeta(Box::new(move |ws| {
                    history::router_edit(ws, Some(&name), Some(&name), |ws| {
                        bundle::replace(ws, &name, &name, Some(&value))?;
                        Ok(format!("Updated {name}"))
                    })
                }))]
            }
            Ask::NewDir => {
                ensure!(!value.is_empty(), "Enter a path like docs/review");
                let path = if self.branch.is_empty() {
                    value
                } else {
                    format!("{}/{value}", self.branch)
                };
                let done = format!("Created /{path} · open it and press e to add skills");
                self.edit(done, move |b| {
                    ensure!(
                        !b.branches.keys().any(|p| in_branch(p, &path)),
                        "/{path} already exists"
                    );
                    b.add(&path, &[]);
                    Ok(())
                })
            }
            Ask::MoveKeys(keys) => {
                let (from, to, keys) = (self.branch.clone(), value, keys.clone());
                if from == to {
                    vec![]
                } else {
                    self.marked.clear();
                    let done = format!("Moved {} to /{to}", count(keys.len(), "skill"));
                    self.edit(done, move |b| b.move_keys(&from, &to, &keys))
                }
            }
            Ask::MoveDir(dir) => {
                let (from, to) = (dir.clone(), value);
                if from == to {
                    vec![]
                } else {
                    let done = format!("Moved /{from} to /{to}");
                    self.edit(done, move |b| b.move_branch(&from, &to))
                }
            }
            Ask::Filter => {
                self.query = value;
                self.hits = None;
                self.members.select(None);
                self.reload_rows();
                vec![]
            }
            Ask::Test => {
                ensure!(!value.is_empty(), "Describe a task to match");
                self.query.clear();
                self.test(&value);
                self.members.select(None);
                self.reload_rows();
                vec![]
            }
        };
        self.ask = None;
        Ok(actions)
    }

    fn run(&mut self, command: Command, ctx: &Ctx) -> Vec<Action> {
        if command == Command::Create {
            return self.open_ask(Ask::Name, "");
        }
        let Some(bundle) = self.selected().cloned() else {
            return vec![Action::Error(
                "No Router yet · press c to create one".into(),
            )];
        };
        let name = bundle.name.clone();
        let on_members = self.focus == SplitFocus::Members;
        match command {
            Command::EditMembers => {
                let members = bundle
                    .branches
                    .get(&self.branch)
                    .cloned()
                    .unwrap_or_default();
                vec![Action::OpenModal(Box::new(Modal::router_members(
                    &name,
                    &self.branch,
                    members,
                    ctx,
                )))]
            }
            Command::NewFolder => self.open_ask(Ask::NewDir, ""),
            Command::Deploy => vec![Action::OpenModal(Box::new(Modal::DeployTargets(Box::new(
                DeployPicker::for_bundle(bundle, None, ctx),
            ))))],
            Command::Test => self.open_ask(Ask::Test, ""),
            Command::Entry => {
                self.reader = bundle::directory(&ctx.ws.root, &name)
                    .ok()
                    .map(|dir| Reader::open(dir.join("SKILL.md")));
                vec![]
            }
            Command::Index => {
                self.reader = bundle.index_path(&ctx.ws.root).ok().map(Reader::open);
                vec![]
            }
            Command::Refresh => {
                if let Err(e) = bundle.index(&ctx.ws.root, true) {
                    return vec![Action::Error(format!("{e:#}"))];
                }
                self.load(ctx);
                vec![Action::Toast(format!(
                    "Rebuilt the index of {name} · {} members",
                    self.index.members.len()
                ))]
            }
            Command::Filter => {
                let query = self.query.clone();
                self.open_ask(Ask::Filter, &query)
            }
            Command::Description => self.open_ask(Ask::Describe(name), &bundle.description),
            Command::Move => match self.row() {
                Some(Row::Dir(path, _)) if on_members && self.marked.is_empty() => {
                    let path = path.clone();
                    self.open_ask(Ask::MoveDir(path.clone()), &path)
                }
                _ => {
                    let keys = self.targets();
                    if !on_members || keys.is_empty() {
                        return vec![Action::Error(
                            "Open the Router and select a member or subdirectory to move".into(),
                        )];
                    }
                    if self.hits.is_some() || !self.query.is_empty() {
                        return vec![Action::Error(
                            "Clear the filter first (Esc), then move from the subdirectory".into(),
                        )];
                    }
                    self.open_ask(Ask::MoveKeys(keys), &self.branch.clone())
                }
            },
            Command::Rename => {
                if on_members && let Some(Row::Dir(path, _)) = self.row() {
                    let path = path.clone();
                    return self.open_ask(Ask::MoveDir(path.clone()), &path);
                }
                if on_members && matches!(self.row(), Some(Row::Member(..))) {
                    return vec![Action::Error(
                        "Skills are renamed in Library · here r renames a subdirectory".into(),
                    )];
                }
                let links = self.links(ctx, &name);
                if let Some(link) = links.first() {
                    return vec![Action::Error(format!(
                        "Undeploy {name} first (b) · linked at {}",
                        paths::contract_tilde(link)
                    ))];
                }
                self.open_ask(Ask::Rename(name.clone()), &name)
            }
            Command::Remove => self.remove(&bundle, ctx),
            Command::Open => self.open_row(ctx),
            _ => vec![],
        }
    }

    fn remove(&mut self, bundle: &Bundle, ctx: &Ctx) -> Vec<Action> {
        let name = bundle.name.clone();
        let old = bundle.clone();
        let mut next = bundle.clone();
        let (title, mut lines, done);
        if self.focus != SplitFocus::Members {
            let links = self.links(ctx, &name);
            if let Some(link) = links.first() {
                return vec![Action::Error(format!(
                    "Undeploy {name} first (b) · linked at {}",
                    paths::contract_tilde(link)
                ))];
            }
            let modal = Modal::confirm_meta(
                " Delete Router ".into(),
                vec![
                    format!("Delete Router {name} with its entry and index."),
                    format!(
                        "Its {} stay in the Library.",
                        count(bundle.keys().len(), "member")
                    ),
                    "Links in other projects are not tracked. Undeploy them there first.".into(),
                ],
                Box::new(move |ws| {
                    history::router_edit(ws, Some(&name), None, |ws| {
                        bundle::delete(ws, &name)?;
                        Ok(format!("Deleted Router {name}"))
                    })
                }),
            )
            .destructive("Delete");
            return vec![Action::OpenModal(Box::new(modal))];
        }
        match self.row() {
            Some(Row::Dir(path, n)) if self.marked.is_empty() => {
                title = " Remove subdirectory ";
                lines = vec![format!(
                    "Remove /{path} and everything below it from Router {name}: {}.",
                    count(*n, "skill")
                )];
                done = format!("Removed /{path} from {name}");
                if let Err(e) = next.remove_branch(path) {
                    return vec![Action::Error(format!("{e:#}"))];
                }
            }
            _ => {
                let keys = self.targets();
                if keys.is_empty() {
                    return vec![];
                }
                // Flattened results span subdirectories, so take each key from where it is.
                let exact =
                    (self.hits.is_none() && self.query.is_empty()).then(|| self.branch.clone());
                title = " Remove from Router ";
                lines = vec![format!(
                    "Remove {} from Router {name}{}:",
                    count(keys.len(), "skill"),
                    exact
                        .as_ref()
                        .map_or_else(|| " (every subdirectory)".into(), |b| format!(" /{b}"))
                )];
                lines.extend(keys.iter().take(8).map(|key| format!("- {key}")));
                if keys.len() > 8 {
                    lines.push(format!("… and {} more", keys.len() - 8));
                }
                done = format!("Removed {} from {name}", count(keys.len(), "skill"));
                if let Err(e) = next.remove(exact.as_deref(), &keys) {
                    return vec![Action::Error(format!("{e:#}"))];
                }
                self.marked.clear();
            }
        }
        lines.push("The skills stay in the Library and keep their own deployments.".into());
        let modal = Modal::confirm_meta(
            title.into(),
            lines,
            Box::new(move |ws| {
                history::router_edit(ws, Some(&old.name), Some(&old.name), |ws| {
                    next.save(ws, Some(&old))?;
                    Ok(done)
                })
            }),
        )
        .destructive("Remove");
        vec![Action::OpenModal(Box::new(modal))]
    }

    fn open_row(&mut self, ctx: &Ctx) -> Vec<Action> {
        match self.row().cloned() {
            Some(Row::Up) => {
                self.up();
            }
            Some(Row::Dir(path, _)) => {
                self.branch = path;
                self.reload_rows();
                // Land on the first entry, past the parent row.
                self.members
                    .select(Some(1.min(self.rows.len().saturating_sub(1))));
            }
            Some(Row::Member(key, ..)) => match bundle::source(&ctx.ws.root, &key) {
                Ok(path) => self.reader = Some(Reader::open(path)),
                Err(e) => return vec![Action::Error(format!("{key}: {e:#}"))],
            },
            None => {}
        }
        vec![]
    }

    /// One step back: results, then marks, then the parent subdirectory.
    /// Returns false at the root with nothing left to undo.
    fn up(&mut self) -> bool {
        let had_results = self.hits.take().is_some();
        if had_results || !std::mem::take(&mut self.query).is_empty() {
            self.members.select(None);
            self.reload_rows();
            return true;
        }
        if !self.marked.is_empty() {
            self.marked.clear();
            return true;
        }
        if self.branch.is_empty() {
            return false;
        }
        let child = std::mem::take(&mut self.branch);
        self.branch = child
            .rsplit_once('/')
            .map_or_else(String::new, |(parent, _)| parent.into());
        self.reload_rows();
        let at = self
            .rows
            .iter()
            .position(|row| matches!(row, Row::Dir(path, _) if *path == child));
        self.members.select(at.or(Some(0)));
        true
    }

    fn member_line(&self, row: &Row, width: usize, ctx: &Ctx) -> Line<'static> {
        let th = &ctx.settings.theme;
        match row {
            Row::Up => Line::from(Span::styled("‥  parent directory", th.dim())),
            Row::Dir(path, n) => {
                let name = path.rsplit('/').next().unwrap_or(path);
                Line::from(vec![
                    Span::styled(format!("▸ {name}/"), th.accent()),
                    Span::styled(format!("  {}", count(*n, "skill")), th.dim()),
                ])
            }
            Row::Member(key, dir, score) => {
                let mark = if self.marked.contains(key) {
                    "[x] "
                } else if self.marked.is_empty() {
                    ""
                } else {
                    "[ ] "
                };
                let Some(member) = self.by_key.get(key).map(|&i| &self.index.members[i]) else {
                    let why = self
                        .index
                        .unavailable
                        .get(key)
                        .map_or("not in the Library", String::as_str);
                    return Line::from(vec![
                        Span::raw(mark),
                        Span::styled(format!("! {key}"), th.err()),
                        Span::styled(format!("  unavailable · {why}"), th.dim()),
                    ]);
                };
                let mut notes = vec![];
                if let Some(score) = score {
                    notes.push(format!("score {score}"));
                }
                if let Some(dir) = dir {
                    notes.push(format!("/{dir}"));
                }
                if member.key != *key || !member.aliases.is_empty() {
                    let other = if member.key == *key {
                        member.aliases.iter().next().unwrap()
                    } else {
                        &member.key
                    };
                    notes.push(format!("same source as {other}"));
                }
                if dir.is_none() && member.branches.len() > 1 {
                    notes.push(format!("in {} places", member.branches.len()));
                }
                let record = ctx.snap.get(key);
                notes.push(record.map_or_else(
                    || "source unknown".to_string(),
                    |r| {
                        r.source_display_name()
                            .unwrap_or_else(|| r.source_kind())
                            .to_string()
                    },
                ));
                let alone = record.map_or(0, |r| {
                    r.deploy
                        .values()
                        .filter(|state| **state == DeployState::Deployed)
                        .count()
                });
                if alone > 0 {
                    notes.push(format!("also deployed alone ×{alone}"));
                }
                let head = format!("{mark}{}", member.name);
                if member.name != *key {
                    notes.insert(0, key.clone());
                }
                let middle = format!("  {}", notes.join(" · "));
                let rest = width.saturating_sub(widgets::width(&head) + widgets::width(&middle));
                let mut spans = vec![
                    Span::styled(display_safe(&head).into_owned(), th.bold()),
                    Span::styled(display_safe(&middle).into_owned(), th.source()),
                ];
                if rest > 4 {
                    spans.push(Span::styled(
                        format!("  {}", fit(&display_safe(&member.description), rest - 2)),
                        th.description(),
                    ));
                }
                Line::from(spans)
            }
        }
    }

    fn draw_empty(&self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        let th = &ctx.settings.theme;
        let key = |k: &'static str, text: &'static str| {
            Line::from(vec![
                Span::styled(format!("  {k:<5}"), th.key_hint()),
                Span::raw(text),
            ])
        };
        let mut lines = vec![];
        if self.all.is_empty() {
            lines.extend([
                Line::from(Span::styled("No Router yet", th.bold())),
                Line::raw(""),
                Line::raw(
                    "A Router is one entry skill. An agent sees only that entry, then finds \
                     and loads the right member on demand. Members sit at the root or in \
                     subdirectories.",
                ),
                Line::raw(""),
                key("c", "create a Router here"),
                key("1", "or go to Library, select skills, press d → Router"),
                Line::raw(""),
                Line::from(Span::styled(
                    "Plain deployment needs no Router: Library → d → Global or Local.",
                    th.dim(),
                )),
            ]);
        } else if self.selected().is_none() {
            lines.push(Line::raw("No Router matches the filter · Esc clears it"));
        } else if self.hits.is_some() {
            lines.extend([
                Line::raw("No member matches this task here."),
                Line::raw(""),
                key("t", "try other wording"),
                key("Esc", "back to the members"),
            ]);
        } else if !self.query.is_empty() {
            lines.push(Line::raw("No member matches the filter · Esc clears it"));
        } else {
            lines.extend([
                Line::from(Span::styled("Nothing here yet", th.bold())),
                Line::raw(""),
                key("e", "pick skills for this location"),
                key("n", "new subdirectory"),
                key("b", "deploy the entry once it has members"),
            ]);
        }
        for (name, problem) in &self.broken {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                display_safe(&format!("! {name} cannot be opened: {problem}")).into_owned(),
                th.err(),
            )));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn draw_right(&mut self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        let th = &ctx.settings.theme;
        let active = self.focus == SplitFocus::Members;
        let title = self.selected().map_or_else(
            || " Router ".to_string(),
            |b| format!(" Router: {} ", b.name),
        );
        let block = th.block(display_safe(&title).into_owned(), active);
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.is_empty() {
            return;
        }
        let Some(description) = self.selected().map(|b| b.description.clone()) else {
            self.draw_empty(f, inner, ctx);
            return;
        };
        let width = inner.width as usize;
        let (global, local) = self
            .list
            .selected()
            .and_then(|i| self.shown.get(i))
            .and_then(|&i| self.deployed.get(i))
            .copied()
            .unwrap_or_default();
        let state = |on: bool| if on { "deployed" } else { "no" };
        let mut status = format!(
            "Global: {} · Local: {} · {}",
            state(global),
            state(local),
            count(self.index.members.len(), "member")
        );
        if !self.index.unavailable.is_empty() {
            status.push_str(&format!(" · {} unavailable", self.index.unavailable.len()));
        }
        let mut place = format!("/{}", self.branch);
        if let Some((task, verdict, _)) = &self.hits {
            place = format!("{place} · test “{task}” → {verdict}");
        } else if !self.query.is_empty() {
            place = format!("{place} · filter “{}”", self.query);
        }
        if !self.marked.is_empty() {
            place.push_str(&format!(" · {} marked", self.marked.len()));
        }
        let header = vec![
            Line::from(Span::styled(
                fit(&display_safe(&description), width),
                th.description(),
            )),
            Line::from(Span::styled(fit(&status, width), th.dim())),
            Line::from(Span::styled(fit(&display_safe(&place), width), th.accent())),
        ];
        let head = (header.len() as u16).min(inner.height);
        f.render_widget(
            Paragraph::new(header),
            Rect {
                height: head,
                ..inner
            },
        );
        let body = Rect {
            y: inner.y + head,
            height: inner.height - head,
            ..inner
        };
        self.members.rows = body;
        if self.rows.is_empty() {
            self.draw_empty(f, body, ctx);
            return;
        }
        // Only the rows on screen are formatted; a Router may hold thousands.
        // The list may still scroll to the cursor, so cover both ends.
        let (offset, at) = (
            self.members.state.offset(),
            self.members.selected().unwrap_or(0),
        );
        let page = body.height as usize + 1;
        let first = offset.min(at).saturating_sub(page);
        let last = offset.max(at) + 2 * page;
        let items: Vec<ListItem> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                if (first..=last).contains(&i) {
                    ListItem::new(self.member_line(row, width, ctx))
                } else {
                    ListItem::new("")
                }
            })
            .collect();
        let highlight = if active {
            th.selected()
        } else {
            th.selected_unfocused()
        };
        f.render_stateful_widget(
            List::new(items).highlight_style(highlight),
            body,
            &mut self.members.state,
        );
    }

    fn draw_ask(&mut self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        let th = &ctx.settings.theme;
        let Some((ask, input, error)) = self.ask.as_mut() else {
            return;
        };
        let size = widgets::popup_size(area, PopupClass::Input, 6, (16, 3));
        f.render_widget(PopupSurface, size.outer);
        f.render_widget(th.block(" Router ", true), size.outer);
        if !size.usable {
            widgets::popup_too_small(f, size, th);
            return;
        }
        let inner = size.inner;
        let row = |i: u16| Rect::new(inner.x, inner.y + i, inner.width, 1);
        f.render_widget(
            Paragraph::new(fit(&display_safe(&ask.label()), inner.width as usize)),
            row(0),
        );
        input.render(f, row(1), true, "", th);
        let note = if error.is_empty() {
            Span::styled("Enter confirm · Esc cancel", th.dim())
        } else {
            Span::styled(fit(&display_safe(error), inner.width as usize), th.err())
        };
        f.render_widget(Paragraph::new(note), row(inner.height - 1));
    }
}

impl View for RouterView {
    fn overlay_open(&self) -> bool {
        self.reader.is_some() || self.ask.is_some()
    }

    fn status(&self, _ctx: &Ctx) -> String {
        let mut text = count(self.all.len(), "Router");
        if !self.broken.is_empty() {
            text.push_str(&format!(" · {} unreadable", self.broken.len()));
        }
        text
    }

    fn refresh(&mut self, ctx: &Ctx) {
        self.filter.refresh(ctx);
        self.project = ctx
            .ws
            .inventory_project
            .clone()
            .or_else(|| ctx.ws.project.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let keep = self
            .pending
            .clone()
            .or_else(|| self.selected().map(|b| b.name.clone()));
        (self.all, self.broken) = bundle::scan(&ctx.ws.root)
            .unwrap_or_else(|e| (vec![], vec![("Routers".into(), format!("{e:#}"))]));
        self.sizes = self.all.iter().map(|b| b.keys().len()).collect();
        self.deployed = self
            .all
            .iter()
            .map(|b| {
                let on = |project| {
                    paired::installed(ctx.ws, &b.name, project).is_ok_and(|l| !l.is_empty())
                };
                (on(None), on(Some(self.project.as_path())))
            })
            .collect();
        self.refilter(ctx);
        if let Some(i) =
            keep.and_then(|name| self.shown.iter().position(|&i| self.all[i].name == name))
        {
            self.list.select(Some(i));
            self.pending = None;
            self.load(ctx);
        }
    }

    fn focus_root(&mut self) {
        if self.focus == SplitFocus::Filter {
            self.focus = SplitFocus::Groups;
        }
        self.filter.editing = false;
    }

    fn focus_from_above(&mut self) {
        self.focus = SplitFocus::Filter;
        self.filter.editing = true;
    }

    fn actions_menu(&self, _ctx: &Ctx) -> Option<Request> {
        if self.overlay_open() || self.filter.editing {
            return None;
        }
        let item = |command, label: &str, key, enabled: bool, reason: &str, group| {
            Item::new(command, label, KeyCode::Char(key), enabled, reason, group)
        };
        let Some(bundle) = self.selected() else {
            return Some(Request {
                title: "Router".into(),
                detail: "No Router yet".into(),
                target: Target::Router(String::new()),
                items: vec![item(Command::Create, "Create a Router", 'c', true, "", 0)],
            });
        };
        let members = self.focus == SplitFocus::Members;
        let on_dir = members && matches!(self.row(), Some(Row::Dir(..)));
        let can_move = members && (on_dir || !self.targets().is_empty());
        let has_members = !self.index.members.is_empty();
        Some(Request {
            title: bundle.name.clone(),
            detail: format!("Router /{}", self.branch),
            target: Target::Router(bundle.name.clone()),
            items: vec![
                item(
                    Command::EditMembers,
                    "Pick skills for this location",
                    'e',
                    true,
                    "",
                    0,
                ),
                item(Command::NewFolder, "New subdirectory", 'n', true, "", 0),
                item(
                    Command::Move,
                    if on_dir {
                        "Move or rename subdirectory"
                    } else {
                        "Move to another subdirectory"
                    },
                    'v',
                    can_move,
                    "Select a member or subdirectory first",
                    0,
                ),
                item(
                    Command::Filter,
                    "Filter members here and below",
                    '/',
                    members && has_members,
                    "Open the Router first",
                    1,
                ),
                item(
                    Command::Test,
                    "Test a task against the members",
                    't',
                    has_members,
                    "No members yet",
                    1,
                ),
                item(Command::Entry, "Read the entry SKILL.md", 'o', true, "", 1),
                item(Command::Index, "Read the member index", 'i', true, "", 1),
                item(Command::Refresh, "Rebuild the index", 'u', true, "", 1),
                item(
                    Command::Deploy,
                    "Deploy or undeploy · Global / Local",
                    'b',
                    true,
                    "",
                    2,
                ),
                item(Command::Create, "Create another Router", 'c', true, "", 3),
                item(Command::Description, "Edit description", 'd', true, "", 3),
                item(
                    Command::Rename,
                    if on_dir {
                        "Rename subdirectory"
                    } else {
                        "Rename Router"
                    },
                    'r',
                    true,
                    "",
                    3,
                ),
                item(
                    Command::Remove,
                    if !members {
                        "Delete Router"
                    } else if on_dir {
                        "Remove subdirectory"
                    } else {
                        "Remove from Router"
                    },
                    'x',
                    !members || on_dir || !self.targets().is_empty(),
                    "Select a member or subdirectory first",
                    4,
                ),
            ],
        })
    }

    fn context_menu(&mut self, x: u16, y: u16, ctx: &Ctx) -> Option<Request> {
        if self.overlay_open() {
            return None;
        }
        let at = (x, y).into();
        if self.right.contains(at) {
            self.focus = SplitFocus::Members;
            if let Some(i) = self.members.row_at(y, self.rows.len()) {
                self.members.select(Some(i));
            }
        } else if self.left.contains(at) {
            self.focus = SplitFocus::Groups;
            if let Some(i) = self.list.row_at(y, self.shown.len()) {
                self.list.select(Some(i));
                self.load(ctx);
            }
        } else {
            return None;
        }
        self.filter.editing = false;
        self.actions_menu(ctx)
    }

    fn context_execute(&mut self, target: &Target, command: Command, ctx: &Ctx) -> Vec<Action> {
        let current = self.selected().map_or("", |b| b.name.as_str());
        if !matches!(target, Target::Router(name) if name == current) {
            return vec![Action::Error(
                "Target changed; reopen the actions menu".into(),
            )];
        }
        self.run(command, ctx)
    }

    fn handle_key(&mut self, k: KeyEvent, ctx: &Ctx) -> Vec<Action> {
        if let Some(reader) = self.reader.as_mut() {
            if reader.key(k) {
                self.reader = None;
            }
            return vec![];
        }
        if let Some((_, input, error)) = self.ask.as_mut() {
            match k.code {
                KeyCode::Esc => self.ask = None,
                KeyCode::Enter => {
                    return self.submit(ctx).unwrap_or_else(|e| {
                        if let Some((.., error)) = self.ask.as_mut() {
                            *error = format!("{e:#}");
                        }
                        vec![]
                    });
                }
                _ => {
                    error.clear();
                    input.handle_key(k);
                }
            }
            return vec![];
        }
        if self.focus != SplitFocus::Members {
            if self.filter.editing && k.code == KeyCode::Up {
                self.filter.editing = false;
                self.focus = SplitFocus::Groups;
                return vec![Action::BackToParent];
            }
            if self.filter.key(k) {
                self.focus = if self.filter.editing {
                    SplitFocus::Filter
                } else {
                    SplitFocus::Groups
                };
                self.refilter(ctx);
                return vec![];
            }
        }
        let command = match k.code {
            KeyCode::Char('c') => Some(Command::Create),
            KeyCode::Char('e') => Some(Command::EditMembers),
            KeyCode::Char('n') => Some(Command::NewFolder),
            KeyCode::Char('v') => Some(Command::Move),
            KeyCode::Char('t') => Some(Command::Test),
            KeyCode::Char('o') => Some(Command::Entry),
            KeyCode::Char('i') => Some(Command::Index),
            KeyCode::Char('u') => Some(Command::Refresh),
            KeyCode::Char('b') => Some(Command::Deploy),
            KeyCode::Char('d') => Some(Command::Description),
            KeyCode::Char('r') => Some(Command::Rename),
            KeyCode::Char('x') | KeyCode::Delete => Some(Command::Remove),
            _ => None,
        };
        if let Some(command) = command {
            return self.run(command, ctx);
        }
        if self.focus == SplitFocus::Members {
            let n = self.rows.len();
            let page = self.members.rows.height.max(1) as i32;
            match k.code {
                KeyCode::Down | KeyCode::Char('j') => self.members.move_by(1, n),
                KeyCode::Up | KeyCode::Char('k') => self.members.move_by(-1, n),
                KeyCode::PageDown => self.members.move_by(page, n),
                KeyCode::PageUp => self.members.move_by(-page, n),
                KeyCode::Home | KeyCode::Char('g') => self.members.first(n),
                KeyCode::End | KeyCode::Char('G') => self.members.last(n),
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                    return self.open_row(ctx);
                }
                KeyCode::Char(' ' | 'm') => {
                    if let Some(Row::Member(key, ..)) = self.row().cloned() {
                        if !self.marked.remove(&key) {
                            self.marked.insert(key);
                        }
                        self.members.move_by(1, n);
                    }
                }
                KeyCode::Char('/') => return self.run(Command::Filter, ctx),
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h' | 'q') => {
                    let moved = self.up();
                    if !moved {
                        self.focus = SplitFocus::Groups;
                    }
                }
                _ => {}
            }
            return vec![];
        }
        let n = self.shown.len();
        let before = self.list.selected();
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return vec![Action::BackToParent],
            KeyCode::Down | KeyCode::Char('j') => self.list.move_by(1, n),
            KeyCode::Up | KeyCode::Char('k') => {
                if self.list.selected().unwrap_or(0) == 0 {
                    self.focus = SplitFocus::Filter;
                    self.filter.editing = true;
                    return vec![];
                }
                self.list.move_by(-1, n);
            }
            KeyCode::Home | KeyCode::Char('g') => self.list.first(n),
            KeyCode::End | KeyCode::Char('G') => self.list.last(n),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if self.selected().is_some() => {
                self.focus = SplitFocus::Members;
                self.members.clamp(self.rows.len());
            }
            _ => {}
        }
        if self.list.selected() != before {
            self.load(ctx);
        }
        vec![]
    }

    fn handle_mouse(&mut self, m: MouseEvent, ctx: &Ctx) -> Vec<Action> {
        if let Some(reader) = self.reader.as_mut() {
            reader.mouse(m);
            return vec![];
        }
        if self.ask.is_some() {
            return vec![];
        }
        let at = (m.column, m.row).into();
        let pressing = m.kind == MouseEventKind::Down(MouseButton::Left);
        if pressing && self.filter.click_input(m.column, m.row) {
            self.focus = SplitFocus::Filter;
            self.filter.editing = true;
            return vec![];
        }
        let delta = wheel(&m, ctx);
        if self.right.contains(at) && (pressing || delta.is_some()) {
            self.focus = SplitFocus::Members;
            self.filter.editing = false;
            let n = self.rows.len();
            if let Some(d) = delta {
                self.members.move_by(d, n);
            } else if let Some((_, true)) = self.members.click(m.row, n) {
                return self.open_row(ctx);
            }
        } else if self.left.contains(at) && (pressing || delta.is_some()) {
            self.focus = SplitFocus::Groups;
            self.filter.editing = false;
            let n = self.shown.len();
            let before = self.list.selected();
            if let Some(d) = delta {
                self.list.move_by(d.signum(), n);
            } else {
                self.list.click(m.row, n);
            }
            if self.list.selected() != before {
                self.load(ctx);
            }
        }
        vec![]
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        let th = &ctx.settings.theme;
        (self.left, self.right) = split_panes(area, 34, ctx);
        let content = self.filter.draw(
            f,
            self.left,
            "Filter Routers",
            "Routers",
            self.focus == SplitFocus::Groups,
            ctx,
        );
        self.list.rows = content;
        if self.shown.is_empty() {
            let text = if self.all.is_empty() {
                "none yet · c creates one"
            } else {
                "no match"
            };
            f.render_widget(Paragraph::new(Span::styled(text, th.dim())), content);
        } else {
            let width = content.width as usize;
            let items: Vec<ListItem> = self
                .shown
                .iter()
                .map(|&i| {
                    let b = &self.all[i];
                    let (global, local) = self.deployed.get(i).copied().unwrap_or_default();
                    let flag = match (global, local) {
                        (true, true) => "GL",
                        (true, false) => "G ",
                        (false, true) => " L",
                        _ => "  ",
                    };
                    let text = format!("{flag} {} · {}", b.name, self.sizes[i]);
                    ListItem::new(fit(&display_safe(&text), width))
                })
                .collect();
            let highlight = if self.focus == SplitFocus::Members {
                th.selected_unfocused()
            } else {
                th.selected()
            };
            f.render_stateful_widget(
                List::new(items).highlight_style(highlight),
                content,
                &mut self.list.state,
            );
        }
        self.draw_right(f, self.right, ctx);
        self.draw_ask(f, area, ctx);
        if let Some(reader) = self.reader.as_mut() {
            reader.draw(f, area, ctx);
        }
    }

    fn hints(&self) -> Hints {
        if self.reader.is_some() {
            return Reader::hints();
        }
        if self.ask.is_some() {
            return &[("Enter", "confirm"), ("Esc", "cancel")];
        }
        if self.filter.editing {
            return &[("Enter/↓", "Routers"), ("Esc", "clear filter")];
        }
        if self.all.is_empty() {
            return &[("c", "create Router"), ("Esc/q", "back")];
        }
        // Kept short so the app's own `a actions` still fits beside them;
        // that menu lists everything else.
        if self.focus == SplitFocus::Members {
            &[
                ("Enter", "open"),
                ("e", "add"),
                ("Space", "mark"),
                ("x", "remove"),
                ("←/Esc", "back"),
            ]
        } else {
            &[
                ("Enter/→", "open"),
                ("c", "create"),
                ("e", "add"),
                ("b", "deploy"),
                ("Esc/q", "back"),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use skills::Workspace;

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn empty_state_legacy_tree_subdirectories_filter_test_and_narrow_draw() {
        let temp = skills::ops::DownloadDir::new("router-view").unwrap();
        let mut ws = Workspace::open(temp.path()).unwrap();
        ws.config.agents.clear();
        ws.inventory_project = Some(temp.path().join("project"));
        std::fs::create_dir(temp.path().join("project")).unwrap();
        for (key, about) in [("review", "Review letters"), ("tables", "Clean CSV tables")] {
            let dir = ws.root.join(key);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {key}\ndescription: {about}\n---\n正文\n"),
            )
            .unwrap();
        }
        let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
        let snap = ws.scan().unwrap();
        let ctx = Ctx {
            ws: &ws,
            snap: &snap,
            settings: &settings,
        };
        let key = |code| KeyEvent::from(code);
        let mut view = RouterView::default();
        view.refresh(&ctx);
        for (width, height) in [(44, 14), (110, 30)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| view.draw(f, f.area(), &ctx)).unwrap();
            assert!(text(&terminal).contains("No Router yet"), "{width}");
        }
        let menu = view.actions_menu(&ctx).unwrap();
        assert_eq!(menu.items.len(), 1);
        assert_eq!(menu.items[0].command, Command::Create);
        assert!(view.handle_key(key(KeyCode::Char('c')), &ctx).is_empty());
        assert!(view.input_focused() && view.overlay_open());
        view.handle_key(key(KeyCode::Esc), &ctx);

        // A Tree written by the previous version keeps its levels and members.
        let mut tree = Bundle::new("old-tree".into(), Kind::Tree, "Old layout".into());
        tree.add("docs/review", &["review".into()]);
        tree.add("", &["tables".into(), "gone".into()]);
        std::fs::create_dir_all(ws.root.join("gone")).unwrap();
        std::fs::write(ws.root.join("gone/SKILL.md"), "---\nname: gone\n---\n").unwrap();
        tree.save(&ws, None).unwrap();
        std::fs::remove_dir_all(ws.root.join("gone")).unwrap();
        Bundle::new("empty".into(), Kind::Router, "Nothing yet".into())
            .save(&ws, None)
            .unwrap();
        view.refresh(&ctx);
        assert_eq!(view.shown.len(), 2);
        assert_eq!(view.selected().unwrap().name, "empty");
        let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
        terminal.draw(|f| view.draw(f, f.area(), &ctx)).unwrap();
        assert!(text(&terminal).contains("Nothing here yet"));

        view.handle_key(key(KeyCode::Down), &ctx);
        view.handle_key(key(KeyCode::Enter), &ctx);
        assert_eq!(view.focus, SplitFocus::Members);
        assert_eq!(view.rows[0], Row::Dir("docs".into(), 1));
        assert_eq!(view.rows.len(), 3);
        terminal.draw(|f| view.draw(f, f.area(), &ctx)).unwrap();
        let screen = text(&terminal);
        assert!(screen.contains("1 unavailable") && screen.contains("! gone"));

        view.handle_key(key(KeyCode::Enter), &ctx);
        view.handle_key(key(KeyCode::Enter), &ctx);
        assert_eq!(view.branch, "docs/review");
        assert_eq!(view.row(), Some(&Row::Member("review".into(), None, None)));
        // Moving offers the current location and needs a selection.
        view.handle_key(key(KeyCode::Char('v')), &ctx);
        assert!(matches!(view.ask, Some((Ask::MoveKeys(ref keys), ..)) if keys == &["review"]));
        view.handle_key(key(KeyCode::Esc), &ctx);
        // The reader closes back onto the same row.
        view.handle_key(key(KeyCode::Enter), &ctx);
        assert!(view.reader.is_some());
        view.handle_key(key(KeyCode::Esc), &ctx);
        assert!(view.reader.is_none());
        assert_eq!(view.branch, "docs/review");

        // A test scoped to the subdirectory does not see the root member.
        view.test("clean csv tables");
        assert_eq!(view.hits.as_ref().unwrap().1, "no-match");
        view.handle_key(key(KeyCode::Esc), &ctx);
        assert!(view.hits.is_none());
        view.handle_key(key(KeyCode::Esc), &ctx);
        view.handle_key(key(KeyCode::Esc), &ctx);
        assert_eq!(view.branch, "");
        view.test("clean csv tables");
        view.reload_rows();
        assert_eq!(
            view.rows,
            [Row::Member(
                "tables".into(),
                Some(String::new()),
                Some(10000)
            )]
        );
        view.handle_key(key(KeyCode::Esc), &ctx);
        view.query = "REVIEW".into();
        view.reload_rows();
        assert_eq!(
            view.rows,
            [Row::Member(
                "review".into(),
                Some("docs/review".into()),
                None
            )]
        );
        for (width, height) in [(20, 6), (44, 14), (110, 30)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| view.draw(f, f.area(), &ctx)).unwrap();
        }
        view.handle_key(key(KeyCode::Esc), &ctx);

        // `n` saves an empty subdirectory as one undoable step; it can be opened.
        view.handle_key(key(KeyCode::Char('n')), &ctx);
        for ch in "later/deep".chars() {
            view.handle_key(key(KeyCode::Char(ch)), &ctx);
        }
        let mut actions = view.handle_key(key(KeyCode::Enter), &ctx);
        let Some(Action::WriteMeta(write)) = actions.pop() else {
            panic!("expected one undoable write");
        };
        let (_, intent) = write(ctx.ws).unwrap();
        assert!(matches!(intent, Some(history::Intent::Router { .. })));
        view.refresh(&ctx);
        assert!(view.rows.contains(&Row::Dir("later".into(), 0)));
        view.branch = "later/deep".into();
        view.refresh(&ctx);
        assert_eq!(view.rows, [Row::Up]);
        view.branch.clear();
        view.refresh(&ctx);

        // Esc walks back out: the list, then the tab strip.
        view.handle_key(key(KeyCode::Esc), &ctx);
        assert_eq!(view.focus, SplitFocus::Groups);
        assert!(matches!(
            view.handle_key(key(KeyCode::Esc), &ctx)[..],
            [Action::BackToParent]
        ));
    }
}
