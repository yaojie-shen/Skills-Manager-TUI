//! Common deployment flow. The per-agent picker remains available via A.
use super::{
    app::{Action, Ctx, Hints},
    components::choice_footer::{self, ChoiceEvent, ChoiceFocus},
    deploy_picker::AgentPicker,
    footer::Help,
    modal::Modal,
    reader::Reader,
    widgets::{self, Input, ListNav, PopupClass, PopupSurface},
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    widgets::{List, Paragraph},
};
use skills::{
    bundle::{self, Bundle, Kind},
    ops::paired::{self, Selection},
    paths,
    util::display_safe,
};
use std::path::PathBuf;

#[derive(Clone)]
enum Choice {
    Place(bool),
    Browse,
    New,
    Open(String),
    Branch(String),
    Add,
    Entry,
    Index,
    Member(String),
    Refresh,
}

struct Page {
    title: String,
    rows: Vec<(String, Choice)>,
    list: ListNav,
    branch: String,
}
impl Page {
    fn new(title: String, rows: Vec<(String, Choice)>, branch: String) -> Self {
        let mut list = ListNav::default();
        list.first(rows.len());
        Self {
            title,
            rows,
            list,
            branch,
        }
    }
}

enum Prompt {
    Project,
    Name,
    Purpose(String),
    Branch(Option<Bundle>),
}
impl Prompt {
    fn label(&self) -> &'static str {
        match self {
            Self::Project => "Project directory",
            Self::Name => "Router name · e.g. writing-tools",
            Self::Purpose(_) => "What does it do? When should it be used?",
            Self::Branch(_) => "Subdirectory · e.g. docs/review (empty for root)",
        }
    }
}

pub struct DeployPicker {
    keys: Vec<String>,
    project: PathBuf,
    pages: Vec<Page>,
    bundle: Option<Bundle>,
    reader: Option<Reader>,
    prompt: Option<Prompt>,
    input: Input,
    error: Option<String>,
    focus: ChoiceFocus,
    rect: Rect,
    buttons: [Rect; 2],
}

