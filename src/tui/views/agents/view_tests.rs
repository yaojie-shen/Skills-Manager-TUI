//! Scope projections exercise real Agents input and TestBackend frames; fixtures
//! only use disposable Library and agent directories.
use super::*;
use ratatui::{Terminal, backend::TestBackend};
use skills::{
    Workspace,
    config::{AgentConfig, Config},
};

fn fixture() -> (skills::ops::DownloadDir, Workspace) {
    let temp = skills::ops::DownloadDir::new("agents-view-options").unwrap();
    let root = temp.path().join("library");
    let target = temp.path().join("agent");
    std::fs::create_dir_all(&target).unwrap();
    for name in ["alpha", "beta", "gamma", "undeployed"] {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} tools\n---\nshared content"),
        )
        .unwrap();
        if name != "undeployed" {
            std::os::unix::fs::symlink(path, target.join(name)).unwrap();
        }
    }
    for (name, display) in [("owned", "own-tools"), ("shadow", "alpha-copy")] {
        let path = target.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {display}\ndescription: Agent tools\n---\nshared content"),
        )
        .unwrap();
    }
    std::os::unix::fs::symlink(temp.path().join("missing"), target.join("broken")).unwrap();
    Config {
        agents: vec![AgentConfig {
            key: "sample".into(),
            name: "Sample".into(),
            skills_dir: target.display().to_string(),
        }],
        ..Default::default()
    }
    .save(&root)
    .unwrap();
    let ws = Workspace::open(&root).unwrap();
    for (name, keys) in [
        ("Backend", vec!["alpha", "beta", "undeployed"]),
        ("Shared", vec!["alpha"]),
    ] {
        ws.presets
            .save(&Preset {
                name: name.into(),
                skills: keys.into_iter().map(str::to_string).collect(),
                ..Default::default()
            })
            .unwrap();
    }
    (temp, ws)
}

fn view(ctx: &Ctx) -> AgentsView {
    let mut view = AgentsView::default();
    view.refresh_current(ctx);
    view.set_focus(Focus::Entries);
    view
}
fn key(view: &mut AgentsView, code: KeyCode, ctx: &Ctx) -> Vec<Action> {
    view.handle_key(KeyEvent::new(code, KeyModifiers::NONE), ctx)
}
fn click(view: &mut AgentsView, rect: Rect, ctx: &Ctx) {
    view.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        ctx,
    );
}
fn render(view: &mut AgentsView, ctx: &Ctx, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| view.draw(frame, frame.area(), ctx))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .chunks(width.max(1) as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}
fn choose(view: &mut AgentsView, choice: ViewChoice, ctx: &Ctx) {
    view.handle_view_menu_event(ViewMenuEvent::Change(choice), ctx);
}
fn selected_name(view: &AgentsView, ctx: &Ctx) -> String {
    view.selected_row(&view.rows(ctx)).unwrap().name.clone()
}

#[test]
fn preset_projection_counts_actions_and_owned_membership_stay_unique() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    let text = render(&mut view, &ctx, 120, 36);
    assert!(
        text.contains("by preset") && text.contains("3 linked"),
        "{text}"
    );
    let backend = view
        .organized
        .groups
        .iter()
        .find(|g| g.id == GroupId::Preset("Backend".into()))
        .unwrap();
    assert_eq!((backend.hits.len(), backend.total), (2, 2)); // not Library-wide 3
    assert_eq!(view.caps.len(), 6);
    assert_eq!(view.row_ids.len(), 6);
    let rows = view.rows(&ctx);
    let alpha = rows.iter().position(|row| row.key == "alpha").unwrap();
    let copies: Vec<_> = view
        .entries
        .entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            matches!(e, GroupedEntry::Skill { hit, .. } if *hit == alpha).then_some(i)
        })
        .collect();
    assert_eq!(copies.len(), 2);
    let mut targets = vec![];
    for index in copies {
        view.entries.select(Some(index));
        assert!(view.selected_caps().linked);
        targets.push(view.entry_menu(&ctx).unwrap().target);
    }
    assert_eq!(targets[0], targets[1]);
    let actions = view.select_skills(&ctx, None);
    let Action::SelectAgentSkills { keys, .. } = &actions[0] else {
        panic!("unique selection")
    };
    assert_eq!(keys.len(), 3);
    view.search_panel.input.set("alpha");
    view.rebuild_current(&ctx);
    let group = view
        .organized
        .groups
        .iter()
        .find(|g| g.id == GroupId::Preset("Backend".into()))
        .unwrap();
    assert_eq!((group.hits.len(), group.total), (1, 2));
    view.search_panel.input.clear();
    for grouping in [GroupMode::Preset, GroupMode::Tag, GroupMode::Repository] {
        for order in [GroupOrder::Name, GroupOrder::Count] {
            choose(&mut view, ViewChoice::Group(grouping), &ctx);
            choose(&mut view, ViewChoice::Order(order), &ctx);
            let last = view.organized.groups.last().unwrap();
            assert_eq!(last.id, GroupId::AgentOwned);
            assert_eq!((last.hits.len(), last.total), (3, 3));
        }
    }
}

