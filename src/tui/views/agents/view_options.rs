//! Agents-only view preferences and projection of unique scope rows. Selection
//! binds to row identity plus group, never a display position or duplicate card.
use super::super::search::organization::Item as OrganizationItem;
use super::*;

pub(super) struct OrganizationSettings {
    pub grouping: GroupMode,
    pub sorting: SortMode,
    pub group_order: GroupOrder,
}

impl Default for OrganizationSettings {
    fn default() -> Self {
        Self {
            grouping: GroupMode::Preset,
            sorting: SortMode::Auto,
            group_order: GroupOrder::Name,
        }
    }
}

enum SelectionAnchor {
    Skill { id: RowId, group: Option<GroupId> },
    Header(GroupId),
}

impl AgentsView {
    pub(crate) fn preferences(
        &self,
        layout: Option<UiLayout>,
    ) -> crate::tui::view_state::Preferences {
        crate::tui::view_state::Preferences {
            layout,
            grouping: self.organization.grouping,
            sorting: self.organization.sorting,
            group_order: self.organization.group_order,
            collapsed: self.collapsed.clone(),
        }
    }

    pub(crate) fn restore_preferences(
        &mut self,
        preferences: &crate::tui::view_state::Preferences,
        ctx: &Ctx,
    ) {
        self.organization = OrganizationSettings {
            grouping: preferences.grouping,
            sorting: preferences.sorting,
            group_order: preferences.group_order,
        };
        self.collapsed = preferences.collapsed.clone();
        self.rebuild_folded(ctx);
    }

    fn free_text_search(&self) -> bool {
        !skills::search::Query::parse(self.search_panel.input.value())
            .text
            .trim()
            .is_empty()
    }

    fn selection_anchor(&self) -> Option<SelectionAnchor> {
        match self.entries.selected_entry()? {
            GroupedEntry::Skill { hit, group } => Some(SelectionAnchor::Skill {
                id: self.row_ids.get(*hit)?.clone(),
                group: group.clone(),
            }),
            GroupedEntry::Header { group } => Some(SelectionAnchor::Header(
                self.organized.groups.get(*group)?.id.clone(),
            )),
        }
    }

