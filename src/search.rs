//! Full-text search modelled on Obsidian's Omnisearch (MiniSearch under the
//! hood): tokenized inverted index, BM25F ranking with per-field weights,
//! prefix and typo-tolerant term expansion, CJK-aware tokenization, and
//! highlighted excerpts. The index is tiny (one document per skill) and is
//! refreshed after every scan, retaining the index when searchable text is unchanged.
//!
//! Query syntax: free words plus `tag:x`, `agent:y`, `status:z`, `source:w`
//! `preset:x` and `untagged` filters.

use crate::config::{FieldWeights, SearchConfig};
use crate::dict::Dictionaries;
use crate::reconcile::{DeployState, SkillRecord};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

/// Query token boundaries, including quoted source names such as `repo:"My Skills"`.
/// Completion uses the same boundaries so accepting a name replaces the whole filter.
pub fn query_token_ranges(input: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((start, first)) = chars.next() {
        if first.is_whitespace() {
            continue;
        }
        let quoted_source = ["repo:\"", "tag:\"", "preset:\""]
            .iter()
            .any(|prefix| input[start..].starts_with(prefix));
        let mut quoted = false;
        let mut escaped = false;
        let mut end = start + first.len_utf8();
        while let Some(&(index, ch)) = chars.peek() {
            if ch.is_whitespace() && !quoted {
                break;
            }
            chars.next();
            end = index + ch.len_utf8();
            if quoted_source {
                if escaped {
                    escaped = false;
                } else if quoted && ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quoted = !quoted;
                }
            }
        }
        ranges.push(start..end);
    }
    ranges
}

pub fn source_query_value(value: &str) -> String {
    if value.starts_with('"') {
        serde_json::from_str(value).unwrap_or_else(|_| value.trim_matches('"').into())
    } else {
        value.into()
    }
}

pub fn source_query_token(name: &str) -> String {
    if name
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\\')
    {
        format!(
            "repo:{}",
            serde_json::to_string(name).expect("string serializes")
        )
    } else {
        format!("repo:{name}")
    }
}

// ---- query ------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Query {
    pub text: String,
    pub tags: Vec<String>,
    pub presets: Vec<String>,
    pub agents: Vec<String>,
    pub statuses: Vec<String>,
    pub sources: Vec<String>,
    pub repositories: Vec<String>,
    pub untagged: bool,
}

impl Query {
    /// Parse `tag:foo agent:codex status:modified free text` into a query.
    pub fn parse(input: &str) -> Self {
        let mut q = Query::default();
        let mut free = Vec::new();
        for range in query_token_ranges(input) {
            let tok = &input[range];
            if let Some(v) = tok.strip_prefix("tag:") {
                if v.is_empty() {
                    q.untagged = true;
                } else {
                    q.tags.push(source_query_value(v).to_lowercase());
                }
            } else if let Some(v) = tok.strip_prefix("preset:") {
                if !v.is_empty() {
                    q.presets.push(source_query_value(v).to_lowercase());
                }
            } else if let Some(v) = tok.strip_prefix("agent:") {
                if !v.is_empty() {
                    q.agents.push(v.to_string());
                }
            } else if let Some(v) = tok.strip_prefix("status:") {
                if !v.is_empty() {
                    q.statuses.push(v.trim_end_matches('?').to_lowercase());
                }
            } else if let Some(v) = tok.strip_prefix("source:") {
                if !v.is_empty() {
                    q.sources.push(v.to_lowercase());
                }
            } else if let Some(v) = tok.strip_prefix("repo:") {
                let v = source_query_value(v);
                if !v.is_empty() {
                    q.repositories.push(v);
                }
            } else if tok == "untagged" {
                q.untagged = true;
            } else {
                free.push(tok);
            }
        }
        q.text = free.join(" ");
        q
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.tags.is_empty()
            && self.presets.is_empty()
            && self.agents.is_empty()
            && self.statuses.is_empty()
            && self.sources.is_empty()
            && self.repositories.is_empty()
            && !self.untagged
    }

    fn filter(&self, r: &SkillRecord) -> bool {
        if self.untagged && !r.tags.is_empty() {
            return false;
        }
        for t in &self.tags {
            if !r.tags.iter().any(|x| x.to_lowercase() == *t) {
                return false;
            }
        }
        for a in &self.agents {
            match r.deploy.get(a) {
                Some(DeployState::Deployed) => {}
                _ => return false,
            }
        }
        for preset in &self.presets {
            if !r.presets.iter().any(|name| name.to_lowercase() == *preset) {
                return false;
            }
        }
        if !self.statuses.is_empty() {
            let label = r.status.label().trim_end_matches('?');
            if !self.statuses.iter().any(|s| s == label) {
                return false;
            }
        }
        if !self.repositories.is_empty()
            && !self.repositories.iter().any(|a| {
                crate::repository::alias_of(&r.key) == Some(a.as_str())
                    || r.source_display_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(a))
                    || r.source
                        .as_ref()
                        .and_then(crate::meta::Source::url)
                        .is_some_and(|url| {
                            url.eq_ignore_ascii_case(a)
                                || crate::repository::source_name(url)
                                    .is_some_and(|name| name.eq_ignore_ascii_case(a))
                        })
            })
        {
            return false;
        }
        if !self.sources.is_empty() {
            let kind = r.source_kind();
            if !self.sources.iter().any(|s| s == kind) {
                return false;
            }
        }
        true
    }
}

// ---- tokenizer ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub term: String,
    /// Byte range in the source text.
    pub start: usize,
    pub end: usize,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
        | 0xAC00..=0xD7AF | 0x20000..=0x2FA1F)
}

/// Lowercased word tokens. Latin/digit runs become one token; every CJK
/// character becomes a token and every pair of adjacent CJK characters a
/// bigram token, which gives usable recall on Chinese without a dictionary.
pub fn tokenize(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut word_start: Option<usize> = None;
    let mut prev_cjk: Option<(char, usize)> = None;
    let flush = |out: &mut Vec<Token>, text: &str, start: usize, end: usize| {
        if end > start {
            out.push(Token {
                term: text[start..end].to_lowercase(),
                start,
                end,
            });
        }
    };
    for (i, c) in text.char_indices() {
        let clen = c.len_utf8();
        if is_cjk(c) {
            if let Some(s) = word_start.take() {
                flush(&mut out, text, s, i);
            }
            out.push(Token {
                term: c.to_lowercase().collect(),
                start: i,
                end: i + clen,
            });
            if let Some((p, ps)) = prev_cjk {
                let mut bigram = String::new();
                bigram.extend(p.to_lowercase());
                bigram.extend(c.to_lowercase());
                out.push(Token {
                    term: bigram,
                    start: ps,
                    end: i + clen,
                });
            }
            prev_cjk = Some((c, i));
        } else if c.is_alphanumeric() {
            prev_cjk = None;
            if word_start.is_none() {
                word_start = Some(i);
            }
        } else {
            prev_cjk = None;
            if let Some(s) = word_start.take() {
                flush(&mut out, text, s, i);
            }
        }
    }
    if let Some(s) = word_start {
        flush(&mut out, text, s, text.len());
    }
    out
}

// ---- index --------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Field {
    Name,
    Tag,
    Description,
    Note,
    Heading,
    Body,
}

impl Field {
    const ALL: [Field; 6] = [
        Field::Name,
        Field::Tag,
        Field::Description,
        Field::Note,
        Field::Heading,
        Field::Body,
    ];
    fn idx(self) -> usize {
        self as usize
    }
    pub fn label(self) -> &'static str {
        match self {
            Field::Name => "name",
            Field::Tag => "tag",
            Field::Description => "description",
            Field::Note => "note",
            Field::Heading => "heading",
            Field::Body => "body",
        }
    }
}

/// Shortest word that typo correction applies to, on both the query and the
/// candidate side. Below this, an edit of one is a different word.
const MIN_FUZZY_CHARS: usize = 3;

const K1: f32 = 1.2;
const B: f32 = 0.75;
const MAX_INDEX_WORKERS: usize = 8;
const MIN_PARALLEL_INDEX_BYTES: usize = 256 * 1024;
const MIN_PARALLEL_INDEX_DOCUMENTS: usize = 8;

/// Term frequency of one term inside one document, per field.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Posting {
    doc: usize,
    tf: [u16; 6],
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Doc {
    /// Tokens per field (for length normalization).
    len: [u32; 6],
    names: Vec<String>,
    name_terms: Vec<String>,
}

/// Inverted index over a set of skill records.
#[derive(Debug, Default, Clone)]
pub struct Index {
    docs: Vec<Doc>,
    postings: HashMap<String, Vec<Posting>>,
    avg_len: [f32; 6],
    /// Sorted vocabulary for prefix / fuzzy expansion.
    vocab: Vec<String>,
    weights: [f32; 6],
}