impl DeployPicker {
    pub fn new(keys: Vec<String>, ctx: &Ctx) -> Self {
        let project = ctx
            .ws
            .inventory_project
            .clone()
            .or_else(|| ctx.ws.project.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let root = Page::new(
            format!("Deploy · {} selected", keys.len()),
            vec![
                (
                    "Global · ~/.agents + ~/.claude".into(),
                    Choice::Place(false),
                ),
                (
                    "Local · project .agents + .claude".into(),
                    Choice::Place(true),
                ),
                (
                    "Router · add to the root or a subdirectory".into(),
                    Choice::Browse,
                ),
            ],
            String::new(),
        );
        Self {
            keys,
            project,
            pages: vec![root],
            bundle: None,
            reader: None,
            prompt: None,
            input: Input::default(),
            error: None,
            focus: ChoiceFocus::List,
            rect: Rect::default(),
            buttons: [Rect::default(); 2],
        }
    }

    fn page(&self) -> &Page {
        self.pages.last().unwrap()
    }
    fn selected(&self) -> Choice {
        let page = self.page();
        page.rows[page.list.selected().unwrap_or(0)].1.clone()
    }

    /// Deploy or undeploy one Router entry, from the Router tab.
    pub fn for_bundle(bundle: Bundle, project: Option<PathBuf>, ctx: &Ctx) -> Self {
        let mut picker = Self::new(vec![], ctx);
        if let Some(dir) = project {
            picker.project = dir;
        }
        let state = |project: Option<&std::path::Path>| match paired::installed(
            ctx.ws,
            &bundle.name,
            project,
        ) {
            Ok(links) if !links.is_empty() => " · deployed",
            _ => " · not deployed",
        };
        picker.pages = vec![Page::new(
            format!("Deploy Router · {}", bundle.name),
            vec![
                (
                    format!("Global · ~/.agents + ~/.claude{}", state(None)),
                    Choice::Place(false),
                ),
                (
                    format!(
                        "Local · project .agents + .claude{}",
                        state(Some(&picker.project))
                    ),
                    Choice::Place(true),
                ),
            ],
            String::new(),
        )];
        picker.bundle = Some(bundle);
        picker
    }

    fn browse(&mut self, ctx: &Ctx) -> Result<()> {
        let mut rows = vec![("+ New Router".to_string(), Choice::New)];
        for b in bundle::list(&ctx.ws.root)? {
            rows.push((
                format!("{} · {} · {}", b.name, b.keys().len(), b.description),
                Choice::Open(b.name),
            ));
        }
        self.pages
            .push(Page::new("Router".into(), rows, String::new()));
        Ok(())
    }

    fn open_branch(&mut self, ctx: &Ctx, branch: String, force: bool) -> Result<()> {
        let b = self.bundle.as_ref().context("select a bundle")?;
        let index = b.index(&ctx.ws.root, force)?;
        let mut rows = vec![
            (format!("+ Add {} selected", self.keys.len()), Choice::Add),
            ("Read entry SKILL.md".into(), Choice::Entry),
            ("Read member index".into(), Choice::Index),
            ("Deploy Global".into(), Choice::Place(false)),
            ("Deploy Local".into(), Choice::Place(true)),
            ("Refresh index".into(), Choice::Refresh),
        ];
        for (path, count) in b.children(&branch) {
            rows.push((format!("▸ {path} · {count}"), Choice::Branch(path)));
        }
        if let Some(keys) = b.branches.get(&branch) {
            for key in keys {
                let label = match index
                    .members
                    .iter()
                    .find(|m| m.key == *key || m.aliases.contains(key))
                {
                    Some(m) => format!("{} · {key} · {}", m.name, m.description),
                    None => format!("! {key} · unavailable"),
                };
                rows.push((label, Choice::Member(key.clone())));
            }
        }
        let title = format!(
            "Router · {} / {branch} · {} members",
            b.name,
            index.members.len()
        );
        if force {
            self.pages.pop();
        }
        self.pages.push(Page::new(title, rows, branch));
        Ok(())
    }

    fn edit(&mut self, prompt: Prompt, value: &str) {
        self.input.set(value);
        self.prompt = Some(prompt);
    }

    fn confirm(
        &self,
        mut bundle: Bundle,
        previous: Option<Bundle>,
        branch: &str,
        remove: Option<&str>,
    ) -> Result<Vec<Action>> {
        let mut lines = vec![
            format!("Router {} / {branch}", bundle.name),
            bundle.description.clone(),
            "No individual deployments will change.".into(),
        ];
        if let Some(key) = remove {
            bundle.remove(Some(branch), &[key.into()])?;
            lines.push(format!("Remove {key} from this branch"));
        } else {
            ensure!(!self.keys.is_empty(), "select skills to add");
            bundle.add(branch, &self.keys);
            lines.extend(self.keys.iter().map(|key| format!("+ {key}")));
        }
        let mut modal = Modal::confirm_meta(
            " Router membership ".into(),
            lines,
            Box::new(move |ws| {
                let name = bundle.name.clone();
                let from = previous.is_some().then_some(name.as_str());
                skills::history::router_edit(ws, from, Some(&name), |ws| {
                    let index = bundle.save(ws, previous.as_ref())?;
                    Ok(format!("{} · {} members", bundle.name, index.members.len()))
                })
            }),
        );
        if remove.is_some() {
            modal = modal.destructive("Remove");
        }
        Ok(vec![Action::OpenModal(Box::new(modal))])
    }

    fn submit(&mut self, ctx: &Ctx) -> Result<Vec<Action>> {
        let value = self.input.value().trim().to_string();
        match self.prompt.as_ref().unwrap() {
            Prompt::Project => {
                let dir = std::fs::canonicalize(paths::expand_tilde(&value))?;
                ensure!(dir.is_dir(), "project must be a directory");
                self.project = dir;
                self.prompt = None;
                // The rows show where the entry is deployed, so they follow the project.
                if self.pages.len() == 1
                    && let Some(b) = self.bundle.clone()
                {
                    *self = Self::for_bundle(b, Some(self.project.clone()), ctx);
                }
            }
            Prompt::Name => {
                ensure!(
                    !skills::bundle::directory(&ctx.ws.root, &value)?.try_exists()?,
                    "Router already exists"
                );
                self.edit(Prompt::Purpose(value), "");
            }
            Prompt::Purpose(name) => {
                ensure!(!value.is_empty(), "enter a description");
                let b = Bundle::new(name.clone(), Kind::Router, value);
                self.edit(Prompt::Branch(Some(b)), "");
            }
            Prompt::Branch(new) => {
                let b = new
                    .clone()
                    .or_else(|| self.bundle.clone())
                    .context("select a Router")?;
                return self.confirm(b, self.bundle.clone(), &value, None);
            }
        }
        Ok(vec![])
    }

    fn activate(&mut self, ctx: &Ctx, key: KeyCode) -> Result<Vec<Action>> {
        if self.prompt.is_some() {
            return self.submit(ctx);
        }
        let choice = self.selected();
        if key == KeyCode::Char('x')
            && let Choice::Member(member) = choice
        {
            let b = self.bundle.clone().unwrap();
            return self.confirm(b.clone(), Some(b), &self.page().branch, Some(&member));
        }
        if key == KeyCode::Char('u') && !matches!(choice, Choice::Place(_)) {
            return Ok(vec![]);
        }
        if key == KeyCode::Char('x') {
            return Ok(vec![]);
        }
        match choice {
            Choice::Place(local) => {
                let selection = self.bundle.as_ref().map_or_else(
                    || Selection::Skills(self.keys.clone()),
                    |b| Selection::Bundle(b.name.clone()),
                );
                let install = key != KeyCode::Char('u');
                let plan =
                    paired::plan(ctx.ws, selection, local.then_some(&self.project), install)?;
                let verb = if install { "Deploy" } else { "Undeploy" };
                let title = format!(" {verb} {} ", if local { "Local" } else { "Global" });
                let lines = plan.lines();
                let modal = if plan.actions.is_empty() {
                    Modal::message(title, lines)
                } else {
                    let modal =
                        Modal::confirm_write(title, lines, Box::new(move |ws| plan.apply(ws)))
                            .deployment_only();
                    if install {
                        modal.apply_label(verb)
                    } else {
                        modal.destructive(verb)
                    }
                };
                return Ok(vec![Action::OpenModal(Box::new(modal))]);
            }
            Choice::Browse => self.browse(ctx)?,
            Choice::New => self.edit(Prompt::Name, ""),
            Choice::Open(name) => {
                self.bundle = Some(Bundle::open(&ctx.ws.root, &name)?);
                if let Err(e) = self.open_branch(ctx, String::new(), false) {
                    self.bundle = None;
                    return Err(e);
                }
            }
            Choice::Branch(branch) => self.open_branch(ctx, branch, false)?,
            Choice::Add => self.edit(Prompt::Branch(None), &self.page().branch.clone()),
            Choice::Index => {
                let bundle = self.bundle.as_ref().unwrap();
                bundle.index(&ctx.ws.root, false)?;
                self.reader = Some(Reader::open(bundle.index_path(&ctx.ws.root)?));
            }
            Choice::Entry => {
                let dir = bundle::directory(&ctx.ws.root, &self.bundle.as_ref().unwrap().name)?;
                self.reader = Some(Reader::open(dir.join("SKILL.md")));
            }
            Choice::Member(key) => {
                self.reader = Some(Reader::open(bundle::source(&ctx.ws.root, &key)?))
            }
            Choice::Refresh => {
                let name = &self.bundle.as_ref().unwrap().name;
                self.bundle = Some(Bundle::open(&ctx.ws.root, name)?);
                self.open_branch(ctx, self.page().branch.clone(), true)?;
            }
        }
        Ok(vec![])
    }

    pub fn hints(&self) -> Hints {
        if self.reader.is_some() {
            return Reader::hints();
        }
        if let Some(p) = &self.prompt {
            return if matches!(p, Prompt::Project) {
                &[
                    ("type", "project path"),
                    ("Enter", "confirm"),
                    ("Esc", "back"),
                ]
            } else {
                &[("Enter", "next"), ("Esc", "back")]
            };
        }
        if let Some(hints) = self.focus.button_hints() {
            return hints;
        }
        if self.bundle.is_some() && self.pages.len() == 1 {
            &[
                ("Enter", "deploy"),
                ("u", "undeploy"),
                ("p", "project path"),
                ("Esc", "back"),
            ]
        } else if self.bundle.is_some() {
            &[
                ("Enter", "open"),
                ("x", "remove member"),
                ("u", "undeploy"),
                ("p", "project"),
                ("Esc", "back"),
            ]
        } else {
            &[
                ("Enter", "open"),
                ("u", "undeploy"),
                ("p", "project path"),
                ("a", "advanced"),
                ("Esc", "back"),
            ]
        }
    }

    pub fn footer_help(&self) -> Help<'_> {
        Help::new(self.hints())
    }