    /// Re-resolve against this handler's rows too: a filter or refresh can make
    /// the old numeric hit refer to another skill before the next frame arrives.
    pub(super) fn selected_row<'a, 'b>(&self, rows: &'a [Row<'b>]) -> Option<&'a Row<'b>> {
        let id = self.row_ids.get(self.entries.selected_hit()?)?;
        rows.iter().find(|row| &self.row_id(row) == id)
    }

    pub(super) fn rebuild_entries(&mut self, rows: &[Row<'_>], ctx: &Ctx) {
        let anchor = self.selection_anchor();
        let old_index = self.entries.selected();
        let ids: Vec<_> = rows.iter().map(|row| self.row_id(row)).collect();
        fn managed<'a>(row: &Row<'a>) -> Option<&'a skills::reconcile::SkillRecord> {
            (row.linked || row.state.is_none())
                .then_some(row.record)
                .flatten()
        }
        let items: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let record = managed(row);
                let name = record
                    .map(crate::tui::components::skill::display_name)
                    .or_else(|| {
                        let agent = ctx.snap.agent(&self.scope)?;
                        agent
                            .documents
                            .get(&row.name)
                            .map(|doc| doc.name.as_str())
                            .or_else(|| {
                                self.scope_counts
                                    .get(&agent.skills_dir)?
                                    .descriptions
                                    .get(&row.name)
                                    .map(|(name, _)| name.as_str())
                            })
                    })
                    .unwrap_or(&row.name);
                OrganizationItem {
                    record,
                    score: -(index as f32),
                    name,
                    key: &row.key,
                }
            })
            .collect();
        let searching = self.free_text_search();
        let grouped = self
            .organization
            .grouping
            .effective(searching, ctx.settings.tags_enabled)
            != GroupMode::None;
        // Flat projections never consume totals; an unfiltered projection
        // already contains every scope row. Only filters need a second set.
        let totals = (grouped && !self.search_panel.input.value().trim().is_empty())
            .then(|| self.scope_rows(ctx, false));
        let organized = Organized::build(
            &items,
            totals.as_deref().unwrap_or(rows).iter().map(managed),
            &ctx.snap.repositories,
            self.organization.grouping,
            self.organization.sorting,
            self.organization.group_order,
            searching,
            ctx.settings.tags_enabled,
        );
        self.caps = rows
            .iter()
            .map(|row| {
                let mut caps = Caps::of(row.state);
                caps.adopt &= ctx
                    .snap
                    .agent(&self.scope)
                    .is_some_and(|report| report.documents.contains_key(&row.name));
                caps
            })
            .collect();
        // Do not discard current hit rectangles on a no-op draw/input event.
        // Folding already invalidates geometry explicitly before arriving here.
        if organized == self.organized && ids == self.row_ids && !self.entries.entries.is_empty() {
            return;
        }
        self.organized = organized;
        self.row_ids = ids;
        self.entries.rebuild(&self.organized, &self.collapsed);
        self.restore_anchor(anchor, old_index);
    }

    fn restore_anchor(&mut self, anchor: Option<SelectionAnchor>, old_index: Option<usize>) {
        let header = |id: &GroupId| {
            self.entries.entries.iter().position(|entry| {
            matches!(entry, GroupedEntry::Header { group } if self.organized.groups[*group].id == *id)
        })
        };
        let selection = anchor.and_then(|anchor| match anchor {
            SelectionAnchor::Skill { id, group } => {
                let hit = self.row_ids.iter().position(|candidate| *candidate == id)?;
                // Prefer this occurrence's heading when it was folded, even if
                // another preset still shows an occurrence of the same row.
                if let Some(group) = &group
                    && self.collapsed.contains(group)
                    && let Some(index) = header(group)
                {
                    return Some(index);
                }
                self.entries
                    .find_skill(hit, group.as_ref())
                    .or_else(|| group.as_ref().and_then(header))
            }
            SelectionAnchor::Header(id) => header(&id),
        });
        self.entries.select(
            selection
                .or_else(|| {
                    old_index
                        .filter(|_| !self.entries.entries.is_empty())
                        .map(|index| index.min(self.entries.entries.len() - 1))
                })
                .or_else(|| self.entries.first_skill())
                .or((!self.entries.entries.is_empty()).then_some(0)),
        );
    }

    pub(super) fn selected_group_collapsed(&self) -> bool {
        matches!(self.entries.selected_entry(), Some(GroupedEntry::Header { group }) if self.collapsed.contains(&self.organized.groups[*group].id))
    }

    pub(super) fn set_selected_group_collapsed(&mut self, collapsed: bool, ctx: &Ctx) {
        let Some(GroupedEntry::Header { group }) = self.entries.selected_entry() else {
            return;
        };
        let id = self.organized.groups[*group].id.clone();
        if collapsed {
            self.collapsed.insert(id);
        } else {
            self.collapsed.remove(&id);
        }
        self.rebuild_folded(ctx);
    }

    pub(super) fn set_all_groups_collapsed(&mut self, collapsed: bool, ctx: &Ctx) {
        for group in &self.organized.groups {
            if collapsed {
                self.collapsed.insert(group.id.clone());
            } else {
                self.collapsed.remove(&group.id);
            }
        }
        self.rebuild_folded(ctx);
    }

    fn rebuild_folded(&mut self, ctx: &Ctx) {
        self.rebuild_current(ctx);
        let anchor = self.selection_anchor();
        let old_index = self.entries.selected();
        self.entries.rebuild(&self.organized, &self.collapsed);
        self.restore_anchor(anchor, old_index);
    }

    pub(super) fn control_enabled(&self, control: ViewControl) -> bool {
        match control {
            ViewControl::View => true,
            ViewControl::CollapseAll => self
                .organized
                .groups
                .iter()
                .any(|group| !self.collapsed.contains(&group.id)),
            ViewControl::ExpandAll => self
                .organized
                .groups
                .iter()
                .any(|group| self.collapsed.contains(&group.id)),
        }
    }

    pub(super) fn group_subtitle(&self, ctx: &Ctx) -> &'static str {
        match self
            .organization
            .grouping
            .effective(self.free_text_search(), ctx.settings.tags_enabled)
        {
            GroupMode::Preset => " · by preset",
            GroupMode::Tag => " · by tag",
            GroupMode::Repository => " · by repository",
            _ => "",
        }
    }

    pub(super) fn view_menu_rows(&self, ctx: &Ctx) -> Vec<view_menu::MenuRow> {
        view_menu::menu_rows(
            ctx.settings.layout_for(LayoutScope::Agents),
            self.organization.grouping,
            self.organization.sorting,
            self.organization.group_order,
            ctx.settings.tags_enabled,
            self.free_text_search(),
        )
    }

    pub(super) fn open_view_menu(&mut self, ctx: &Ctx) {
        self.preview.close();
        self.search_panel.completion.close();
        self.view_menu.open(
            self.view_menu.section(),
            ctx.settings.layout_for(LayoutScope::Agents),
            self.organization.grouping,
            self.organization.sorting,
            self.organization.group_order,
            ctx.settings.tags_enabled,
            self.free_text_search(),
        );
    }

    pub(super) fn handle_view_menu_event(
        &mut self,
        event: ViewMenuEvent,
        ctx: &Ctx,
    ) -> Vec<Action> {
        match event {
            ViewMenuEvent::Change(ViewChoice::Layout(layout)) => {
                return vec![Action::SetLayout {
                    scope: LayoutScope::Agents,
                    layout,
                }];
            }
            ViewMenuEvent::Change(ViewChoice::Group(grouping)) => {
                self.organization.grouping = grouping
            }
            ViewMenuEvent::Change(ViewChoice::Sort(sorting)) => self.organization.sorting = sorting,
            ViewMenuEvent::Change(ViewChoice::Order(order)) => {
                self.organization.group_order = order
            }
            ViewMenuEvent::Stay | ViewMenuEvent::Close => return vec![],
        }
        self.rebuild_current(ctx);
        vec![]
    }
}