struct IndexDocument<'a> {
    names: Vec<&'a str>,
    fields: Vec<(Field, &'a str)>,
}

impl IndexDocument<'_> {
    fn indexed_bytes(&self) -> usize {
        self.names
            .iter()
            .map(|value| value.len())
            .chain(self.fields.iter().map(|(_, value)| value.len()))
            .sum()
    }
}

struct IndexShard {
    start: usize,
    docs: Vec<Doc>,
    postings: HashMap<String, Vec<Posting>>,
    totals: [u64; 6],
}

/// Contiguous ranges keep every shard's postings in document order. Weighting
/// by indexed bytes avoids assigning one worker most of the long documents.
fn index_shard_ranges(
    records: &[IndexDocument<'_>],
    workers: usize,
    indexed_bytes: usize,
) -> Vec<Range<usize>> {
    let workers = workers.max(1).min(records.len());
    let mut ranges = Vec::with_capacity(workers);
    let mut start = 0;
    let mut remaining_bytes = indexed_bytes;
    let mut remaining_workers = workers;
    while remaining_workers > 1 {
        let target = remaining_bytes.div_ceil(remaining_workers);
        let max_end = records.len() - (remaining_workers - 1);
        let mut end = start;
        let mut bytes = 0usize;
        while end < max_end {
            if end > start && bytes >= target {
                break;
            }
            bytes = bytes.saturating_add(records[end].indexed_bytes());
            end += 1;
        }
        ranges.push(start..end);
        remaining_bytes = remaining_bytes.saturating_sub(bytes);
        remaining_workers -= 1;
        start = end;
    }
    ranges.push(start..records.len());
    ranges
}

fn index_worker_count(record_count: usize, indexed_bytes: usize, worker_limit: usize) -> usize {
    if record_count < MIN_PARALLEL_INDEX_DOCUMENTS
        || indexed_bytes < MIN_PARALLEL_INDEX_BYTES
        || worker_limit <= 1
    {
        1
    } else {
        worker_limit.max(1).min(record_count)
    }
}

/// Build one contiguous piece of the final index. Only the current document's
/// term-frequency map is transient; the shard immediately folds it into its
/// postings, bounding those transient maps by the worker count rather than the
/// number of documents. The completed index still scales with the corpus.
fn build_index_shard(records: &[IndexDocument<'_>], range: Range<usize>) -> IndexShard {
    let mut shard = IndexShard {
        start: range.start,
        docs: Vec::with_capacity(range.len()),
        postings: HashMap::new(),
        totals: [0; 6],
    };
    for (offset, r) in records[range].iter().enumerate() {
        let doc_id = shard.start + offset;
        let mut doc = Doc::default();
        doc.names = r.names.iter().map(|name| name.to_lowercase()).collect();
        doc.name_terms = doc
            .names
            .iter()
            .flat_map(|name| tokenize(name).into_iter().map(|token| token.term))
            .collect();
        let mut tf: HashMap<String, [u16; 6]> = HashMap::new();
        let mut add = |field: Field, text: &str, doc: &mut Doc| {
            for token in tokenize(text) {
                doc.len[field.idx()] += 1;
                let counts = tf.entry(token.term).or_default();
                counts[field.idx()] = counts[field.idx()].saturating_add(1);
            }
        };
        for (field, text) in &r.fields {
            add(*field, text, &mut doc);
        }
        for field in Field::ALL {
            shard.totals[field.idx()] += doc.len[field.idx()] as u64;
        }
        for (term, counts) in tf {
            shard.postings.entry(term).or_default().push(Posting {
                doc: doc_id,
                tf: counts,
            });
        }
        shard.docs.push(doc);
    }
    shard
}

/// Plain text data for navigation lists. No skill identity or query syntax is implied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextDocument {
    pub name: String,
    pub description: String,
    pub body: String,
}

#[derive(Default)]
pub struct TextSearcher {
    documents: Vec<TextDocument>,
    index: Index,
    weights: Option<FieldWeights>,
}

impl TextSearcher {
    pub fn search(
        &mut self,
        documents: &[TextDocument],
        query: &str,
        cfg: &SearchConfig,
        dict: &Dictionaries,
    ) -> Vec<usize> {
        if self.documents != documents || self.weights.as_ref() != Some(&cfg.weights) {
            let entries: Vec<_> = documents
                .iter()
                .map(|d| IndexDocument {
                    names: vec![d.name.as_str()],
                    fields: vec![
                        (Field::Name, d.name.as_str()),
                        (Field::Description, d.description.as_str()),
                        (Field::Body, d.body.as_str()),
                    ],
                })
                .collect();
            self.index = Index::build_documents(&entries, &cfg.weights);
            self.documents = documents.to_vec();
            self.weights = Some(cfg.weights.clone());
        }
        if query.trim().is_empty() {
            return (0..documents.len()).collect();
        }
        let hits = self.index.query(query, cfg, dict);
        let mut order: Vec<_> = hits.into_iter().map(|h| h.doc).collect();
        // Preserve navigation-list abbreviations (e.g. bndl -> bundle) after
        // the stronger indexed matches, without interpreting field syntax.
        if cfg.fuzzy {
            for (i, document) in documents.iter().enumerate() {
                let text = format!(
                    "{} {} {}",
                    document.name, document.description, document.body
                )
                .to_lowercase();
                if !order.contains(&i)
                    && query.to_lowercase().split_whitespace().all(|word| {
                        let mut chars = text.chars();
                        word.chars()
                            .all(|c| chars.by_ref().any(|candidate| candidate == c))
                    })
                {
                    order.push(i);
                }
            }
        }
        order
    }
}

impl Index {
    pub fn build(records: &[SkillRecord], w: &FieldWeights) -> Self {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(MAX_INDEX_WORKERS);
        Self::build_with_worker_limit(records, w, workers)
    }

    fn build_with_worker_limit(
        records: &[SkillRecord],
        w: &FieldWeights,
        worker_limit: usize,
    ) -> Self {
        let documents: Vec<_> = records
            .iter()
            .map(|r| {
                let mut names = vec![r.key.rsplit('/').next().unwrap_or(&r.key)];
                let mut fields = Vec::new();
                if let Some(name) = &r.name {
                    names.push(name.as_str());
                    fields.push((Field::Name, name.as_str()));
                    if name != &r.key {
                        fields.push((Field::Body, r.key.as_str()));
                    }
                } else {
                    fields.push((Field::Name, r.key.as_str()));
                }
                fields.extend(r.tags.iter().map(|t| (Field::Tag, t.as_str())));
                if let Some(d) = &r.description {
                    fields.push((Field::Description, d.as_str()));
                }
                if let Some(n) = &r.note {
                    fields.push((Field::Note, n.as_str()));
                }
                if let Some(b) = &r.body {
                    for line in b.lines() {
                        if let Some(h) = line.trim_start().strip_prefix('#') {
                            fields.push((Field::Heading, h.trim_start_matches('#')));
                        }
                    }
                    fields.push((Field::Body, b.as_str()));
                }
                IndexDocument { names, fields }
            })
            .collect();
        Self::build_documents_with_worker_limit(&documents, w, worker_limit)
    }

    fn build_documents(records: &[IndexDocument<'_>], w: &FieldWeights) -> Self {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(MAX_INDEX_WORKERS);
        Self::build_documents_with_worker_limit(records, w, workers)
    }

    fn build_documents_with_worker_limit(
        records: &[IndexDocument<'_>],
        w: &FieldWeights,
        worker_limit: usize,
    ) -> Self {
        let weights = [w.name, w.tag, w.description, w.note, w.heading, w.body];
        let indexed_bytes: usize = records.iter().map(IndexDocument::indexed_bytes).sum();
        let workers = index_worker_count(records.len(), indexed_bytes, worker_limit);
        let shards = if workers > 1 {
            let ranges = index_shard_ranges(records, workers, indexed_bytes);
            std::thread::scope(|scope| {
                ranges
                    .into_iter()
                    .map(|range| scope.spawn(move || build_index_shard(records, range)))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|worker| worker.join().expect("search index worker panicked"))
                    .collect()
            })
        } else {
            vec![build_index_shard(records, 0..records.len())]
        };

        let mut shards = shards.into_iter();
        let first = shards.next().expect("at least one search index shard");
        debug_assert_eq!(first.start, 0);
        let mut docs = first.docs;
        docs.reserve(records.len().saturating_sub(docs.len()));
        let mut postings = first.postings;
        let mut totals = first.totals;
        for mut shard in shards {
            debug_assert_eq!(shard.start, docs.len());
            docs.append(&mut shard.docs);
            for f in Field::ALL {
                totals[f.idx()] += shard.totals[f.idx()];
            }
            for (term, mut values) in shard.postings {
                match postings.entry(term) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().append(&mut values);
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(values);
                    }
                }
            }
        }
        let n = records.len().max(1) as f32;
        let mut avg_len = [0f32; 6];
        for f in Field::ALL {
            avg_len[f.idx()] = (totals[f.idx()] as f32 / n).max(1.0);
        }
        let mut vocab: Vec<String> = postings.keys().cloned().collect();
        vocab.sort();
        Self {
            docs,
            postings,
            avg_len,
            vocab,
            weights,
        }
    }

    /// Tokenize only changed/new documents. Preserve postings for unchanged
    /// keys, remapping document numbers after additions, removals or reordering.
    /// Corpus lengths and vocabulary are recomputed so ranking matches a fresh
    /// build, including after deletions. No old term can survive a changed doc.
    fn update(
        &mut self,
        records: &[SkillRecord],
        previous: &[IndexedText],
        weights: &FieldWeights,
    ) {
        if previous.is_empty() {
            *self = Self::build(records, weights);
            return;
        }
        let old: HashMap<_, _> = previous
            .iter()
            .enumerate()
            .map(|(i, text)| (text.key.as_str(), i))
            .collect();
        let mut remap = vec![None; previous.len()];
        let mut changed = Vec::new();
        let mut changed_positions = Vec::new();
        let mut docs = vec![Doc::default(); records.len()];
        for (new, record) in records.iter().enumerate() {
            if let Some(&old) = old.get(record.key.as_str())
                && previous[old].matches(record)
            {
                remap[old] = Some(new);
                docs[new] = self.docs[old].clone();
            } else {
                changed_positions.push(new);
                changed.push(record.clone());
            }
        }
        let updated = Self::build(&changed, weights);
        for (i, doc) in updated.docs.into_iter().enumerate() {
            docs[changed_positions[i]] = doc;
        }
        self.postings.retain(|_, postings| {
            postings.retain_mut(|posting| {
                if let Some(new) = remap[posting.doc] {
                    posting.doc = new;
                    true
                } else {
                    false
                }
            });
            !postings.is_empty()
        });
        for (term, postings) in updated.postings {
            self.postings
                .entry(term)
                .or_default()
                .extend(postings.into_iter().map(|mut posting| {
                    posting.doc = changed_positions[posting.doc];
                    posting
                }));
        }
        for postings in self.postings.values_mut() {
            postings.sort_by_key(|p| p.doc);
        }
        let mut totals = [0u64; 6];
        for doc in &docs {
            for (total, len) in totals.iter_mut().zip(doc.len) {
                *total += len as u64;
            }
        }
        for (average, total) in self.avg_len.iter_mut().zip(totals) {
            *average = (total as f32 / records.len().max(1) as f32).max(1.0);
        }
        self.docs = docs;
        self.vocab = self.postings.keys().cloned().collect();
        self.vocab.sort();
        self.weights = updated.weights;
    }

    fn idf(&self, term: &str) -> f32 {
        let n = self.docs.len() as f32;
        let df = self.postings.get(term).map(|p| p.len()).unwrap_or(0) as f32;
        ((n - df + 0.5) / (df + 0.5) + 1.0).ln()
    }

    /// Expand one Latin query word into `(index term, weight)` pairs: exact,
    /// prefix, and typo-tolerant matches.
    fn expand(&self, q: &str, cfg: &SearchConfig) -> Vec<(String, f32)> {
        let mut out: BTreeMap<String, f32> = BTreeMap::new();
        if self.postings.contains_key(q) {
            out.insert(q.to_string(), 1.0);
        }
        let qchars = q.chars().count();
        // A single character expands too, only more cheaply: `number 0` has to
        // reach `number 01`, and letting the last word fail would fail the
        // whole query, since every unit must match. The vocabulary of a skills
        // root is small enough that the wide fan-out costs nothing.
        if cfg.prefix && qchars >= 1 {
            let start = self.vocab.partition_point(|v| v.as_str() < q);
            for v in self.vocab[start..].iter().take_while(|v| v.starts_with(q)) {
                if v != q {
                    let extra = v.chars().count() - qchars;
                    let base = if qchars == 1 { 0.6 } else { 0.85 };
                    let w = (base - 0.05 * extra as f32).max(0.4);
                    out.entry(v.clone()).or_insert(w);
                }
            }
        }
        // Elasticsearch's AUTO fuzziness, which starts correcting at three
        // characters: `vis` should still reach `viz`.
        let max_dist = if !cfg.fuzzy || q.chars().any(is_cjk) {
            0
        } else if qchars >= 8 {
            2
        } else if qchars >= MIN_FUZZY_CHARS {
            1
        } else {
            0
        };
        if max_dist > 0 {
            for v in &self.vocab {
                if out.contains_key(v) {
                    continue;
                }
                let vc = v.chars().count();
                if vc.abs_diff(qchars) > max_dist || v.chars().any(is_cjk) {
                    continue;
                }
                // A candidate shorter than the floor is a different word, not a
                // typo of one: `git` must not correct to `it`, nor `tos` to `to`.
                if vc < MIN_FUZZY_CHARS {
                    continue;
                }
                let d = damerau_levenshtein(q, v, max_dist);
                if d <= max_dist {
                    out.insert(v.clone(), if d == 1 { 0.35 } else { 0.2 });
                }
            }
        }
        out.into_iter().collect()
    }

    /// BM25F contribution of one index term for every document containing it.
    fn term_scores(&self, term: &str) -> HashMap<usize, (f32, Vec<Field>)> {
        let mut out = HashMap::new();
        let Some(postings) = self.postings.get(term) else {
            return out;
        };
        let idf = self.idf(term);
        for p in postings {
            let doc = &self.docs[p.doc];
            let mut tf = 0f32;
            let mut fields = Vec::new();
            for f in Field::ALL {
                let c = p.tf[f.idx()];
                if c > 0 {
                    let norm = 1.0 - B + B * doc.len[f.idx()] as f32 / self.avg_len[f.idx()];
                    tf += self.weights[f.idx()] * c as f32 / norm;
                    fields.push(f);
                }
            }
            out.insert(p.doc, (idf * tf * (K1 + 1.0) / (tf + K1), fields));
        }
        out
    }

    /// Turn the query into units. Each unit must match; a unit matches a
    /// document through any of its alternatives, each an AND of index terms.
    fn units(&self, text: &str, cfg: &SearchConfig, dict: &Dictionaries) -> Vec<Unit> {
        let mut units = Vec::new();
        for seg in segments(text) {
            let mut alts = Vec::new();
            match &seg {
                Seg::Word(w) => {
                    for (term, weight) in self.expand(w, cfg) {
                        alts.push(Alternative {
                            terms: vec![term],
                            weight,
                        });
                    }
                    if cfg.dictionary {
                        for (zh, weight) in dict.en_to_zh(w) {
                            let terms = phrase_terms(zh);
                            if !terms.is_empty()
                                && terms.iter().all(|t| self.postings.contains_key(t))
                            {
                                alts.push(Alternative { terms, weight });
                            }
                        }
                    }
                }
                Seg::Cjk(run) => {
                    let own = phrase_terms(run);
                    if own.iter().all(|t| self.postings.contains_key(t)) {
                        alts.push(Alternative {
                            terms: own,
                            weight: 1.0,
                        });
                    }
                    if cfg.dictionary {
                        let run_len = run.chars().count() as f32;
                        for (sub, en, weight) in dict.zh_terms_in(run) {
                            let rest: String = run.replacen(&sub, " ", 1);
                            let cover = sub.chars().count() as f32 / run_len;
                            let mut terms = phrase_terms(en);
                            terms.extend(phrase_terms(&rest));
                            if !terms.is_empty()
                                && terms.iter().all(|t| self.postings.contains_key(t))
                            {
                                alts.push(Alternative {
                                    terms,
                                    weight: weight * cover.max(0.5),
                                });
                            }
                        }
                    }
                }
            }
            units.push(Unit { alts });
        }
        units
    }

    /// Search the index. Every query unit must match somewhere; BM25F over
    /// the weighted fields decides the order.
    pub fn query(&self, text: &str, cfg: &SearchConfig, dict: &Dictionaries) -> Vec<RawHit> {
        let units = self.units(text, cfg, dict);
        if units.is_empty() {
            return Vec::new();
        }
        let mut cache: HashMap<String, HashMap<usize, (f32, Vec<Field>)>> = HashMap::new();
        let mut scores: HashMap<usize, RawHit> = HashMap::new();
        for unit in &units {
            // Best alternative per document for this unit.
            let mut best: HashMap<usize, (f32, Vec<Field>, Vec<String>)> = HashMap::new();
            for alt in &unit.alts {
                let mut acc: Option<HashMap<usize, (f32, Vec<Field>)>> = None;
                for term in &alt.terms {
                    let ts = cache
                        .entry(term.clone())
                        .or_insert_with(|| self.term_scores(term));
                    acc = Some(match acc {
                        None => ts.clone(),
                        Some(prev) => prev
                            .into_iter()
                            .filter_map(|(doc, (s, mut f))| {
                                ts.get(&doc).map(|(s2, f2)| {
                                    for x in f2 {
                                        if !f.contains(x) {
                                            f.push(*x);
                                        }
                                    }
                                    (doc, (s + s2, f))
                                })
                            })
                            .collect(),
                    });
                }
                for (doc, (s, fields)) in acc.unwrap_or_default() {
                    let s = s * alt.weight;
                    let e = best.entry(doc).or_insert((0.0, Vec::new(), Vec::new()));
                    if e.2.is_empty() || s > e.0 {
                        e.0 = s;
                        e.1 = fields;
                        e.2 = alt.terms.clone();
                    }
                }
            }
            for (doc, (s, fields, terms)) in best {
                let h = scores.entry(doc).or_insert_with(|| RawHit {
                    doc,
                    score: 0.0,
                    matched_words: 0,
                    fields: Vec::new(),
                    terms: Vec::new(),
                });
                h.score += s;
                h.matched_words += 1;
                for f in fields {
                    if !h.fields.contains(&f) {
                        h.fields.push(f);
                    }
                }
                for t in terms {
                    if !h.terms.contains(&t) {
                        h.terms.push(t);
                    }
                }
            }
        }
        let total = units.len();
        let mut hits: Vec<RawHit> = scores
            .into_values()
            .filter(|h| h.matched_words == total)
            .collect();
        // Literal name matches must not lose to rare typo expansions or long
        // bodies. BM25F still ranks results within each relevance tier.
        let literal = phrase_terms(text);
        let normalized = text.trim().to_lowercase();
        let relevance = |hit: &RawHit| {
            let doc = &self.docs[hit.doc];
            let name_count = literal
                .iter()
                .filter(|term| doc.name_terms.contains(term))
                .count();
            let literal_count = literal
                .iter()
                .filter(|term| {
                    self.postings
                        .get(*term)
                        .is_some_and(|ps| ps.binary_search_by_key(&hit.doc, |p| p.doc).is_ok())
                })
                .count();
            (
                doc.names.contains(&normalized),
                name_count == literal.len(),
                literal_count == literal.len(),
                name_count,
                literal_count,
            )
        };
        let relevance: HashMap<_, _> = hits.iter().map(|hit| (hit.doc, relevance(hit))).collect();
        hits.sort_by(|a, b| {
            relevance[&b.doc].cmp(&relevance[&a.doc]).then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.doc.cmp(&b.doc))
            })
        });
        for h in hits.iter_mut() {
            h.fields.sort();
        }
        hits
    }
}