#[test]
fn flat_sort_relevance_and_field_only_auto_match_scope_contract() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    choose(&mut view, ViewChoice::Group(GroupMode::None), &ctx);
    let rows = view.rows(&ctx);
    let displayed: Vec<_> = view
        .organized
        .flat
        .iter()
        .map(|&i| rows[i].name.as_str())
        .collect();
    assert_eq!(
        displayed,
        ["alpha", "beta", "gamma", "shadow", "broken", "owned"]
    ); // card names, ours first
    choose(&mut view, ViewChoice::Sort(SortMode::NameDesc), &ctx);
    assert!(view.organized.flat[..3].iter().all(|&i| rows[i].linked));
    view.search_panel.input.set("shared");
    choose(&mut view, ViewChoice::Sort(SortMode::Relevance), &ctx);
    assert_eq!(
        view.organized.flat,
        (0..view.rows(&ctx).len()).collect::<Vec<_>>()
    );
    choose(&mut view, ViewChoice::Group(GroupMode::Auto), &ctx);
    assert!(view.organized.groups.is_empty());
    view.search_panel.input.set("preset:Backend");
    view.rebuild_current(&ctx);
    assert!(!view.organized.groups.is_empty());
}

#[test]
fn headers_keys_buttons_mouse_and_selection_anchors() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    render(&mut view, &ctx, 120, 36);
    let alpha = view
        .rows(&ctx)
        .iter()
        .position(|row| row.key == "alpha")
        .unwrap();
    view.entries.select(
        view.entries
            .find_skill(alpha, Some(&GroupId::Preset("Shared".into()))),
    );
    choose(&mut view, ViewChoice::Sort(SortMode::NameDesc), &ctx);
    assert_eq!(selected_name(&view, &ctx), "alpha");
    view.search_panel.input.set("alpha");
    view.rebuild_current(&ctx);
    assert_eq!(selected_name(&view, &ctx), "alpha");
    view.refresh_current(&ctx);
    assert_eq!(selected_name(&view, &ctx), "alpha");
    view.search_panel.input.clear();
    view.rebuild_current(&ctx);
    view.set_all_groups_collapsed(true, &ctx);
    assert!(
        matches!(view.entries.selected_entry(), Some(GroupedEntry::Header { group }) if view.organized.groups[*group].id == GroupId::Preset("Shared".into()))
    );
    assert!(view.actions_menu(&ctx).is_none());
    assert!(!view.selected_caps().linked);
    assert!(view.repair(&ctx, &view.rows(&ctx), true).is_empty());
    view.preview_entry(&ctx);
    assert!(!view.preview.is_open());
    for code in [
        KeyCode::Enter,
        KeyCode::Char(' '),
        KeyCode::Right,
        KeyCode::Char('h'),
        KeyCode::Char('l'),
        KeyCode::Left,
    ] {
        let before = view.selected_group_collapsed();
        key(&mut view, code, &ctx);
        let expected = match code {
            KeyCode::Enter | KeyCode::Char(' ') => !before,
            KeyCode::Right | KeyCode::Char('l') => false,
            _ => true,
        };
        assert_eq!(view.selected_group_collapsed(), expected);
    }
    view.handle_control_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), &ctx);
    assert!(view.collapsed.is_empty());
    render(&mut view, &ctx, 120, 36);
    let header = view.entries.cell(view.entries.selected().unwrap()).unwrap();
    click(&mut view, header, &ctx);
    assert!(view.selected_group_collapsed());
    for (control, collapsed) in [
        (ViewControl::CollapseAll, true),
        (ViewControl::ExpandAll, false),
    ] {
        render(&mut view, &ctx, 120, 36);
        let rect = view
            .view_buttons
            .iter()
            .find(|(_, c)| *c == control)
            .unwrap()
            .0;
        click(&mut view, rect, &ctx);
        assert_eq!(
            view.organized
                .groups
                .iter()
                .all(|g| view.collapsed.contains(&g.id)),
            collapsed
        );
    }
    view.handle_control_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), &ctx);
    assert_eq!(view.entries.entries.len(), view.organized.groups.len());
    view.set_all_groups_collapsed(false, &ctx);
    choose(&mut view, ViewChoice::Group(GroupMode::Repository), &ctx);
    view.entries.select(view.entries.find_skill(alpha, None));
    choose(&mut view, ViewChoice::Group(GroupMode::Preset), &ctx);
    assert_eq!(selected_name(&view, &ctx), "alpha");
}