    pub fn paste(&mut self, text: &str) -> Vec<Action> {
        if self.prompt.is_some()
            && let Err(error) = self.input.paste(text)
        {
            self.error = Some(error.into());
        }
        vec![]
    }

    pub fn key(&mut self, k: KeyEvent, ctx: &Ctx) -> Vec<Action> {
        if let Some(reader) = &mut self.reader {
            if reader.key(k) {
                self.reader = None;
            }
            return vec![];
        }
        self.error = None;
        if k.code == KeyCode::Esc || (self.prompt.is_none() && k.code == KeyCode::Char('q')) {
            self.focus = ChoiceFocus::List;
            if self.prompt.take().is_some() {
                return vec![];
            }
            if self.pages.len() == 1 {
                return vec![Action::CloseModal];
            }
            self.pages.pop();
            if self.pages.len() < 3 {
                self.bundle = None;
            }
            return vec![];
        }
        if self.prompt.is_some() {
            if k.code != KeyCode::Enter {
                self.input.handle_key(k);
                return vec![];
            }
        } else {
            let page = self.pages.last_mut().unwrap();
            let len = page.rows.len();
            if let Some(event) = self
                .focus
                .key(k.code, page.list.selected() == Some(len - 1))
            {
                match event {
                    ChoiceEvent::Moved => return vec![],
                    ChoiceEvent::Cancel => return vec![Action::CloseModal],
                    ChoiceEvent::Apply => self.focus = ChoiceFocus::List,
                }
            } else {
                match k.code {
                    KeyCode::Up | KeyCode::Char('k') => page.list.move_by(-1, len),
                    KeyCode::Down | KeyCode::Char('j') => page.list.move_by(1, len),
                    KeyCode::PageDown => page.list.move_by(page.list.rows.height as i32, len),
                    KeyCode::PageUp => page.list.move_by(-(page.list.rows.height as i32), len),
                    KeyCode::Home => page.list.first(len),
                    KeyCode::End => page.list.select(Some(len - 1)),
                    KeyCode::Char('a') if self.bundle.is_none() => {
                        return vec![Action::OpenModal(Box::new(Modal::AdvancedTargets(
                            Box::new(AgentPicker::new(self.keys.clone(), ctx)),
                        )))];
                    }
                    KeyCode::Char('p') => {
                        self.edit(Prompt::Project, &self.project.display().to_string())
                    }
                    KeyCode::Enter | KeyCode::Char(' ' | 'u' | 'x') => {}
                    _ => return vec![],
                }
                if !matches!(k.code, KeyCode::Enter | KeyCode::Char(' ' | 'u' | 'x')) {
                    return vec![];
                }
            }
        }
        self.activate(ctx, k.code).unwrap_or_else(|error| {
            self.error = Some(format!("{error:#}"));
            vec![]
        })
    }