/// One query word or CJK run.
enum Seg {
    Word(String),
    Cjk(String),
}

/// Split a query into lowercase Latin words and runs of CJK characters.
fn segments(text: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut run = String::new();
    for c in text.chars() {
        if is_cjk(c) {
            if !word.is_empty() {
                out.push(Seg::Word(std::mem::take(&mut word).to_lowercase()));
            }
            run.push(c);
        } else {
            if !run.is_empty() {
                out.push(Seg::Cjk(std::mem::take(&mut run)));
            }
            if c.is_alphanumeric() {
                word.push(c);
            } else if !word.is_empty() {
                out.push(Seg::Word(std::mem::take(&mut word).to_lowercase()));
            }
        }
    }
    if !word.is_empty() {
        out.push(Seg::Word(word.to_lowercase()));
    }
    if !run.is_empty() {
        out.push(Seg::Cjk(run));
    }
    out
}

/// Index terms a phrase must contribute: Latin words, and for each CJK run its
/// bigrams (or the single character when the run has only one).
fn phrase_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in segments(text) {
        match seg {
            Seg::Word(w) => out.push(w),
            Seg::Cjk(run) => {
                let chars: Vec<char> = run.chars().collect();
                if chars.len() == 1 {
                    out.push(run.to_lowercase());
                } else {
                    for pair in chars.windows(2) {
                        out.push(pair.iter().collect::<String>().to_lowercase());
                    }
                }
            }
        }
    }
    out.dedup();
    out
}