#[test]
fn filtering_rebinds_preview_enter_and_context_to_the_drawn_card() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    render(&mut view, &ctx, 120, 36);
    view.search_panel.input.set("beta");
    view.rebuild_current(&ctx);
    render(&mut view, &ctx, 120, 36);
    if view.entries.selected_hit().is_none() {
        key(&mut view, KeyCode::Down, &ctx);
    }
    assert_eq!(selected_name(&view, &ctx), "beta");
    let rect = view.entries.cell(view.entries.selected().unwrap()).unwrap();
    let request = view.context_menu(rect.x, rect.y, &ctx).unwrap();
    assert!(matches!(request.target, Target::Entry { ref key, .. } if key == "beta"));
    key(&mut view, KeyCode::Enter, &ctx);
    assert!(view.preview.is_open());
    let text = render(&mut view, &ctx, 120, 36);
    assert!(text.contains("beta"));
    view.preview.close();
    view.search_panel.input.set("broken");
    view.rebuild_current(&ctx);
    render(&mut view, &ctx, 120, 36);
    view.entries.select(view.entries.first_skill());
    assert_eq!(selected_name(&view, &ctx), "broken");
    assert!(view.selected_caps().clean);
    assert_eq!(view.repair(&ctx, &view.rows(&ctx), true).len(), 1);
}

#[test]
fn menu_owns_input_from_every_focus_and_dismisses_without_reverting() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    for focus in [
        Focus::Agents,
        Focus::Scopes,
        Focus::Groups,
        Focus::Filters,
        Focus::Entries,
    ] {
        view.set_focus(focus);
        for close in [KeyCode::Enter, KeyCode::Esc, KeyCode::F(2)] {
            key(&mut view, KeyCode::F(2), &ctx);
            assert!(view.overlay_open() && view.mouse_overlay_open());
            render(&mut view, &ctx, 120, 36);
            key(&mut view, close, &ctx);
            assert!(!view.view_menu.is_open());
            assert_eq!(view.focus(), focus);
        }
    }
    view.filter_editing = true;
    view.search_panel.input.set("alpha");
    key(&mut view, KeyCode::F(2), &ctx);
    key(&mut view, KeyCode::Right, &ctx); // Group
    key(&mut view, KeyCode::Home, &ctx); // Auto
    assert_eq!(view.organization.grouping, GroupMode::Auto);
    assert!(view.organized.groups.is_empty());
    assert_eq!(view.search_panel.input.value(), "alpha");
    render(&mut view, &ctx, 120, 36);
    click(&mut view, Rect::new(0, 0, 1, 1), &ctx);
    assert!(!view.view_menu.is_open());
    assert_eq!(view.organization.grouping, GroupMode::Auto);
    assert!(view.filter_editing);
    view.filter_editing = false;
    view.entries.select(view.entries.first_skill());
    view.preview_entry(&ctx);
    key(&mut view, KeyCode::F(2), &ctx);
    assert!(view.view_menu.is_open() && !view.preview.is_open());
}

