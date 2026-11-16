//! Pure organization model shared by skill panels.
//!
//! Caller-owned items remain the unique source set. Grouping only projects item
//! indices into display groups, so tag and preset membership may show one skill
//! more than once without changing result counts or bulk-action semantics.
//! Serializable preferences retain requested modes; effective fallbacks never
//! overwrite them. GroupId encodes membership identity, not labels or indices,
//! so collapsed preferences can outlive temporarily absent result groups.
//! Both group orders put named groups first, then no-membership buckets, then
//! agent-owned items.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use skills::reconcile::SkillRecord;
use skills::repository::{Repository, alias_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupMode {
    Auto,
    None,
    Repository,
    Tag,
    Preset,
}

impl GroupMode {
    pub(super) const ALL: [Self; 5] = [
        Self::Auto,
        Self::None,
        Self::Repository,
        Self::Tag,
        Self::Preset,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::None => "None",
            Self::Repository => "Repository",
            Self::Tag => "Tag",
            Self::Preset => "Preset",
        }
    }

    pub(crate) fn effective(self, searching: bool, tags_enabled: bool) -> Self {
        match self {
            Self::Auto if searching => Self::None,
            Self::Auto => Self::Repository,
            Self::Tag if !tags_enabled => Self::Repository,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SortMode {
    Auto,
    NameAsc,
    NameDesc,
    PathAsc,
    PathDesc,
    Relevance,
}

impl SortMode {
    pub(super) const ALL: [Self; 6] = [
        Self::Auto,
        Self::NameAsc,
        Self::NameDesc,
        Self::PathAsc,
        Self::PathDesc,
        Self::Relevance,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::NameAsc => "Name ↑",
            Self::NameDesc => "Name ↓",
            Self::PathAsc => "Path ↑",
            Self::PathDesc => "Path ↓",
            Self::Relevance => "Relevance",
        }
    }

    pub(crate) fn effective(self, searching: bool) -> Self {
        match self {
            Self::Auto if searching => Self::Relevance,
            Self::Auto | Self::Relevance if !searching => Self::NameAsc,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupOrder {
    Name,
    Count,
}

impl GroupOrder {
    pub(super) const ALL: [Self; 2] = [Self::Name, Self::Count];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Count => "Count ↓",
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub(crate) enum GroupId {
    Repository(String),
    Local,
    Tag(String),
    Untagged,
    Preset(String),
    NoPreset,
    AgentOwned,
}

/// Caller-provided sort keys and optional Library membership source.
/// Items without a record belong to the agent-owned group.
pub(crate) struct Item<'a> {
    pub record: Option<&'a SkillRecord>,
    pub score: f32,
    pub name: &'a str,
    pub key: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Group {
    pub id: GroupId,
    pub title: String,
    pub hits: Vec<usize>,
    pub total: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Organized {
    /// Used when grouping is disabled. Values index the caller's unique items.
    pub flat: Vec<usize>,
    pub groups: Vec<Group>,
}

impl Organized {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build<'a>(
        items: &[Item<'_>],
        totals_source: impl IntoIterator<Item = Option<&'a SkillRecord>>,
        repositories: &BTreeMap<String, Repository>,
        grouping: GroupMode,
        sorting: SortMode,
        group_order: GroupOrder,
        searching: bool,
        tags_enabled: bool,
    ) -> Self {
        let grouping = grouping.effective(searching, tags_enabled);
        let sorting = sorting.effective(searching);
        if grouping == GroupMode::None {
            let mut flat: Vec<_> = (0..items.len()).collect();
            sort_items(&mut flat, items, sorting);
            if sorting != SortMode::Relevance {
                flat.sort_by_key(|&index| items[index].record.is_none());
            }
            return Self {
                flat,
                groups: Vec::new(),
            };
        }

        let mut totals: BTreeMap<GroupId, usize> = BTreeMap::new();
        for record in totals_source {
            for (id, _) in memberships(record, repositories, grouping) {
                *totals.entry(id).or_default() += 1;
            }
        }

        let mut grouped: BTreeMap<GroupId, (String, Vec<usize>)> = BTreeMap::new();
        for (item_index, item) in items.iter().enumerate() {
            for (id, title) in memberships(item.record, repositories, grouping) {
                grouped
                    .entry(id)
                    .or_insert_with(|| (title, Vec::new()))
                    .1
                    .push(item_index);
            }
        }

        let mut groups: Vec<_> = grouped
            .into_iter()
            .map(|(id, (title, mut group_hits))| {
                sort_items(&mut group_hits, items, sorting);
                Group {
                    total: totals.get(&id).copied().unwrap_or(group_hits.len()),
                    id,
                    title,
                    hits: group_hits,
                }
            })
            .collect();
        let mut display_counts = BTreeMap::new();
        for group in &groups {
            *display_counts.entry(group.title.clone()).or_insert(0usize) += 1;
        }
        for group in &mut groups {
            if display_counts.get(&group.title).copied().unwrap_or(0) > 1 {
                group.title = match &group.id {
                    GroupId::Repository(alias) => format!("{} ({alias})", group.title),
                    GroupId::Tag(_) => format!("{} (tag)", group.title),
                    GroupId::Preset(_) => format!("{} (preset)", group.title),
                    _ => group.title.clone(),
                };
            }
        }
        let rank = |id: &GroupId| match id {
            GroupId::Untagged | GroupId::NoPreset => 1,
            GroupId::AgentOwned => 2,
            _ => 0,
        };
        groups.sort_by(|a, b| {
            rank(&a.id)
                .cmp(&rank(&b.id))
                .then_with(|| match group_order {
                    GroupOrder::Name => match (&a.id, &b.id) {
                        (GroupId::Local, GroupId::Local) => Ordering::Equal,
                        (GroupId::Local, _) => Ordering::Less,
                        (_, GroupId::Local) => Ordering::Greater,
                        _ => natural_cmp(&a.title, &b.title).then_with(|| a.id.cmp(&b.id)),
                    },
                    GroupOrder::Count => b
                        .hits
                        .len()
                        .cmp(&a.hits.len())
                        .then_with(|| natural_cmp(&a.title, &b.title))
                        .then_with(|| a.id.cmp(&b.id)),
                })
        });
        Self {
            flat: Vec::new(),
            groups,
        }
    }
}

fn memberships(
    record: Option<&SkillRecord>,
    repositories: &BTreeMap<String, Repository>,
    grouping: GroupMode,
) -> Vec<(GroupId, String)> {
    let Some(record) = record else {
        return vec![(GroupId::AgentOwned, "The agent's own".into())];
    };
    match grouping {
        GroupMode::Repository => match alias_of(&record.key) {
            Some(alias) => vec![(
                GroupId::Repository(alias.to_string()),
                repositories
                    .get(alias)
                    .map(Repository::display_name)
                    .or_else(|| record.source_display_name().map(str::to_owned))
                    .unwrap_or_else(|| alias.to_string()),
            )],
            None => vec![(GroupId::Local, "Local".into())],
        },
        GroupMode::Tag => {
            let names: BTreeSet<_> = record.tags.iter().cloned().collect();
            if names.is_empty() {
                vec![(GroupId::Untagged, "Untagged (no tags)".into())]
            } else {
                names
                    .into_iter()
                    .map(|name| (GroupId::Tag(name.clone()), name))
                    .collect()
            }
        }
        GroupMode::Preset => {
            let names: BTreeSet<_> = record.presets.iter().cloned().collect();
            if names.is_empty() {
                vec![(GroupId::NoPreset, "No preset (unassigned)".into())]
            } else {
                names
                    .into_iter()
                    .map(|name| (GroupId::Preset(name.clone()), name))
                    .collect()
            }
        }
        GroupMode::Auto | GroupMode::None => Vec::new(),
    }
}

fn sort_items(indices: &mut [usize], items: &[Item<'_>], sorting: SortMode) {
    indices.sort_by(|&a, &b| {
        let a = &items[a];
        let b = &items[b];
        let order = match sorting {
            SortMode::NameAsc => natural_cmp(a.name, b.name),
            SortMode::NameDesc => natural_cmp(b.name, a.name),
            SortMode::PathAsc => natural_cmp(a.key, b.key),
            SortMode::PathDesc => natural_cmp(b.key, a.key),
            SortMode::Relevance => b.score.total_cmp(&a.score),
            SortMode::Auto => Ordering::Equal,
        };
        order.then_with(|| a.key.cmp(b.key))
    });
}

/// Case-insensitive natural ordering. Digit runs compare by magnitude using
/// their normalized lengths, so arbitrarily long values never need parsing.
pub(super) fn natural_cmp(left: &str, right: &str) -> Ordering {
    let left = left.to_lowercase();
    let right = right.to_lowercase();
    let (mut li, mut ri) = (0, 0);
    let (lb, rb) = (left.as_bytes(), right.as_bytes());
    while li < lb.len() && ri < rb.len() {
        if lb[li].is_ascii_digit() && rb[ri].is_ascii_digit() {
            let (ls, rs) = (li, ri);
            while li < lb.len() && lb[li].is_ascii_digit() {
                li += 1;
            }
            while ri < rb.len() && rb[ri].is_ascii_digit() {
                ri += 1;
            }
            let ln = &left[ls..li];
            let rn = &right[rs..ri];
            let ltrim = ln.trim_start_matches('0');
            let rtrim = rn.trim_start_matches('0');
            let lnum = if ltrim.is_empty() { "0" } else { ltrim };
            let rnum = if rtrim.is_empty() { "0" } else { rtrim };
            let order = lnum
                .len()
                .cmp(&rnum.len())
                .then_with(|| lnum.cmp(rnum))
                .then_with(|| ln.len().cmp(&rn.len()));
            if order != Ordering::Equal {
                return order;
            }
            continue;
        }
        let lc = left[li..].chars().next().expect("byte is in bounds");
        let rc = right[ri..].chars().next().expect("byte is in bounds");
        let order = lc.cmp(&rc);
        if order != Ordering::Equal {
            return order;
        }
        li += lc.len_utf8();
        ri += rc.len_utf8();
    }
    lb.len().cmp(&rb.len()).then_with(|| left.cmp(&right))
}

#[cfg(test)]
mod tests {
    use super::natural_cmp;
    use std::cmp::Ordering;

    #[test]
    fn natural_order_handles_case_and_unbounded_numeric_runs() {
        assert_eq!(natural_cmp("Skill 2", "skill 10"), Ordering::Less);
        assert_eq!(natural_cmp("x0002", "x2"), Ordering::Greater);
        assert_eq!(
            natural_cmp(
                "x999999999999999999999999999999999999",
                "x1000000000000000000000000000000000000"
            ),
            Ordering::Less
        );
    }
}
