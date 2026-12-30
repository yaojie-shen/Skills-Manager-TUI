//! Actions-menu key hints checked through real views, help, and cell-level rendering.
use super::*;
use crate::tui::components::context_menu::{Command, Item, Request, Target};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use skills::{
    config::{AgentConfig, TagConfig},
    preset::Preset,
    repository::Repository,
};

fn key(app: &mut App, code: KeyCode) {
    app.handle(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn fixture() -> (skills::ops::DownloadDir, App) {
    let root = skills::ops::DownloadDir::new("menu-key-tests").unwrap();
    let library = root.path().join("library");
    let agent = root.path().join("agent");
    std::fs::create_dir_all(&library).unwrap();
    Config {
        agents: vec![AgentConfig {
            key: "sample-agent".into(),
            name: "Sample agent".into(),
            skills_dir: agent.display().to_string(),
        }],
        tags: vec![TagConfig {
            name: "中文标签很长的名称".repeat(5),
            skills: vec!["sample".into()],
            color: None,
            description: None,
        }],
        ..Default::default()
    }
    .save(&library)
    .unwrap();
    std::fs::create_dir_all(library.join("中文缺失技能名称".repeat(5))).unwrap();
    std::fs::create_dir_all(&agent).unwrap();
    std::os::unix::fs::symlink(library.join("sample"), agent.join("sample")).unwrap();
    std::os::unix::fs::symlink(library.join("missing-target"), agent.join("broken")).unwrap();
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
    for (path, name) in [
        ("sample", "sample"),
        ("repos/demo/repo-skill", "repo-skill"),
    ] {
        std::fs::create_dir_all(library.join(path)).unwrap();
        std::fs::write(
            library.join(path).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Sample skill\n---\nBody"),
        )
        .unwrap();
    }
    ws.presets
        .save(&Preset {
            name: "中文预设很长的名称".repeat(5),
            skills: vec!["sample".into()],
            ..Default::default()
        })
        .unwrap();
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new_with_launch_directory(ws, tx, Some(&library)).unwrap();
    app.ws.inventory_products = Some(BTreeSet::from(["sample-agent".into()]));
    let ctx = Ctx {
        ws: &app.ws,
        snap: &app.snap,
        settings: &app.settings,
    };
    app.agents.refresh(&ctx);
    (root, app)
}

fn draw_app(app: &mut App, w: u16, h: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    terminal.backend().buffer().clone()
}

fn draw_menu(menu: &mut ContextMenu, w: u16, h: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|f| menu.draw(f, f.area(), &Theme::default()))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn text(buffer: &Buffer, rect: Rect) -> String {
    (rect.x..rect.right())
        .map(|x| buffer[(x, rect.y)].symbol())
        .collect()
}

fn right_click(app: &mut App, x: u16, y: u16) {
    app.handle(Msg::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
}

// Literal key columns are independent of the production presentation helper.
fn expected_keys(request: &Request) -> &'static str {
    match &request.target {
        Target::Tag(_) => "edrmcx",
        Target::Preset(_) => "ebmdr cx",
        Target::Repository(_) => "fuirx",
        Target::Router(name) if name.is_empty() => "c",
        Target::Router(_) => "env/toiubcdrx",
        Target::Entry { scope, .. } if scope.is_empty() => " Uax",
        Target::Entry { .. } => " xra",
        Target::Batch { .. } if request.items.last().unwrap().command == Command::Remove => "tpdx",
        Target::Batch { .. } => "tpd",
        Target::Skill(_)
            if request
                .items
                .iter()
                .any(|item| item.command == Command::Accept) =>
        {
            " !tpdnrsuUax"
        }
        Target::Skill(_) => " !tpdnrsuUx",
    }
}

fn check_render(request: &Request, keys: &str, w: u16) {
    assert_eq!(request.items.len(), keys.len(), "{}", request.title);
    let mut menu = ContextMenu::keyboard(request.clone());
    let buffer = draw_menu(&mut menu, w, 40);
    for (item, shown) in request.items.iter().zip(keys.chars()) {
        let rect = menu.hit_rect_for(item.command).unwrap();
        assert_eq!(
            buffer[(rect.right() - 2, rect.y)].symbol(),
            shown.to_string()
        );
        assert_eq!(buffer[(rect.right() - 1, rect.y)].symbol(), " ");
        let label_rect = Rect::new(rect.x + 2, rect.y, rect.width.saturating_sub(6), 1);
        let mut expected = Buffer::empty(label_rect);
        expected.set_string(
            label_rect.x,
            label_rect.y,
            fit(&item.label, label_rect.width as usize),
            ratatui::style::Style::default(),
        );
        assert_eq!(text(&buffer, label_rect), text(&expected, label_rect));
        assert_eq!(buffer[(rect.right() - 4, rect.y)].symbol(), " ");
        assert_eq!(buffer[(rect.right() - 3, rect.y)].symbol(), " ");
    }
}

fn check_help(app: &mut App, request: &Request, keys: &str) {
    app.context_menu = Some(ContextMenu::keyboard(request.clone()));
    key(app, KeyCode::F(1));
    let lines = &app
        .context_help
        .as_ref()
        .expect("F1 opens contextual help")
        .lines;
    for (item, shown) in request.items.iter().zip(keys.chars()) {
        let prefix = format!("{shown}  ");
        let suffix = item
            .disabled
            .as_ref()
            .map_or(String::new(), |reason| format!(" · unavailable: {reason}"));
        assert!(
            lines.contains(&format!("{prefix}{}{suffix}", item.label)),
            "{}: {lines:?}",
            item.label
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with(&format!("Enter  {}", item.label))
                    || line.starts_with(&format!("Null  {}", item.label)))
        );
    }
    key(app, KeyCode::Esc);
    assert!(app.context_menu.is_some(), "help must restore menu");
    key(app, KeyCode::Esc);
}

#[test]
fn context_menu_real_mouse_menus_render_keys_and_help_at_80_and_60_columns() {
    let (_root, mut app) = fixture();
    let mut covered = BTreeSet::new();
    for tab in Tab::ALL {
        app.apply(Action::SwitchTab(tab));
        app.enter_page();
        draw_app(&mut app, 80, 40);
        let mut seen = BTreeSet::new();
        for y in 1..39 {
            for x in 0..80 {
                right_click(&mut app, x, y);
                let Some(menu) = &app.context_menu else {
                    continue;
                };
                let request = menu.request.clone();
                key(&mut app, KeyCode::Esc);
                let signature = format!("{:?}", request.target);
                if !seen.insert(signature) {
                    continue;
                }
                let kind = match &request.target {
                    Target::Entry { scope, .. } if scope.is_empty() => "library-issue",
                    Target::Entry { .. } if tab == Tab::Health => "agent-issue",
                    Target::Entry { .. } => "agent-entry",
                    _ => "skill",
                };
                covered.insert(format!("{tab:?}/{kind}"));
                let keys = expected_keys(&request);
                for w in [80, 60] {
                    check_render(&request, keys, w);
                }
                check_help(&mut app, &request, keys);
            }
        }
    }
    for expected in [
        "Search/skill",
        "Tags/skill",
        "Presets/skill",
        "Repos/skill",
        "Agents/agent-entry",
        "Health/library-issue",
        "Health/agent-issue",
    ] {
        assert!(
            covered.contains(expected),
            "missing {expected}: {covered:?}"
        );
    }
}

#[test]
fn context_menu_real_group_menus_include_preset_keyless_merge_and_untagged_disabled() {
    let (_root, mut app) = fixture();
    let mut saw_untagged = false;
    let mut saw_unicode_group = false;
    for tab in [Tab::Tags, Tab::Presets, Tab::Repos] {
        app.apply(Action::SwitchTab(tab));
        app.enter_page();
        let mut covered = 0;
        for _ in 0..6 {
            key(&mut app, KeyCode::Char('a'));
            if let Some(menu) = &app.context_menu {
                let request = menu.request.clone();
                assert!(matches!(
                    request.target,
                    Target::Tag(_) | Target::Preset(_) | Target::Repository(_)
                ));
                if matches!(&request.target, Target::Tag(name) if name == "(untagged)") {
                    saw_untagged = true;
                    assert!(request.items[0].disabled.is_none());
                    assert!(
                        request.items[1..]
                            .iter()
                            .all(|item| item.disabled.is_some())
                    );
                }
                if request.title.contains('中') {
                    saw_unicode_group = true;
                    let mut menu = ContextMenu::keyboard(request.clone());
                    let buffer = draw_menu(&mut menu, 60, 40);
                    let area = menu.menu_area();
                    let title_row = text(&buffer, Rect::new(area.x, area.y, area.width, 1));
                    assert!(
                        title_row.contains('…'),
                        "title {:?} rendered {title_row:?}, area {area:?}",
                        request.title
                    );
                }
                let keys = expected_keys(&request);
                for w in [80, 60] {
                    check_render(&request, keys, w);
                }
                check_help(&mut app, &request, keys);
                covered += 1;
            }
            key(&mut app, KeyCode::Down);
        }
        assert!(covered > 0, "no group menu for {tab:?}");
    }
    assert!(saw_untagged);
    assert!(saw_unicode_group);
}

#[test]
fn context_menu_real_keyboard_batch_menus_render_keys() {
    for tab in [Tab::Search, Tab::Tags, Tab::Presets, Tab::Repos] {
        let (_root, mut app) = fixture();
        app.switch_tab(tab);
        app.enter_page();
        if tab != Tab::Search {
            key(&mut app, KeyCode::Enter);
        }
        key(&mut app, KeyCode::Char('m'));
        app.handle(Msg::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        )));
        key(&mut app, KeyCode::Char('a'));
        let request = app
            .context_menu
            .as_ref()
            .expect("batch keyboard menu")
            .request
            .clone();
        assert!(
            matches!(request.target, Target::Batch { .. }),
            "{tab:?}: {:?}",
            request.target
        );
        let keys = expected_keys(&request);
        for w in [80, 60] {
            check_render(&request, keys, w);
        }
    }
}