#[test]
fn grouped_frames_survive_all_small_sizes_and_emit_review_frames() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    // Avoid asynchronous inventory labels in the review frames.
    let dir = ws.config.agent("sample").unwrap().skills_path();
    view.scope_counts
        .insert(dir.clone(), count_scope_skills(&dir));
    let mut terminal = Terminal::new(TestBackend::new(206, 68)).unwrap();
    for width in 0..=200 {
        for height in 0..=60 {
            terminal
                .draw(|frame| {
                    let area = Rect::new(3, 4, width, height);
                    for cell in &mut frame.buffer_mut().content {
                        cell.set_symbol("~");
                    }
                    view.draw(frame, area, &ctx);
                    let buffer = frame.buffer_mut();
                    for y in 0..68 {
                        for x in 0..206 {
                            if !area.contains((x, y).into()) {
                                assert_eq!(buffer[(x, y)].symbol(), "~", "{area:?} at {x},{y}");
                            }
                        }
                    }
                })
                .unwrap();
        }
    }
    for (width, height) in [(120, 36), (60, 30)] {
        for grouping in [GroupMode::Preset, GroupMode::None] {
            choose(&mut view, ViewChoice::Group(grouping), &ctx);
            let text = render(&mut view, &ctx, width, height);
            if let Ok(path) = std::env::var("AGENTS_VIEW_RENDERS") {
                std::fs::write(format!("{path}-{width}-{height}-{grouping:?}.txt"), &text).unwrap();
            }
            assert!(text.contains("View"));
        }
    }
}

#[test]
fn flat_top_row_up_returns_to_filters_or_search_from_every_column() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    for chips in [true, false] {
        let mut view = view(&ctx);
        choose(&mut view, ViewChoice::Group(GroupMode::None), &ctx);
        if !chips {
            view.presets.clear();
            view.tags.clear();
        }
        render(&mut view, &ctx, 120, 36);
        let cols = view.entries.cols();
        assert!(cols > 1);
        assert!(view.entries.entries.len() > cols);
        for code in [KeyCode::Up, KeyCode::Char('k')] {
            for column in 0..cols {
                view.filter_editing = false;
                view.set_focus(Focus::Entries);
                key(&mut view, KeyCode::Home, &ctx);
                for _ in 0..column {
                    key(&mut view, KeyCode::Right, &ctx);
                }
                assert_eq!(view.entries.selected(), Some(column));
                key(&mut view, code, &ctx);
                assert_eq!(view.entries.selected(), Some(column));
                assert_eq!(view.filter_editing, !chips, "{code:?}, column {column}");
                assert_eq!(
                    view.focus(),
                    if chips {
                        Focus::Filters
                    } else {
                        Focus::Entries
                    },
                    "{code:?}, column {column}"
                );
            }
            view.filter_editing = false;
            view.set_focus(Focus::Entries);
            key(&mut view, KeyCode::Home, &ctx);
            key(&mut view, KeyCode::Down, &ctx);
            assert_eq!(view.entries.selected(), Some(cols));
            key(&mut view, code, &ctx);
            assert_eq!(view.entries.selected(), Some(0));
            assert_eq!(view.focus(), Focus::Entries);
            assert!(!view.filter_editing);
        }
    }
}

#[test]
fn grouped_first_skill_up_selects_header_before_leaving_entries() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    render(&mut view, &ctx, 120, 36);
    for code in [KeyCode::Up, KeyCode::Char('k')] {
        view.set_focus(Focus::Entries);
        key(&mut view, KeyCode::Home, &ctx);
        key(&mut view, KeyCode::Down, &ctx);
        assert!(matches!(
            view.entries.selected_entry(),
            Some(GroupedEntry::Skill { .. })
        ));
        key(&mut view, code, &ctx);
        assert!(matches!(
            view.entries.selected_entry(),
            Some(GroupedEntry::Header { .. })
        ));
        assert_eq!(view.focus(), Focus::Entries);
        key(&mut view, code, &ctx);
        assert_eq!(view.focus(), Focus::Filters);
    }
}