    pub fn mouse(&mut self, m: MouseEvent, ctx: &Ctx) -> Vec<Action> {
        if let Some(reader) = &mut self.reader {
            reader.mouse(m);
            return vec![];
        }
        match widgets::popup_mouse(m, self.rect) {
            widgets::PopupMouse::OutsidePress => return vec![Action::CloseModal],
            widgets::PopupMouse::Inside => {}
            _ => return vec![],
        }
        let page = self.pages.last_mut().unwrap();
        let scrollable = self.prompt.is_none() && page.list.rows.contains((m.column, m.row).into());
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let pos = (m.column, m.row).into();
                if self.buttons[1].contains(pos) {
                    return vec![Action::CloseModal];
                }
                if !self.buttons[0].contains(pos) {
                    if self.prompt.is_some() || !page.list.rows.contains(pos) {
                        return vec![];
                    }
                    let Some(i) = page.list.row_at(m.row, page.rows.len()) else {
                        return vec![];
                    };
                    page.list.select(Some(i));
                }
                self.focus = ChoiceFocus::List;
                return self.key(KeyEvent::from(KeyCode::Enter), ctx);
            }
            MouseEventKind::ScrollUp if scrollable => page.list.move_by(-3, page.rows.len()),
            MouseEventKind::ScrollDown if scrollable => page.list.move_by(3, page.rows.len()),
            _ => {}
        }
        vec![]
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect, ctx: &Ctx) {
        if let Some(reader) = &mut self.reader {
            reader.draw(f, area, ctx);
            return;
        }
        let th = &ctx.settings.theme;
        let height = (self.page().rows.len().min(14) as u16 + 8).max(12);
        let size = widgets::popup_size(area, PopupClass::Choice, height, (20, 7));
        self.rect = size.outer;
        f.render_widget(PopupSurface, self.rect);
        let title = self
            .prompt
            .as_ref()
            .map(Prompt::label)
            .unwrap_or_else(|| self.page().title.as_str());
        f.render_widget(th.block(format!(" {title} "), true), self.rect);
        self.buttons = [Rect::default(); 2];
        self.pages.last_mut().unwrap().list.rows = Rect::default();
        if !size.usable {
            widgets::popup_too_small(f, size, th);
            return;
        }
        let inner = size.inner;
        let row = |y| Rect::new(inner.x, y, inner.width, 1);
        let mut project = format!("Project · {}", paths::contract_tilde(&self.project));
        if unicode_width::UnicodeWidthStr::width(project.as_str()) > inner.width as usize {
            project = format!(
                "Project · …/{}",
                self.project
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            );
        }
        f.render_widget(
            Paragraph::new(display_safe(&project)).style(th.dim()),
            row(inner.y),
        );
        let page = self.pages.last_mut().unwrap();
        page.list.rows = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 5);
        if let Some(prompt) = &self.prompt {
            f.render_widget(Paragraph::new(prompt.label()), row(inner.y + 1));
            self.input.render(f, row(inner.y + 2), true, "", th);
        } else {
            let rows = page
                .rows
                .iter()
                .map(|(label, _)| display_safe(label).into_owned());
            f.render_stateful_widget(
                List::new(rows).highlight_style(th.selected()),
                page.list.rows,
                &mut page.list.state,
            );
        }
        let hint = if self.prompt.is_some() || self.focus != ChoiceFocus::List {
            ""
        } else if self.bundle.is_some() && self.pages.len() == 1 {
            "Enter deploy · u undeploy · p project"
        } else if self.bundle.is_some() {
            "Enter read / choose · x remove · u undeploy"
        } else {
            "p project · u undeploy · a advanced"
        };
        let text = self.error.as_deref().unwrap_or(hint);
        f.render_widget(
            Paragraph::new(display_safe(text))
                .style(th.accent())
                .wrap(ratatui::widgets::Wrap { trim: false }),
            Rect::new(inner.x, inner.bottom() - 4, inner.width, 2),
        );
        self.buttons = choice_footer::draw_with_labels(
            f,
            Rect::new(inner.x, inner.bottom() - 2, inner.width, 2),
            self.focus,
            true,
            "",
            ("Next", "Cancel"),
            th,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use skills::Workspace;

    #[test]
    fn project_override_no_agents_and_reader_return_at_both_widths() {
        let temp = skills::ops::DownloadDir::new("quick-picker").unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut ws = Workspace::open(temp.path()).unwrap();
        ws.config.agents.clear();
        ws.inventory_project = Some(project.clone());
        let skill = ws.root.join("example");
        std::fs::create_dir(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: sample\n---\n你好\n").unwrap();
        let keys = vec!["example".to_string()];
        let mut tree = Bundle::new("writing".into(), Kind::Tree, "Draft documents".into());
        tree.add("docs/review", &keys);
        tree.save(&ws, None).unwrap();
        let snap = ws.scan().unwrap();
        let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
        let ctx = Ctx {
            ws: &ws,
            snap: &snap,
            settings: &settings,
        };
        for (width, height) in [(44, 14), (100, 28)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut picker = DeployPicker::new(keys.clone(), &ctx);
            assert_eq!(picker.project, project);
            terminal.draw(|f| picker.draw(f, f.area(), &ctx)).unwrap();
            let before = picker.page().list.selected();
            let mouse = MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: crossterm::event::KeyModifiers::NONE,
            };
            assert!(picker.mouse(mouse, &ctx).is_empty());
            assert_eq!(picker.page().list.selected(), before);
            terminal
                .draw(|f| picker.draw(f, Rect::new(0, 0, 10, 4), &ctx))
                .unwrap();
            assert!(picker.buttons.iter().all(|rect| rect.is_empty()));
            assert!(picker.page().list.rows.is_empty());
            let mut press = |key| {
                let actions = picker.key(KeyEvent::from(key), &ctx);
                terminal.draw(|f| picker.draw(f, f.area(), &ctx)).unwrap();
                actions
            };
            use KeyCode::*;
            for key in [
                Down, Down, Enter, Down, Enter, End, Enter, End, Enter, End, Enter, Esc,
            ] {
                assert!(press(key).is_empty());
            }
            assert!(matches!(picker.selected(),Choice::Member(ref k) if k=="example"));
            assert!(picker.reader.is_none());
            assert_eq!(picker.page().branch, "docs/review");
            assert!(!project.join(".agents").exists());
        }
    }
}
