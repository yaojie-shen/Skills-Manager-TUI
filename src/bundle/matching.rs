//! Local ranking over name, description, Library tags and note. English words and overlapping Chinese
//! bigrams share a document-frequency weight. Explicit identifiers win.
use super::{Index, Member, in_branch};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct Hit<'a> {
    pub score: u64,
    #[serde(flatten)]
    pub member: &'a Member,
}

#[derive(Debug, Serialize)]
pub struct Matches<'a> {
    pub status: &'static str,
    pub hits: Vec<Hit<'a>>,
    pub unavailable: &'a BTreeMap<String, String>,
}

fn terms(text: &str) -> BTreeSet<String> {
    let mut terms = BTreeSet::new();
    let mut word = String::new();
    let mut last = None;
    for ch in text.to_lowercase().chars().chain([' ']) {
        let han = matches!(ch,'\u{3400}'..='\u{9fff}'|'\u{20000}'..='\u{2ffff}');
        if !han && ch.is_alphanumeric() {
            word.push(ch);
        } else if !word.is_empty() {
            if word.len() > 1
                && !matches!(
                    word.as_str(),
                    "an" | "and"
                        | "are"
                        | "for"
                        | "from"
                        | "in"
                        | "is"
                        | "it"
                        | "my"
                        | "of"
                        | "on"
                        | "or"
                        | "the"
                        | "to"
                        | "use"
                        | "when"
                        | "with"
                        | "please"
                        | "help"
                        | "me"
                        | "how"
                        | "can"
                        | "this"
                        | "that"
                )
            {
                terms.insert(std::mem::take(&mut word));
            }
            word.clear();
        }
        if han {
            if let Some(prev) = last {
                let pair = format!("{prev}{ch}");
                if !matches!(
                    pair.as_str(),
                    "帮我" | "请帮" | "使用" | "需要" | "一个" | "如何" | "可以" | "一下"
                ) {
                    terms.insert(pair);
                }
            }
            last = Some(ch);
        } else {
            last = None;
        }
    }
    terms
}

impl Index {
    pub fn find(&self, task: &str, branch: &str, limit: usize) -> Matches<'_> {
        let query = task.trim().to_lowercase();
        let candidates: Vec<_> = self
            .members
            .iter()
            .filter(|m| m.branches.iter().any(|b| in_branch(b, branch)))
            .collect();
        let mut hits = vec![];
        for m in &candidates {
            let name = m.name.to_lowercase();
            if name == query
                || query
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != ':')
                    .any(|word| word == name)
            {
                hits.push(Hit {
                    score: 10000,
                    member: m,
                });
            }
        }
        if hits.is_empty() {
            let query = terms(&query);
            let mut frequency = BTreeMap::<&String, u64>::new();
            let mut rows = vec![];
            for member in &candidates {
                let name = terms(&member.name);
                let description = terms(&member.description);
                let note = terms(&format!("{} {}", member.tags.join(" "), member.note));
                let mut weights = vec![];
                for term in &query {
                    // Tags and notes are written on purpose, so their words count like the name.
                    let weight = if name.contains(term) || note.contains(term) {
                        3
                    } else if description.contains(term) {
                        1
                    } else {
                        continue;
                    };
                    *frequency.entry(term).or_default() += 1;
                    weights.push((term, weight));
                }
                rows.push((member, weights));
            }
            for (member, weights) in rows {
                let score = weights
                    .into_iter()
                    .map(|(term, weight)| {
                        weight * (100 * candidates.len() as u64 / frequency[term])
                    })
                    .sum();
                if score > 0 {
                    hits.push(Hit { score, member });
                }
            }
        }
        hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.member.key.cmp(&b.member.key)));
        let status = match &hits[..] {
            [] => "no-match",
            [a, b, ..] if a.score == b.score => "ambiguous",
            _ => "match",
        };
        hits.truncate(limit);
        Matches {
            status,
            hits,
            unavailable: &self.unavailable,
        }
    }
}