#[test]
fn flat_cards_keep_the_old_grid_cells_and_sort_is_independent_of_library() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    choose(&mut view, ViewChoice::Group(GroupMode::None), &ctx);
    for (layout, height) in [
        (UiLayout::Grid, 6),
        (UiLayout::List, 5),
        (UiLayout::Compact, 1),
    ] {
        for cols in [1, 2, 4] {
            let area = Rect::new(2, 3, 112, 50);
            let gap = u16::from(cols > 1);
            let mut previous = crate::tui::widgets::CardGrid::default();
            previous.layout(area, cols, height, gap, view.rows(&ctx).len());
            view.entries.layout(area, cols, height, gap);
            for (entry, hit) in view.organized.flat.iter().enumerate() {
                assert_eq!(
                    view.entries.cell(entry),
                    previous.cell(entry),
                    "{layout:?}: {hit}"
                );
            }
        }
    }
}

#[test]
fn tag_fallback_and_menu_mouse_wheel_follow_requested_preferences() {
    let (_temp, ws) = fixture();
    let snap = ws.scan().unwrap();
    let mut settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    settings.tags_enabled = false;
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    choose(&mut view, ViewChoice::Group(GroupMode::Tag), &ctx);
    assert_eq!(view.organization.grouping, GroupMode::Tag);
    assert!(view.organized.groups.iter().any(|g| g.id == GroupId::Local));
    key(&mut view, KeyCode::F(2), &ctx);
    let text = render(&mut view, &ctx, 120, 36);
    assert!(text.contains("Group by"));
    let rect = view.view_menu.rect;
    let actions = view.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: rect.x + 2,
            row: rect.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        &ctx,
    );
    assert!(matches!(
        actions.as_slice(),
        [Action::SetLayout {
            scope: LayoutScope::Agents,
            ..
        }]
    ));
    key(&mut view, KeyCode::Right, &ctx);
    let text = render(&mut view, &ctx, 120, 36);
    assert!(
        !text
            .lines()
            .any(|line| line.contains("○ Tag") || line.contains("● Tag"))
    );
    for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
        if !view.view_menu.is_open() {
            key(&mut view, KeyCode::F(2), &ctx);
        }
        render(&mut view, &ctx, 120, 36);
        view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(button),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &ctx,
        );
        assert!(!view.view_menu.is_open());
    }
}

#[test]
fn scope_record_lookup_preserves_first_match_and_deployed_precedence() {
    let (_temp, ws) = fixture();
    let mut snap = ws.scan().unwrap();
    let mut duplicate = snap.get("alpha").unwrap().clone();
    duplicate.key = "duplicate".into();
    duplicate.deploy.clear();
    snap.skills.insert(0, duplicate);
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let view = view(&ctx);
    let rows = view.scope_rows(&ctx, false);
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "alpha")
            .unwrap()
            .record
            .unwrap()
            .key,
        "alpha"
    );
    snap.agents[0].entries.insert(
        "alpha".into(),
        EntryState::Shadow {
            same_content: false,
        },
    );
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let rows = view.scope_rows(&ctx, false);
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "alpha")
            .unwrap()
            .record
            .unwrap()
            .key,
        "duplicate"
    );
}

#[test]
#[ignore = "manual navigation benchmark; no timing assertion on shared CI hosts"]
fn navigation_benchmark() {
    let (_temp, ws) = fixture();
    let mut snap = ws.scan().unwrap();
    let template = snap.get("alpha").unwrap().clone();
    snap.skills.clear();
    snap.agents[0].entries.clear();
    for i in 0..1000 {
        let mut record = template.clone();
        record.key = format!("skill-{i:04}");
        record.name = Some(record.key.clone());
        record.presets = vec![format!("Preset {}", i % 20)];
        snap.agents[0]
            .entries
            .insert(record.key.clone(), EntryState::Deployed);
        snap.skills.push(record);
    }
    let settings = crate::tui::settings::RuntimeSettings::new(&ws.config);
    let ctx = Ctx {
        ws: &ws,
        snap: &snap,
        settings: &settings,
    };
    let mut view = view(&ctx);
    for grouping in [GroupMode::Preset, GroupMode::None] {
        choose(&mut view, ViewChoice::Group(grouping), &ctx);
        let mut samples = Vec::new();
        for i in 0..36 {
            render(&mut view, &ctx, 120, 36);
            let start = std::time::Instant::now();
            key(&mut view, KeyCode::Down, &ctx);
            if i >= 5 {
                samples.push(start.elapsed());
            }
        }
        samples.sort();
        println!("{grouping:?} Down 1000 rows median {:?}", samples[15]);
    }
}