struct Alternative {
    terms: Vec<String>,
    weight: f32,
}

struct Unit {
    alts: Vec<Alternative>,
}

#[derive(Debug, Clone)]
pub struct RawHit {
    pub doc: usize,
    pub score: f32,
    pub matched_words: usize,
    pub fields: Vec<Field>,
    /// Index terms that matched (after expansion), used for highlighting.
    pub terms: Vec<String>,
}

/// Restricted Damerau-Levenshtein distance with early exit above `max`.
fn damerau_levenshtein(a: &str, b: &str, max: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > max {
        return max + 1;
    }
    let mut prev2: Vec<usize> = Vec::new();
    let mut prev: Vec<usize> = (0..=m).collect();
    for i in 1..=n {
        let mut cur = vec![i; m + 1];
        let mut row_min = usize::MAX;
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return max + 1;
        }
        prev2 = std::mem::replace(&mut prev, cur);
    }
    prev[m]
}

// ---- public search API ----------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    /// Stable identity for retaining a selection when a new scan reorders records.
    pub key: String,
    pub index: usize,
    pub score: f32,
    /// Fields that contained a match, ordered by weight (best first).
    pub fields: Vec<Field>,
    /// Matched index terms for highlighting.
    pub terms: Vec<String>,
    /// Excerpt around the first body/description match, with highlight ranges.
    pub excerpt: Option<Excerpt>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Excerpt {
    pub field: Field,
    pub text: String,
    /// Byte ranges into `text` that matched.
    pub ranges: Vec<(usize, usize)>,
}

/// Owns an index over the last set of records and answers queries against it.
/// Exact copies of indexed fields let deployment-only refreshes retain the
/// inverted index. Filters still read live records, including agent status.
#[derive(Debug, Clone)]
struct IndexedText {
    key: String,
    name: Option<String>,
    tags: Vec<String>,
    description: Option<String>,
    note: Option<String>,
    body: Option<String>,
}
impl IndexedText {
    fn from_record(r: &SkillRecord) -> Self {
        Self {
            key: r.key.clone(),
            name: r.name.clone(),
            tags: r.tags.clone(),
            description: r.description.clone(),
            note: r.note.clone(),
            body: r.body.clone(),
        }
    }
    fn matches(&self, r: &SkillRecord) -> bool {
        self.key == r.key
            && self.name == r.name
            && self.tags == r.tags
            && self.description == r.description
            && self.note == r.note
            && self.body == r.body
    }
}

#[derive(Debug, Default)]
pub struct Searcher {
    index: Index,
    indexed_text: Vec<IndexedText>,
    len: usize,
    cfg: SearchConfig,
    dict: Dictionaries,
}

impl Searcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Searcher for a workspace: its `[search]` config plus the built-in and user dictionaries.
    pub fn for_workspace(ws: &crate::Workspace) -> Self {
        let mut s = Self::new();
        let dicts = Dictionaries::for_workspace(ws, &ws.config.search.dictionaries);
        s.configure(ws.config.search.clone(), dicts);
        s
    }

    pub fn configure(&mut self, cfg: SearchConfig, dict: Dictionaries) {
        self.index.weights = [
            cfg.weights.name,
            cfg.weights.tag,
            cfg.weights.description,
            cfg.weights.note,
            cfg.weights.heading,
            cfg.weights.body,
        ];
        self.cfg = cfg;
        self.dict = dict;
    }

    /// Refresh after a scan. Tokenize only changed/new records; remap unchanged
    /// postings after reordering/deletion. Weights, deployment and health changes
    /// do not require tokenizing again. Ranking matches a complete fresh build.
    pub fn index(&mut self, records: &[SkillRecord]) {
        if self.len == records.len()
            && self.indexed_text.len() == records.len()
            && self
                .indexed_text
                .iter()
                .zip(records)
                .all(|(text, record)| text.matches(record))
        {
            return;
        }
        self.index
            .update(records, &self.indexed_text, &self.cfg.weights);
        self.indexed_text = records.iter().map(IndexedText::from_record).collect();
        self.len = records.len();
    }

    /// Search `records` with `query`. Rebuilds the index when it does not
    /// match the given records (CLI use); the TUI indexes once per scan.
    pub fn search(&mut self, records: &[SkillRecord], query: &Query) -> Vec<Hit> {
        self.index(records);
        let allowed: Vec<bool> = records.iter().map(|r| query.filter(r)).collect();
        if query.text.trim().is_empty() {
            return (0..records.len())
                .filter(|i| allowed[*i])
                .map(|index| Hit {
                    key: records[index].key.clone(),
                    index,
                    score: 0.0,
                    fields: Vec::new(),
                    terms: Vec::new(),
                    excerpt: None,
                })
                .collect();
        }
        self.index
            .query(&query.text, &self.cfg, &self.dict)
            .into_iter()
            .filter(|h| allowed[h.doc])
            .map(|h| {
                let excerpt = excerpt_for(&records[h.doc], &h.terms, &h.fields);
                Hit {
                    key: records[h.doc].key.clone(),
                    index: h.doc,
                    score: h.score,
                    fields: h.fields,
                    terms: h.terms,
                    excerpt,
                }
            })
            .collect()
    }
}