fn synthetic(items: Vec<Item>) -> Request {
    Request {
        title: "Actions".into(),
        detail: String::new(),
        target: Target::Skill("sample".into()),
        items,
    }
}

#[test]
fn context_menu_tags_disabled_omits_tag_key_without_moving_other_columns() {
    let (_root, mut app) = fixture();
    app.settings.tags_enabled = false;
    app.enter_page();
    app.search.focus_list();
    key(&mut app, KeyCode::Char('a'));
    let request = app.context_menu.as_ref().unwrap().request.clone();
    assert!(
        !request
            .items
            .iter()
            .any(|item| item.command == Command::Tags)
    );
    let keys = " !pdnrsuUax";
    for w in [80, 60] {
        check_render(&request, keys, w);
    }
    check_help(&mut app, &request, keys);
    key(&mut app, KeyCode::Char('m'));
    app.handle(Msg::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::CONTROL,
    )));
    key(&mut app, KeyCode::Char('a'));
    let request = app.context_menu.as_ref().unwrap().request.clone();
    assert!(matches!(request.target, Target::Batch { .. }));
    for w in [80, 60] {
        check_render(&request, "pd", w);
    }
    check_help(&mut app, &request, "pd");
}

#[test]
fn context_menu_full_app_draw_preserves_key_accent_and_footer_navigation() {
    let (_root, mut app) = fixture();
    app.switch_tab(Tab::Presets);
    app.enter_page();
    key(&mut app, KeyCode::Char('a'));
    let original_keys = app.footer_hints();
    let original_detail = app.footer_help().detail.to_string();
    assert_eq!(original_detail, "Edit skills");
    for w in [80, 60] {
        let buffer = draw_app(&mut app, w, 40);
        let menu = app.context_menu.as_ref().unwrap();
        let rect = menu.hit_rect_for(Command::EditMembers).unwrap();
        assert!(text(&buffer, rect).starts_with("› Edit skills"));
        assert_eq!(buffer[(rect.right() - 2, rect.y)].symbol(), "e");
        assert_eq!(buffer[(rect.right() - 1, rect.y)].symbol(), " ");
        assert_eq!(
            buffer[(rect.right() - 2, rect.y)].fg,
            app.settings.theme.accent
        );
        assert_eq!(
            buffer[(rect.right() - 2, rect.y)].bg,
            app.settings.theme.selection_bg
        );
        assert!(
            buffer[(rect.right() - 2, rect.y)]
                .modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(app.footer_hints(), original_keys);
        assert_eq!(app.footer_help().detail, original_detail);
        let footer = text(&buffer, Rect::new(0, 39, w, 1));
        assert!(
            footer.contains("choose") && footer.contains("close"),
            "{footer}"
        );
        assert!(
            !footer.contains("e Edit skills"),
            "item key must not be added to footer: {footer}"
        );
    }
}

#[test]
fn context_menu_keyless_help_does_not_advertise_enter_null_or_function_keys() {
    let (_root, mut app) = fixture();
    let request = synthetic(vec![
        Item::new(Command::Open, "View skill", KeyCode::Enter, true, "", 0),
        Item::new(Command::Merge, "Merge", KeyCode::Null, false, "No peer", 0),
        Item::new(Command::Note, "Edit note", KeyCode::F(3), true, "", 0),
    ]);
    app.context_menu = Some(ContextMenu::keyboard(request));
    key(&mut app, KeyCode::F(1));
    let lines = &app.context_help.as_ref().unwrap().lines;
    for label in ["View skill", "Merge · unavailable: No peer", "Edit note"] {
        assert!(
            lines.iter().any(|line| line.trim_start() == label),
            "{lines:?}"
        );
    }
    assert!(!lines.iter().any(|line| line.starts_with("Enter  View")
        || line.starts_with("Null")
        || line.starts_with("F3")));
}
