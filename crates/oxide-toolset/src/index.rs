//! BM25 keyword index over tool descriptors.

use std::collections::HashMap;

use oxide_mcp_server::ToolDescriptor;

/// BM25 term-saturation parameter.
const K1: f64 = 1.2;
/// BM25 length-normalisation parameter.
const B: f64 = 0.75;
/// Weight of a term that appears in the tool's name (names are short and
/// precise, so a name hit counts more than a description hit).
const NAME_WEIGHT: usize = 3;
/// Bonus for the share of a tool's name words that the query contains, so
/// `pulls_create` beats `pull_request_stacks_create` for "create a pull
/// request": both match, but the shorter name is matched completely.
const NAME_COVER_WEIGHT: f64 = 6.0;

/// An in-memory BM25 index over tool names, descriptions and parameter
/// names. Built once; searching never allocates per document.
pub struct SearchIndex {
    /// Per document: term -> weighted frequency.
    docs: Vec<HashMap<String, f64>>,
    /// Per document: weighted length.
    lengths: Vec<f64>,
    /// Per document: the distinct words of the tool name.
    names: Vec<Vec<String>>,
    avg_len: f64,
    /// Term -> number of documents containing it.
    doc_freq: HashMap<String, usize>,
}

impl SearchIndex {
    /// Index `descriptors`, in order.
    pub fn new(descriptors: &[ToolDescriptor]) -> Self {
        let mut docs = Vec::with_capacity(descriptors.len());
        let mut lengths = Vec::with_capacity(descriptors.len());
        let mut names = Vec::with_capacity(descriptors.len());
        let mut doc_freq: HashMap<String, usize> = HashMap::new();
        for d in descriptors {
            let mut tf: HashMap<String, f64> = HashMap::new();
            let mut name_words = tokenize(&d.name);
            name_words.sort();
            name_words.dedup();
            names.push(name_words);
            for t in tokenize(&d.name) {
                *tf.entry(t).or_default() += NAME_WEIGHT as f64;
            }
            for t in tokenize(&d.description) {
                *tf.entry(t).or_default() += 1.0;
            }
            for (key, prop) in &d.input_schema.properties {
                for t in tokenize(key) {
                    *tf.entry(t).or_default() += 1.0;
                }
                if let Some(desc) = prop.get("description").and_then(|v| v.as_str()) {
                    for t in tokenize(desc) {
                        *tf.entry(t).or_default() += 0.5;
                    }
                }
            }
            for term in tf.keys() {
                *doc_freq.entry(term.clone()).or_default() += 1;
            }
            lengths.push(tf.values().sum());
            docs.push(tf);
        }
        let avg_len = if lengths.is_empty() {
            1.0
        } else {
            (lengths.iter().sum::<f64>() / lengths.len() as f64).max(1.0)
        };
        Self {
            docs,
            lengths,
            names,
            avg_len,
            doc_freq,
        }
    }

    /// The best `limit` documents for `query` as `(index, score)`, highest
    /// score first; documents that match no query term are left out. Ties
    /// keep index order.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(usize, f64)> {
        let terms = tokenize(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let n = self.docs.len() as f64;
        let mut scored: Vec<(usize, f64)> = self
            .docs
            .iter()
            .enumerate()
            .filter_map(|(i, tf)| {
                let len_norm = 1.0 - B + B * self.lengths[i] / self.avg_len;
                let score: f64 = terms
                    .iter()
                    .filter_map(|t| {
                        let f = *tf.get(t)?;
                        let df = *self.doc_freq.get(t)? as f64;
                        let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                        Some(idf * f * (K1 + 1.0) / (f + K1 * len_norm))
                    })
                    .sum();
                if score <= 0.0 {
                    return None;
                }
                let name = &self.names[i];
                let covered = name.iter().filter(|w| terms.contains(w)).count();
                let cover = if name.is_empty() {
                    0.0
                } else {
                    covered as f64 / name.len() as f64
                };
                Some((i, score + NAME_COVER_WEIGHT * cover))
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.truncate(limit);
        scored
    }
}

/// Lower-case word pieces: splits on non-alphanumerics, `snake_case`,
/// `kebab-case` and `camelCase`, drops a few stop words, and folds simple
/// plurals (`issues` → `issue`), so "list repo issues" matches
/// `issuesListForRepo`.
pub(crate) fn tokenize(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "a", "an", "the", "of", "for", "to", "in", "on", "by", "and", "or", "with", "is", "it",
        "this", "that", "from", "as", "at", "be", "my", "me", "i",
    ];
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower && !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
            cur.extend(ch.to_lowercase());
        } else {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
        .into_iter()
        .filter(|w| !STOP.contains(&w.as_str()))
        .map(|w| stem(&w))
        .collect()
}

fn stem(word: &str) -> String {
    // Common API shorthands, so "repository" finds `repos_*` and "PR"
    // finds `pulls_*`.
    match word {
        "repository" | "repositories" | "repos" => return "repo".into(),
        "organization" | "organisation" | "organizations" | "orgs" => return "org".into(),
        "pr" | "prs" | "pulls" => return "pull".into(),
        "delete" | "remove" => return "delete".into(),
        _ => {}
    }
    if word.len() > 4 && word.ends_with("ies") {
        format!("{}y", &word[..word.len() - 3])
    } else if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
        word[..word.len() - 1].to_string()
    } else {
        word.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_splits_cases_and_folds_plurals() {
        assert_eq!(tokenize("issuesListForRepo"), ["issue", "list", "repo"]);
        assert_eq!(tokenize("get-pet_by_ID"), ["get", "pet", "id"]);
        assert_eq!(tokenize("List the repositories"), ["list", "repo"]);
        assert_eq!(tokenize("open a PR"), ["open", "pull"]);
        assert_eq!(tokenize("address"), ["address"]);
    }

    #[test]
    fn empty_query_matches_nothing() {
        let idx = SearchIndex::new(&[]);
        assert!(idx.search("anything", 5).is_empty());
    }
}