/// Byte ranges in `text` whose tokens equal one of `terms` (case-insensitive),
/// merged when overlapping. Used for highlighting.
pub fn highlight_ranges(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if terms.is_empty() {
        return Vec::new();
    }
    let set: HashSet<&str> = terms.iter().map(|s| s.as_str()).collect();
    let mut ranges: Vec<(usize, usize)> = tokenize(text)
        .into_iter()
        .filter(|t| set.contains(t.term.as_str()))
        .map(|t| (t.start, t.end))
        .collect();
    ranges.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

/// Build a short excerpt around the first match in the body (or description
/// or note when the body has none).
fn excerpt_for(r: &SkillRecord, terms: &[String], fields: &[Field]) -> Option<Excerpt> {
    let candidates: [(Field, Option<&str>); 3] = [
        (Field::Body, r.body.as_deref()),
        (Field::Description, r.description.as_deref()),
        (Field::Note, r.note.as_deref()),
    ];
    for (field, text) in candidates {
        if !fields.contains(&field) {
            continue;
        }
        let Some(text) = text else { continue };
        let ranges = highlight_ranges(text, terms);
        let Some(&(first, first_end)) = ranges.first() else {
            continue;
        };
        let start = excerpt_start(text, first);
        let end = excerpt_end(text, start, first_end);
        let slice = &text[start..end];
        let collapsed: String = slice.split_whitespace().collect::<Vec<_>>().join(" ");
        let local = highlight_ranges(&collapsed, terms);
        let prefix = if start > 0 { "…" } else { "" };
        let suffix = if end < text.len() { "…" } else { "" };
        let shift = prefix.len();
        let text_out = format!("{prefix}{collapsed}{suffix}");
        let ranges = local
            .into_iter()
            .map(|(s, e)| (s + shift, e + shift))
            .collect();
        return Some(Excerpt {
            field,
            text: text_out,
            ranges,
        });
    }
    None
}

// Avoid beginning or ending with a fragment that looks like a different
// word. CJK has no spaces between words, so punctuation is a more useful
// context boundary; without one, keep the hit instead of inventing a cut.
fn excerpt_start(text: &str, first: usize) -> usize {
    let mut start = back_chars(text, first, 40);
    if start == 0 {
        return start;
    }
    let previous = text[..start].chars().next_back().unwrap();
    let current = text[start..].chars().next().unwrap();
    if is_cjk(previous) && is_cjk(current) {
        return text[start..first]
            .char_indices()
            .rev()
            .find(|(_, c)| excerpt_separator(*c))
            .map_or(first, |(i, c)| start + i + c.len_utf8());
    }
    if excerpt_word(previous) && excerpt_word(current) {
        while let Some((i, c)) = text[..start].char_indices().next_back() {
            if !excerpt_word(c) {
                break;
            }
            start = i;
        }
    }
    start
}

fn excerpt_end(text: &str, start: usize, first_end: usize) -> usize {
    let mut end = fwd_chars(text, start, 140).max(first_end);
    if end == text.len() {
        return end;
    }
    let previous = text[..end].chars().next_back().unwrap();
    let current = text[end..].chars().next().unwrap();
    if is_cjk(previous) && is_cjk(current) {
        return text[first_end..end]
            .char_indices()
            .rev()
            .find(|(_, c)| excerpt_separator(*c))
            .map_or(first_end, |(i, c)| first_end + i + c.len_utf8());
    }
    if excerpt_word(previous) && excerpt_word(current) {
        for c in text[end..].chars() {
            if !excerpt_word(c) {
                break;
            }
            end += c.len_utf8();
        }
    }
    end
}

fn excerpt_word(c: char) -> bool {
    !is_cjk(c) && (c.is_alphanumeric() || c == '_' || c == '\'')
}

fn excerpt_separator(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(c, '，' | '。' | '；' | '：' | '！' | '？' | '、')
}

fn back_chars(text: &str, from: usize, n: usize) -> usize {
    let mut i = from;
    for _ in 0..n {
        match text[..i].char_indices().next_back() {
            Some((p, _)) => i = p,
            None => break,
        }
    }
    // Prefer starting at a line boundary if one is close.
    if let Some(nl) = text[i..from].rfind('\n') {
        return i + nl + 1;
    }
    i
}

fn fwd_chars(text: &str, from: usize, n: usize) -> usize {
    let mut i = from;
    for (k, (p, c)) in text[from..].char_indices().enumerate() {
        if k >= n {
            break;
        }
        i = from + p + c.len_utf8();
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconcile::SkillStatus;
    use std::collections::BTreeMap;

    #[test]
    fn search_refreshes_same_size_records() {
        assert!(Query::parse("repo:").is_empty());
        assert_eq!(
            Query::parse("status:renamed? agent:MyAgent").statuses,
            ["renamed"]
        );
        assert_eq!(Query::parse("agent:MyAgent").agents, ["MyAgent"]);
        let mut s = Searcher::new();
        let query = Query::parse("saffron");
        assert_eq!(s.search(&[rec("saffron", "", "", &[])], &query).len(), 1);
        assert!(s.search(&[rec("teapot", "", "", &[])], &query).is_empty());
    }

    fn rec(key: &str, desc: &str, body: &str, tags: &[&str]) -> SkillRecord {
        SkillRecord {
            key: key.into(),
            path: key.into(),
            status: SkillStatus::MissingSource,
            name: Some(key.into()),
            description: Some(desc.into()),
            document: None,
            body: Some(body.into()),
            external: false,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            presets: Vec::new(),
            note: None,
            source: None,
            source_name: None,
            current_hash: None,
            baseline_hash: None,
            deploy: BTreeMap::new(),
            meta: None,
        }
    }

    #[test]
    fn declared_name_outweighs_directory_alias() {
        let mut records = vec![rec("needle", "", "", &[]), rec("stored-alias", "", "", &[])];
        records[0].name = Some("unrelated".into());
        records[1].name = Some("needle".into());
        let mut searcher = Searcher::new();
        let hits = searcher.search(&records, &Query::parse("needle"));
        assert_eq!(keys(&records, &hits), ["stored-alias", "needle"]);
    }

    #[test]
    fn refreshing_an_index_keeps_deployment_filters_live_and_observes_text_edits() {
        let mut records = vec![
            rec("alpha", "needle", "", &[]),
            rec("beta", "needle", "", &[]),
        ];
        records[0]
            .deploy
            .insert("test-agent".into(), DeployState::Deployed);
        let mut searcher = Searcher::new();
        searcher.index(&records);
        let query = Query::parse("needle agent:test-agent");
        assert_eq!(
            keys(&records, &searcher.search(&records, &query)),
            ["alpha"]
        );
        records[0]
            .deploy
            .insert("test-agent".into(), DeployState::NotDeployed);
        records[1]
            .deploy
            .insert("test-agent".into(), DeployState::Deployed);
        searcher.index(&records);
        assert_eq!(keys(&records, &searcher.search(&records, &query)), ["beta"]);
        records[0].body = Some("uniqueupdatedbody".into());
        records[1].tags = vec!["uniquenewtag".into()];
        searcher.index(&records);
        assert_eq!(
            keys(
                &records,
                &searcher.search(&records, &Query::parse("uniqueupdatedbody"))
            ),
            ["alpha"]
        );
        assert_eq!(
            keys(
                &records,
                &searcher.search(&records, &Query::parse("uniquenewtag"))
            ),
            ["beta"]
        );
        records.reverse();
        searcher.index(&records);
        assert_eq!(
            keys(
                &records,
                &searcher.search(&records, &Query::parse("uniqueupdatedbody"))
            ),
            ["alpha"]
        );
    }

    #[test]
    fn repository_filter_uses_source_identity_not_storage_alias() {
        let mut r = rec("repos/custom-label/skills--approval", "", "", &[]);
        for url in [
            "https://github.com/sampleorg/kit.git",
            "git@github.com:sampleorg/kit.git",
            "ssh://git@github.com/sampleorg/kit",
        ] {
            r.source = Some(crate::meta::Source::Git {
                url: url.into(),
                branch: None,
                subpath: None,
                revision: None,
            });
            assert!(Query::parse("repo:sampleorg/kit").filter(&r));
            assert!(Query::parse("repo:custom-label").filter(&r));
            assert!(!Query::parse("repo:other/cli").filter(&r));
        }
        r.key = "old-flat-install".into();
        assert!(Query::parse("repo:sampleorg/kit").filter(&r));
        r.source = Some(crate::meta::Source::Archive {
            url: "https://example.com/sampleorg/kit".into(),
            subpath: Some("bundle/review".into()),
            revision: Some("digest".into()),
        });
        assert!(Query::parse("repo:sampleorg/kit").filter(&r));
        assert!(!Query::parse("repo:other/cli").filter(&r));
        assert!(Query::parse("source:repository").filter(&r));
        assert!(!Query::parse("source:local").filter(&r));
    }

    #[test]
    fn repository_filter_accepts_current_display_names_and_quoted_values() {
        let mut record = rec("repos/stable-storage/one", "", "", &[]);
        record.source_name = Some("Merlin Skills".into());
        record.source = Some(crate::meta::Source::Archive {
            url: "https://example.test/latest/skills.tar".into(),
            subpath: None,
            revision: None,
        });
        assert!(Query::parse("repo:\"Merlin Skills\" source:repository").filter(&record));
        assert!(Query::parse("repo:stable-storage").filter(&record));
        assert!(Query::parse("repo:https://example.test/latest/skills.tar").filter(&record));
        let query = Query::parse("before repo:\"Merlin Skills\" tag:work after");
        assert_eq!(query.repositories, ["Merlin Skills"]);
        assert_eq!(query.text, "before after");
        assert_eq!(query.tags, ["work"]);
        for name in ["工具 包", "Merlin \"Skills\"", "My \\ Skills"] {
            record.source_name = Some(name.into());
            let encoded = source_query_token(name);
            assert_eq!(Query::parse(&encoded).repositories, [name]);
            assert!(Query::parse(&encoded).filter(&record));
        }
        record.source_name = Some("Renamed".into());
        assert!(!Query::parse("repo:\"Merlin Skills\"").filter(&record));
        assert!(Query::parse("repo:renamed").filter(&record));
    }

    #[test]
    fn source_filters_classify_local_and_repository_independently_of_problems() {
        let mut r = rec("review", "", "", &[]);
        assert!(Query::parse("source:local").filter(&r));
        assert!(!Query::parse("source:repository").filter(&r));
        r.source = Some(crate::meta::Source::Git {
            url: "https://github.com/example/repo".into(),
            branch: None,
            subpath: None,
            revision: None,
        });
        for status in [
            SkillStatus::Repository,
            SkillStatus::Modified,
            SkillStatus::MissingBaseline,
        ] {
            r.status = status;
            assert!(Query::parse("source:repository").filter(&r));
            assert!(!Query::parse("source:local").filter(&r));
        }
    }

    /// One technical table at full weight, for tests that only need a mapping.
    fn dict(tsv: &str) -> Dictionaries {
        Dictionaries::from_tables(vec![(
            crate::dict::Source::Tech,
            0.7,
            crate::dict::Table::parse(tsv),
        )])
    }

    fn keys(records: &[SkillRecord], hits: &[Hit]) -> Vec<String> {
        hits.iter().map(|h| records[h.index].key.clone()).collect()
    }

    fn parallel_records(count: usize, body_bytes: usize) -> Vec<SkillRecord> {
        let line = "printer driver 文件系统 searchable repeated-token\n";
        (0..count)
            .map(|i| {
                let mut body = format!("# Heading {i}\n");
                while body.len() < body_bytes {
                    body.push_str(line);
                }
                let mut record = rec(
                    &format!("repos/fixture/skill-{i:04}"),
                    if i % 3 == 0 {
                        "Printer utility"
                    } else {
                        "General utility"
                    },
                    &body,
                    if i % 2 == 0 {
                        &["tools", "打印"][..]
                    } else {
                        &["misc"][..]
                    },
                );
                record.name = (i % 7 != 0).then(|| format!("skill-{i:04}"));
                record.note = (i % 5 == 0).then(|| "printer note 打印机".into());
                record
            })
            .collect()
    }

    fn assert_same_index(expected: &Index, actual: &Index) {
        assert_eq!(actual.docs, expected.docs);
        assert_eq!(actual.postings, expected.postings);
        assert_eq!(actual.vocab, expected.vocab);
        assert_eq!(
            actual.avg_len.map(f32::to_bits),
            expected.avg_len.map(f32::to_bits)
        );
        assert_eq!(
            actual.weights.map(f32::to_bits),
            expected.weights.map(f32::to_bits)
        );
        for postings in actual.postings.values() {
            assert!(postings.windows(2).all(|pair| pair[0].doc < pair[1].doc));
        }
    }

    fn assert_same_raw_hits(expected: &[RawHit], actual: &[RawHit]) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.doc, expected.doc);
            assert_eq!(actual.score.to_bits(), expected.score.to_bits());
            assert_eq!(actual.matched_words, expected.matched_words);
            assert_eq!(actual.fields, expected.fields);
            assert_eq!(actual.terms, expected.terms);
        }
    }

    fn assert_same_hits(expected: &[Hit], actual: &[Hit]) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.key, expected.key);
            assert_eq!(actual.index, expected.index);
            assert_eq!(actual.score.to_bits(), expected.score.to_bits());
            assert_eq!(actual.fields, expected.fields);
            assert_eq!(actual.terms, expected.terms);
            match (&actual.excerpt, &expected.excerpt) {
                (Some(actual), Some(expected)) => {
                    assert_eq!(actual.field, expected.field);
                    assert_eq!(actual.text, expected.text);
                    assert_eq!(actual.ranges, expected.ranges);
                }
                (None, None) => {}
                _ => panic!("excerpt mismatch"),
            }
        }
    }

    fn searcher_with_workers(
        records: &[SkillRecord],
        config: &SearchConfig,
        dictionaries: Dictionaries,
        workers: usize,
    ) -> Searcher {
        Searcher {
            index: Index::build_with_worker_limit(records, &config.weights, workers),
            indexed_text: records.iter().map(IndexedText::from_record).collect(),
            len: records.len(),
            cfg: config.clone(),
            dict: dictionaries,
        }
    }

    #[test]
    fn incremental_index_matches_fresh_build_after_every_kind_of_change() {
        let mut records = parallel_records(25, 2048);
        let mut searcher = Searcher::new();
        let mut config = SearchConfig::default();
        for step in 0..7 {
            match step {
                1 => {
                    records[4].body = Some("# changed\nreplacement 中文 searchable".into());
                    records[7].tags = vec!["newtag".into()];
                }
                2 => {
                    records.remove(3);
                    records.push(rec("added", "replacement", "new body", &["newtag"]));
                }
                3 => records.reverse(),
                4 => {
                    config.weights.body *= 2.0;
                    config.weights.tag *= 0.5;
                }
                5 => records.clear(),
                6 => records.push(rec("restored", "replacement", "中文", &[])),
                _ => {}
            }
            searcher.configure(config.clone(), Dictionaries::default());
            searcher.index(&records);
            let fresh = Index::build(&records, &config.weights);
            assert_same_index(&fresh, &searcher.index);
            for query in ["replacement", "中文", "printer", "newtag", "skill"] {
                assert_same_raw_hits(
                    &fresh.query(query, &config, &Dictionaries::default()),
                    &searcher
                        .index
                        .query(query, &config, &Dictionaries::default()),
                );
            }
        }
    }

    #[test]
    fn parallel_index_is_structurally_and_semantically_identical() {
        let mut records = parallel_records(37, 12 * 1024);
        records[1].description = Some(String::new());
        records[1].body = None;
        records[2].tags.clear();
        records[2].note = Some(String::new());
        let dictionaries = dict("printer\t打印机\ndriver\t驱动\nfilesystem\t文件系统\n");
        let configs = [
            SearchConfig::default(),
            SearchConfig {
                weights: FieldWeights {
                    name: 0.0,
                    tag: 3.5,
                    description: 0.0,
                    note: 2.25,
                    heading: 0.0,
                    body: 0.5,
                },
                ..Default::default()
            },
            SearchConfig {
                weights: FieldWeights {
                    name: 0.0,
                    tag: 0.0,
                    description: 0.0,
                    note: 0.0,
                    heading: 0.0,
                    body: 0.0,
                },
                ..Default::default()
            },
        ];
        for config in configs {
            let serial = Index::build_with_worker_limit(&records, &config.weights, 1);
            for workers in [4, 8, 16] {
                let parallel = Index::build_with_worker_limit(&records, &config.weights, workers);
                assert_same_index(&serial, &parallel);
                for query in [
                    "printer",
                    "print",
                    "prnter",
                    "printer driver",
                    "打印机",
                    "文件系统",
                    "filesystem",
                    "missing term",
                ] {
                    assert_same_raw_hits(
                        &serial.query(query, &config, &dictionaries),
                        &parallel.query(query, &config, &dictionaries),
                    );
                }
                let mut serial_searcher =
                    searcher_with_workers(&records, &config, dictionaries.clone(), 1);
                let mut parallel_searcher =
                    searcher_with_workers(&records, &config, dictionaries.clone(), workers);
                for query in [
                    Query::parse("printer"),
                    Query::parse("printer tag:tools"),
                    Query::parse("prnter source:repository"),
                    Query::parse("打印机"),
                    Query::parse("filesystem untagged"),
                ] {
                    assert_same_hits(
                        &serial_searcher.search(&records, &query),
                        &parallel_searcher.search(&records, &query),
                    );
                }
            }
        }
    }

    #[test]
    fn shard_ranges_cover_inputs_and_handle_thresholds_and_skew() {
        let empty: Vec<IndexDocument<'_>> = Vec::new();
        assert_same_index(
            &Index::build_documents_with_worker_limit(&empty, &FieldWeights::default(), 1),
            &Index::build_documents_with_worker_limit(&empty, &FieldWeights::default(), 16),
        );

        let names: Vec<String> = (0..11).map(|i| format!("doc-{i}")).collect();
        let bodies: Vec<String> = (0..11)
            .map(|i| {
                if i == 3 {
                    "巨大文档".repeat(30_000)
                } else {
                    format!("small-{i}")
                }
            })
            .collect();
        let documents: Vec<_> = names
            .iter()
            .zip(&bodies)
            .map(|(name, body)| IndexDocument {
                names: vec![name],
                fields: vec![(Field::Name, name), (Field::Body, body)],
            })
            .collect();
        let total: usize = documents.iter().map(IndexDocument::indexed_bytes).sum();
        let ranges = index_shard_ranges(&documents, 8, total);
        assert_eq!(ranges.len(), 8);
        assert_eq!(ranges.first().unwrap().start, 0);
        assert_eq!(ranges.last().unwrap().end, documents.len());
        assert!(ranges.iter().all(|range| !range.is_empty()));
        assert!(ranges.windows(2).all(|pair| pair[0].end == pair[1].start));
        assert!(ranges.iter().any(|range| range.clone().contains(&3)));

        let serial =
            Index::build_documents_with_worker_limit(&documents, &FieldWeights::default(), 1);
        for workers in [4, 8, 16] {
            assert_same_index(
                &serial,
                &Index::build_documents_with_worker_limit(
                    &documents,
                    &FieldWeights::default(),
                    workers,
                ),
            );
        }

        let tiny = &documents[..4];
        assert!(tiny.iter().map(IndexDocument::indexed_bytes).sum::<usize>() > 256 * 1024);
        assert_same_index(
            &Index::build_documents_with_worker_limit(tiny, &FieldWeights::default(), 1),
            &Index::build_documents_with_worker_limit(tiny, &FieldWeights::default(), usize::MAX),
        );
        assert_same_index(
            &Index::build_documents_with_worker_limit(&documents[..1], &FieldWeights::default(), 1),
            &Index::build_documents_with_worker_limit(
                &documents[..1],
                &FieldWeights::default(),
                usize::MAX,
            ),
        );

        assert_eq!(index_worker_count(1, usize::MAX, usize::MAX), 1);
        assert_eq!(
            index_worker_count(8, MIN_PARALLEL_INDEX_BYTES - 1, usize::MAX),
            1
        );
        assert_eq!(index_worker_count(8, MIN_PARALLEL_INDEX_BYTES, 16), 8);
        assert_eq!(index_worker_count(8, usize::MAX, 1), 1);
        assert_eq!(index_worker_count(8, usize::MAX, usize::MAX), 8);
    }

    #[test]
    fn parallel_index_preserves_saturated_term_frequency() {
        let mut records = parallel_records(8, 32 * 1024);
        records[4].body = Some("saturated ".repeat(usize::from(u16::MAX) + 100));
        let serial = Index::build_with_worker_limit(&records, &FieldWeights::default(), 1);
        let parallel = Index::build_with_worker_limit(&records, &FieldWeights::default(), 8);
        assert_same_index(&serial, &parallel);
        let posting = parallel
            .postings
            .get("saturated")
            .unwrap()
            .iter()
            .find(|posting| posting.doc == 4)
            .unwrap();
        assert_eq!(posting.tf[Field::Body.idx()], u16::MAX);
    }

    #[test]
    #[ignore = "release-mode incremental search benchmark; run with --ignored --nocapture"]
    fn incremental_search_latency() {
        let mut records = parallel_records(500, 13 * 1024);
        let mut searcher = Searcher::new();
        searcher.index(&records);
        for scenario in ["unchanged", "one-document"] {
            for round in 0..3 {
                if scenario == "one-document" {
                    records[42].body.as_mut().unwrap().push_str(" newword");
                }
                for incremental in if round % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                } {
                    let start = std::time::Instant::now();
                    let full = if incremental {
                        searcher.index(&records);
                        None
                    } else {
                        Some(Index::build(&records, &FieldWeights::default()))
                    };
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    if let Some(full) = full {
                        std::hint::black_box(full.vocab.len());
                    }
                    println!(
                        "INDEX scenario={scenario} incremental={incremental} round={round} records=500 ms={ms:.3}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "release-mode search index benchmark; run with --ignored --nocapture"]
    fn representative_search_index_latency() {
        let count = std::env::var("SKILLS_SEARCH_BENCH_COUNT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(747);
        let runs = std::env::var("SKILLS_SEARCH_BENCH_RUNS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(7);
        let worker_limits: Vec<usize> = std::env::var("SKILLS_SEARCH_BENCH_WORKERS")
            .ok()
            .map(|value| {
                value
                    .split(',')
                    .map(|worker| worker.parse().expect("worker count is an integer"))
                    .collect()
            })
            .unwrap_or_else(|| vec![1, 4, 8, 16]);
        let records = parallel_records(count, 13 * 1024);
        let bytes: usize = records
            .iter()
            .map(|record| {
                record.key.len()
                    + record.name.as_ref().map_or(0, String::len)
                    + record.description.as_ref().map_or(0, String::len)
                    + record.note.as_ref().map_or(0, String::len)
                    + record.body.as_ref().map_or(0, String::len)
                    + record.tags.iter().map(String::len).sum::<usize>()
            })
            .sum();
        for workers in worker_limits {
            let mut samples = Vec::with_capacity(runs);
            for _ in 0..runs {
                let start = std::time::Instant::now();
                let index = Index::build_with_worker_limit(
                    std::hint::black_box(&records),
                    &FieldWeights::default(),
                    workers,
                );
                std::hint::black_box(index.vocab.len());
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples.sort_by(f64::total_cmp);
            println!(
                "SEARCH_INDEX workers={workers} records={count} bytes={bytes} median_ms={:.3} samples_ms={samples:?}",
                samples[samples.len() / 2]
            );
        }
    }

    #[test]
    fn tokenizes_latin_and_cjk() {
        let t: Vec<String> = tokenize("Etcd-Msgpack reader 文件系统")
            .into_iter()
            .map(|t| t.term)
            .collect();
        assert_eq!(
            t,
            [
                "etcd", "msgpack", "reader", "文", "件", "文件", "系", "件系", "统", "系统"
            ]
        );
    }

    #[test]
    fn name_beats_tag_beats_description_beats_body() {
        let records = vec![
            rec("alpha", "about msgpack files", "nothing", &[]),
            rec("msgpack-reader", "reads tables", "nothing", &[]),
            rec(
                "gamma",
                "misc",
                "the body mentions msgpack here and msgpack there",
                &[],
            ),
            rec("delta", "misc", "unrelated", &["msgpack"]),
        ];
        let hits = Searcher::new().search(&records, &Query::parse("msgpack"));
        assert_eq!(
            keys(&records, &hits),
            ["msgpack-reader", "delta", "alpha", "gamma"]
        );
        assert_eq!(hits[3].fields, vec![Field::Body]);
        assert!(hits[3].excerpt.as_ref().unwrap().text.contains("msgpack"));
    }

    #[test]
    fn every_word_must_match_and_prefix_works() {
        let records = vec![
            rec("x", "etcd cluster and msgpack", "", &[]),
            rec("y", "only etcd", "", &[]),
        ];
        let s = &mut Searcher::new();
        assert_eq!(
            keys(&records, &s.search(&records, &Query::parse("etcd msgp"))),
            ["x"]
        );
        assert_eq!(s.search(&records, &Query::parse("etcd")).len(), 2);
        assert!(s.search(&records, &Query::parse("etcd nothing")).is_empty());
    }

    #[test]
    fn a_single_character_still_matches_by_prefix() {
        let recs = vec![
            rec("counter", "number 01 in a long list", "", &[]),
            rec("other", "nothing here", "", &[]),
        ];
        let mut s = Searcher::new();
        s.index(&recs);
        let hits = s.search(&recs, &Query::parse("number 0"));
        assert_eq!(
            hits.len(),
            1,
            "the trailing 0 must reach 01, not sink the query"
        );
        assert_eq!(recs[hits[0].index].key, "counter");
        let hits = s.search(&recs, &Query::parse("0"));
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn paper_name_matches_outrank_body_prefix_and_typo_results() {
        let mut target = rec("repos/author--tools/research-paper-writing", "", "", &[]);
        target.name = Some("research-paper-writing".into());
        let mut records = vec![
            rec("pager", "pager", &"pager ".repeat(100), &[]),
            rec("paperwork", "", "", &[]),
            rec("body-only", "", &"paper ".repeat(100), &[]),
            target,
        ];
        // Common literal terms must still beat rare corrected terms (IDF).
        for i in 0..20 {
            records.push(rec(&format!("other-{i}"), "paper", "", &[]));
        }
        let mut searcher = Searcher::new();
        let hits = searcher.search(&records, &Query::parse("paper"));
        assert_eq!(hits[0].index, 3);
        let body = hits.iter().position(|h| h.index == 2).unwrap();
        let typo = hits.iter().position(|h| h.index == 0).unwrap();
        assert!(body < typo, "literal body match precedes corrected name");
        assert!(hits[0].terms.contains(&"paper".into()));
        assert_eq!(
            searcher.search(&records, &Query::parse("research-paper-writing"))[0].index,
            3
        );
        assert_eq!(
            searcher.search(&records, &Query::parse("reserach paper"))[0].index,
            3
        );
        searcher.cfg.fuzzy = false;
        assert!(
            !searcher
                .search(&records, &Query::parse("paper"))
                .iter()
                .any(|h| h.index == 0)
        );
    }

    #[test]
    fn typo_tolerance() {
        let records = vec![rec("zephyr-job-workflows", "manage jobs", "", &[])];
        let hits = Searcher::new().search(&records, &Query::parse("zepyhr"));
        assert_eq!(hits.len(), 1);
        assert!(hits[0].terms.contains(&"zephyr".to_string()));
    }

    #[test]
    fn typo_tolerance_starts_at_three_chars_and_ignores_shorter_words() {
        let records = vec![
            rec("viz-tool", "renders charts", "", &[]),
            rec("it-helper", "it does it", "", &[]),
        ];
        let mut s = Searcher::new();
        // Three characters is enough to reach a three-character word.
        assert_eq!(
            keys(&records, &s.search(&records, &Query::parse("vis"))),
            ["viz-tool"]
        );
        // ...but not to reach a shorter one: `git` is not a typo of `it`.
        assert!(s.search(&records, &Query::parse("git")).is_empty());
        // Two characters still correct nothing. `vi` would reach `viz` by
        // prefix, so use a query that only an edit could bridge.
        assert!(s.search(&records, &Query::parse("vz")).is_empty());
    }

    #[test]
    fn cjk_query_matches_body_and_highlights() {
        let records = vec![
            rec("x", "d", "用于文件系统的工具", &[]),
            rec("y", "d", "网络设置", &[]),
        ];
        let hits = Searcher::new().search(&records, &Query::parse("文件"));
        assert_eq!(keys(&records, &hits), ["x"]);
        let ex = hits[0].excerpt.as_ref().unwrap();
        assert_eq!(&ex.text[ex.ranges[0].0..ex.ranges[0].1], "文件");
    }

    #[test]
    fn excerpts_keep_latin_words_whole_and_highlight_the_hit() {
        let body = format!(
            "Older context. {}printer {}",
            "configuration ".repeat(5),
            "documentation ".repeat(20),
        );
        let r = rec("tool", "", &body, &[]);
        let ex = excerpt_for(&r, &["printer".into()], &[Field::Body]).unwrap();
        assert!(ex.text.starts_with("…configuration "));
        assert!(ex.text.ends_with("documentation…"));
        assert!(
            ex.text
                .trim_matches('…')
                .split_whitespace()
                .all(|word| matches!(word, "configuration" | "printer" | "documentation"))
        );
        assert_eq!(&ex.text[ex.ranges[0].0..ex.ranges[0].1], "printer");
    }

    #[test]
    fn cjk_excerpts_prefer_punctuation_or_the_match_to_arbitrary_cuts() {
        let body = format!(
            "{}。用于文件系统的工具，{}。{}",
            "背景".repeat(35),
            "说明".repeat(35),
            "后文".repeat(90)
        );
        let r = rec("tool", "", &body, &[]);
        let ex = excerpt_for(&r, &["文件".into()], &[Field::Body]).unwrap();
        assert!(ex.text.starts_with("…用于文件系统"));
        assert!(ex.text.ends_with("说明。…"));
        assert_eq!(&ex.text[ex.ranges[0].0..ex.ranges[0].1], "文件");

        let body = format!("{}文件{}", "背景".repeat(35), "后文".repeat(90));
        let r = rec("tool", "", &body, &[]);
        let ex = excerpt_for(&r, &["文件".into()], &[Field::Body]).unwrap();
        assert_eq!(ex.text, "…文件…");
        assert_eq!(&ex.text[ex.ranges[0].0..ex.ranges[0].1], "文件");
    }

    #[test]
    fn dictionary_bridges_languages_at_lower_weight() {
        let records = vec![
            rec("cn", "配置打印机驱动", "", &[]),
            rec("en", "configure the printer driver", "", &[]),
            rec("other", "unrelated", "", &[]),
        ];
        let mut s = Searcher::new();
        s.configure(
            SearchConfig::default(),
            dict("printer\t打印机\nprinters\t打印机\n"),
        );
        let hits = s.search(&records, &Query::parse("printer"));
        assert_eq!(
            keys(&records, &hits),
            ["en", "cn"],
            "direct match first, translated match second"
        );
        assert!(hits[1].terms.contains(&"打印".to_string()));
        let hits = s.search(&records, &Query::parse("打印机"));
        assert_eq!(keys(&records, &hits), ["cn", "en"]);
        let off = SearchConfig {
            dictionary: false,
            ..Default::default()
        };
        s.configure(off, dict("printer\t打印机\n"));
        assert_eq!(
            keys(&records, &s.search(&records, &Query::parse("printer"))),
            ["en"]
        );
    }

    #[test]
    fn field_weights_are_configurable() {
        let records = vec![
            rec("a", "msgpack msgpack msgpack", "", &[]),
            rec("b", "x", "msgpack", &[]),
        ];
        let mut s = Searcher::new();
        s.index(&records);
        let mut cfg = SearchConfig::default();
        cfg.weights.body = 50.0;
        s.configure(cfg, Dictionaries::default());
        assert_eq!(
            keys(&records, &s.search(&records, &Query::parse("msgpack")))[0],
            "b"
        );
    }

    #[test]
    fn filters_still_apply() {
        let records = vec![
            rec("x", "msgpack", "", &["ops"]),
            rec("y", "msgpack", "", &[]),
        ];
        let hits = Searcher::new().search(&records, &Query::parse("msgpack tag:ops"));
        assert_eq!(keys(&records, &hits), ["x"]);
        let hits = Searcher::new().search(&records, &Query::parse("untagged"));
        assert_eq!(keys(&records, &hits), ["y"]);
    }
}

#[cfg(test)]
mod text_document_tests {
    use super::*;
    #[test]
    fn plain_documents_reuse_ranking_fuzzy_cjk_and_literal_url_search() {
        let docs = vec![
            TextDocument {
                name: "bundle".into(),
                description: "文档工具".into(),
                body: "https://example.test/tools".into(),
            },
            TextDocument {
                name: "other".into(),
                description: "bundle helpers".into(),
                body: String::new(),
            },
        ];
        let mut search = TextSearcher::default();
        let config = SearchConfig::default();
        let dict = Dictionaries::default();
        assert_eq!(search.search(&docs, "", &config, &dict), [0, 1]);
        assert_eq!(search.search(&docs, "bundle", &config, &dict)[0], 0);
        for query in [
            "bund",
            "budnle",
            "bndl",
            "文档",
            "https://example.test/tools",
        ] {
            assert_eq!(search.search(&docs, query, &config, &dict)[0], 0, "{query}");
        }
        let mut changed = docs.clone();
        changed[0].name = "replacement".into();
        assert_eq!(search.search(&changed, "replacement", &config, &dict)[0], 0);
    }
}
