//! # Oxide Compress
//!
//! Token-compression primitives for the Rust Oxide agent toolkit. The crate
//! is designed to run as a WebAssembly (WASM) plugin inside the kernel's
//! Layer 2 sandbox, but it also compiles natively so that it can be unit-tested
//! and embedded directly inside other Rust crates.
//!
//! The crate exposes three primary functions:
//!
//! * [`select_fields`] — prune a JSON document down to a chosen set of fields.
//! * [`strip_metadata`] — remove HTML tags, a short list of boilerplate
//!   phrases, and excessive whitespace from arbitrary text. It is not an HTML
//!   parser; see its "Known limits".
//! * [`chunk_text`] — split text into bounded-length chunks while preserving
//!   semantic boundaries (paragraphs → sentences → words).
//!
//! ## WASM bindings
//!
//! When the crate is compiled for the `wasm32-unknown-unknown` target the same
//! three functions are also exposed through `wasm-bindgen` under JavaScript-
//! friendly names (`selectFields`, `stripMetadata`, `chunkText`). The native
//! Rust signatures match the technical specification verbatim; the wasm
//! wrappers adapt the inputs and outputs to types that cross the
//! JavaScript ↔ wasm ABI cleanly.

#![deny(rust_2018_idioms)]
#![warn(missing_docs)]

use serde_json::Value;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

// ---------------------------------------------------------------------------
// 1. Field selection
// ---------------------------------------------------------------------------

/// Return a new JSON string containing only the listed top-level fields.
///
/// * If the input is a JSON **object**, the returned object preserves only the
///   keys in `fields`. Missing keys are silently skipped.
/// * If the input is a JSON **array**, the function is applied element-wise to
///   every object in the array. Non-object elements are dropped.
/// * If the input is anything else (string/number/bool/null), or is not valid
///   JSON, the input is returned verbatim — there is nothing to prune.
///
/// The function never panics; malformed input simply passes through.
///
/// # Example
/// ```
/// use oxide_compress::select_fields;
/// let json = r#"{"id":1,"name":"x","secret":"shh"}"#;
/// let out = select_fields(json, &["id", "name"]);
/// assert!(out.contains("\"id\""));
/// assert!(out.contains("\"name\""));
/// assert!(!out.contains("secret"));
/// ```
pub fn select_fields(json_data: &str, fields: &[&str]) -> String {
    let Ok(value) = serde_json::from_str::<Value>(json_data) else {
        return json_data.to_string();
    };
    let pruned = prune_value(&value, fields);
    serde_json::to_string(&pruned).unwrap_or_else(|_| json_data.to_string())
}

fn prune_value(value: &Value, fields: &[&str]) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(fields.len().min(map.len()));
            for &key in fields {
                if let Some(v) = map.get(key) {
                    out.insert(key.to_string(), v.clone());
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            let pruned: Vec<Value> = items
                .iter()
                .filter(|v| v.is_object())
                .map(|v| prune_value(v, fields))
                .collect();
            Value::Array(pruned)
        }
        // Scalars pass through unchanged.
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// 2. Metadata stripping
// ---------------------------------------------------------------------------

/// Boilerplate phrases removed by [`strip_metadata`].
///
/// Comparisons are case-insensitive. The list is intentionally short; agents
/// that need richer rules should provide their own post-processing. A phrase
/// is removed wherever it occurs, including inside real content.
const BOILERPLATE_PHRASES: &[&str] = &[
    "cookie policy",
    "privacy policy",
    "terms of service",
    "terms and conditions",
    "all rights reserved",
    "subscribe to our newsletter",
    "sign up for our newsletter",
    "click here to subscribe",
    "accept all cookies",
    "manage cookie preferences",
    "©",
    "(c)",
];

/// Strip HTML tags, decode common entities, remove boilerplate, and collapse
/// whitespace.
///
/// The algorithm is intentionally simple and dependency-free so that the
/// resulting WASM artifact stays small:
///
/// 0. Remove `<script>` and `<style>` elements and `<!-- -->` comments together
///    with the text inside them. Only closed ones: an opening `<script>`,
///    `<style>` or `<!--` with no matching close later in the input is left
///    for step 1, which removes just the tag.
/// 1. Walk the input once and copy non-tag characters into the output, where a
///    tag is anything between `<` and the next `>` (incl. comments). A `<` only
///    opens a tag when the next character is an ASCII letter, `/`, `!` or `?`,
///    so a bare `<` in prose (`p95 < 400 ms`) is kept. A tag that is never
///    closed by a `>` is kept as text. `<name>` with a name that is not an
///    HTML, SVG or MathML element (`<service-name>`, `<host>`, `<String>`)
///    is kept as text unless it has an attribute (`=`), closes itself (`/>`)
///    or its matching opening or closing tag is also in the input.
/// 2. Decode the most common HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`,
///    `&apos;`, `&nbsp;`).
/// 3. Remove a fixed list of boilerplate phrases, case-insensitively:
///    "cookie policy", "privacy policy", "terms of service", "terms and
///    conditions", "all rights reserved", "subscribe to our newsletter",
///    "sign up for our newsletter", "click here to subscribe", "accept all
///    cookies", "manage cookie preferences", `©` and `(c)`.
/// 4. Collapse any run of whitespace (spaces, tabs, newlines) into a single
///    space and trim leading / trailing whitespace.
///
/// # Known limits
///
/// This is a tag stripper, not an HTML parser:
///
/// * `<script>` and `<style>` elements and comments are removed with their
///   text (this includes JSON-LD blocks, so a value that appears only in
///   JSON-LD is lost). Other non-content elements, such as `<noscript>`,
///   `<template>` or inline `<svg>`, are not: only their tags go.
/// * An unclosed `<script>`, `<style>` or comment is not removed, so HTML
///   that was cut off inside a script keeps that partial script text. This
///   is deliberate: dropping to the end of the input would delete the rest
///   of a plain-text document that merely mentions `<script>`.
/// * Plain text that mentions both an opening and a closing tag ("put it
///   between `<script>` and `</script>`") loses the words in between.
/// * Plain text that uses an HTML element name as a placeholder (`<a>`,
///   `<b>`, `<p>`, `<code>`, `<time>`) loses it, and so does an unknown name
///   that appears both opened and closed (`<T>` … `</T>`). Other placeholders
///   (`<host>` in `ssh <user>@<host>`, `<String>` in `Vec<String>`) are kept.
/// * Boilerplate phrases are removed wherever they occur, so `retry(c)`
///   becomes `retry` and "our privacy policy changed" loses two words.
/// * Line breaks and indentation are collapsed, including inside code blocks,
///   and a space is inserted where each tag was (`<b>x</b>,` → `x ,`).
///
/// Measured before/after sizes on sample inputs are in
/// `docs/compress-benchmarks.md` in the repository.
///
/// # Example
/// ```
/// use oxide_compress::strip_metadata;
/// let html = "<p>Hello&nbsp;<b>World</b></p>   <!-- ad --> All Rights Reserved.";
/// assert_eq!(strip_metadata(html), "Hello World .");
/// ```
pub fn strip_metadata(text: &str) -> String {
    let without_raw = drop_non_content_elements(text);
    let de_tagged = strip_tags(&without_raw);
    let decoded = decode_entities(&de_tagged);
    let de_boiler = strip_boilerplate(&decoded);
    collapse_whitespace(&de_boiler)
}

/// Remove whole `<script>` and `<style>` elements and `<!-- -->` comments,
/// including the text inside them. That text is code, CSS or structured
/// data, never page content, and on real pages it is most of the bytes.
///
/// An element or comment that is never closed is left alone. A browser
/// would let it run to the end of the input, but this function is also fed
/// plain text and Markdown, where a sentence that mentions `<script>` must
/// not delete the rest of the document. `strip_tags` then removes the
/// opening tag only.
fn drop_non_content_elements(input: &str) -> String {
    // ASCII lower-casing keeps every byte offset, so offsets found in
    // `lower` are valid in `input`.
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    // Cached forward searches keep the scan linear: without them, input
    // such as `<!--<!--<!--…` or `<script <script …` with no closer would
    // search to the end once per `<`.
    let mut comment_end = NextMatch::new(&lower, "-->");
    let mut script_close = NextMatch::new(&lower, "</script");
    let mut style_close = NextMatch::new(&lower, "</style");
    let mut next_gt = NextMatch::new(&lower, ">");
    let mut pos = 0;
    while pos < input.len() {
        let Some(found) = lower[pos..].find('<') else {
            break;
        };
        let start = pos + found;
        let rest = &lower[start..];
        let end = if rest.starts_with("<!--") {
            comment_end.at_or_after(start).map(|i| i + 3)
        } else {
            [("script", &mut script_close), ("style", &mut style_close)]
                .into_iter()
                .find_map(|(name, close)| {
                    let after = rest.strip_prefix('<')?.strip_prefix(name)?;
                    // `<scripture>` and `<styles>` are not these elements.
                    if !after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                    {
                        return None;
                    }
                    let close_at = close.at_or_after(start)?;
                    let gt = next_gt.at_or_after(close_at)?;
                    Some(gt + 1)
                })
        };
        match end {
            Some(end) => {
                out.push_str(&input[pos..start]);
                out.push(' ');
                pos = end;
            }
            None => {
                out.push_str(&input[pos..=start]);
                pos = start + 1;
            }
        }
    }
    out.push_str(&input[pos..]);
    out
}

/// HTML element names (current and obsolete) plus the common SVG and MathML
/// ones. A `<name>` with one of these names is always treated as a tag.
#[rustfmt::skip]
const KNOWN_ELEMENTS: &[&str] = &[
    // HTML
    "a", "abbr", "acronym", "address", "applet", "area", "article", "aside", "audio", "b", "base",
    "basefont", "bdi", "bdo", "bgsound", "big", "blink", "blockquote", "body", "br", "button",
    "canvas", "caption", "center", "cite", "code", "col", "colgroup", "data", "datalist", "dd",
    "del", "details", "dfn", "dialog", "dir", "div", "dl", "dt", "em", "embed", "fieldset",
    "figcaption", "figure", "font", "footer", "form", "frame", "frameset", "h1", "h2", "h3", "h4",
    "h5", "h6", "head", "header", "hgroup", "hr", "html", "i", "iframe", "img", "input", "ins",
    "kbd", "label", "legend", "li", "link", "main", "map", "mark", "marquee", "menu", "meta",
    "meter", "nav", "nobr", "noembed", "noframes", "noscript", "object", "ol", "optgroup",
    "option", "output", "p", "param", "picture", "plaintext", "pre", "progress", "q", "rb", "rp",
    "rt", "rtc", "ruby", "s", "samp", "script", "search", "section", "select", "slot", "small",
    "source", "span", "strike", "strong", "style", "sub", "summary", "sup", "table", "tbody",
    "td", "template", "textarea", "tfoot", "th", "thead", "time", "title", "tr", "track", "tt",
    "u", "ul", "var", "video", "wbr", "xmp",
    // SVG
    "svg", "g", "path", "rect", "circle", "ellipse", "line", "polyline", "polygon", "text",
    "tspan", "defs", "use", "symbol", "clippath", "lineargradient", "radialgradient", "stop",
    "mask", "pattern", "filter", "image", "foreignobject", "desc", "marker",
    // MathML
    "math", "mi", "mn", "mo", "mrow", "msup", "msub", "mfrac", "msqrt", "mtext",
];

/// Remove tags from `input`.
///
/// A `<` starts a tag only when it is followed by an ASCII letter, `/`, `!`
/// or `?` and a `>` follows later; a bare `<` in prose (`p95 < 400 ms`) is
/// content. `<!…>` and `<?…>` are always tags. For `<name …>` and
/// `</name>` the name decides: a known HTML, SVG or MathML element is a tag;
/// any other name (`<service-name>`, `<host>`, `<String>`) is a tag only if
/// it carries an attribute (`=`), closes itself (`/>`), or the input also
/// holds the matching opening or closing tag. So placeholders in plain text
/// stay, while custom elements in real HTML still go.
fn strip_tags(input: &str) -> String {
    // ASCII lower-casing keeps every byte offset.
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let names = TagNames::collect(&lower);
    // Every search below is cached so the whole pass stays linear in the
    // input, also for hostile input such as `<a<a<a…` with no `>`.
    let mut next_gt = NextMatch::new(&lower, ">");
    let mut next_eq = NextMatch::new(&lower, "=");
    // For the current `>`: where the text before it ends once trailing
    // whitespace is trimmed, and whether that last character is `/`.
    let mut trimmed_end: Option<(usize, usize, bool)> = None;
    let mut pos = 0;
    while let Some(found) = input[pos..].find('<') {
        let start = pos + found;
        out.push_str(&input[pos..start]);
        let rest = &lower[start + 1..];
        let opens = rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        let gt = if opens {
            next_gt.at_or_after(start + 1)
        } else {
            None
        };
        let tag = gt.is_some_and(|gt| {
            let ends_with_slash = |attrs_at: usize| {
                let (end, slash) = match trimmed_end {
                    Some((g, end, slash)) if g == gt => (end, slash),
                    _ => {
                        let t = lower[..gt].trim_end();
                        let v = (t.len(), t.ends_with('/'));
                        trimmed_end = Some((gt, v.0, v.1));
                        v
                    }
                };
                slash && end > attrs_at
            };
            is_tag(
                &lower[start + 1..gt],
                start + 1,
                &names,
                |attrs_at| next_eq.at_or_after(attrs_at).is_some_and(|i| i < gt),
                ends_with_slash,
            )
        });
        match gt {
            Some(gt) if tag => {
                // Treat the tag as a soft boundary so adjacent words don't
                // get glued together (e.g. `<b>foo</b>bar` → `foo bar`).
                out.push(' ');
                pos = gt + 1;
            }
            _ => {
                out.push('<');
                pos = start + 1;
            }
        }
    }
    out.push_str(&input[pos..]);
    out
}

/// A forward search for `needle` in `hay` that remembers its last answer.
/// Asking again from a later offset reuses the answer while it is still
/// ahead, so a series of calls with non-decreasing offsets scans `hay` at
/// most once. Calls with a smaller offset are still correct, just not
/// cached.
struct NextMatch<'a> {
    hay: &'a str,
    needle: &'a str,
    /// `(from, answer)`: the first match at or after `from`.
    last: Option<(usize, Option<usize>)>,
}

impl<'a> NextMatch<'a> {
    fn new(hay: &'a str, needle: &'a str) -> Self {
        Self {
            hay,
            needle,
            last: None,
        }
    }

    /// Byte offset of the first match at or after `from`.
    fn at_or_after(&mut self, from: usize) -> Option<usize> {
        if let Some((last_from, answer)) = self.last {
            if from >= last_from {
                match answer {
                    None => return None,
                    Some(i) if i >= from => return Some(i),
                    Some(_) => {}
                }
            }
        }
        let answer = self
            .hay
            .get(from..)
            .and_then(|s| s.find(self.needle))
            .map(|i| from + i);
        self.last = Some((from, answer));
        answer
    }
}

/// The names of all opening (`<name`) and closing (`</name`) tags in the
/// lower-cased input whose name is followed by `>`, `/` or whitespace,
/// collected in one pass so the partner check in [`is_tag`] is a lookup.
struct TagNames<'a> {
    opening: std::collections::HashSet<&'a str>,
    closing: std::collections::HashSet<&'a str>,
}

impl<'a> TagNames<'a> {
    fn collect(lower: &'a str) -> Self {
        let mut names = Self {
            opening: std::collections::HashSet::new(),
            closing: std::collections::HashSet::new(),
        };
        let bytes = lower.as_bytes();
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'_' | b'.');
        let mut i = 0;
        while let Some(found) = lower[i..].find('<') {
            let lt = i + found;
            let closing = bytes.get(lt + 1) == Some(&b'/');
            let name_at = lt + 1 + usize::from(closing);
            let mut end = name_at;
            while end < bytes.len() && is_name(bytes[end]) {
                end += 1;
            }
            let follows = lower[end..]
                .chars()
                .next()
                .is_some_and(|c| c == '>' || c == '/' || c.is_ascii_whitespace());
            if end > name_at && follows {
                let set = if closing {
                    &mut names.closing
                } else {
                    &mut names.opening
                };
                set.insert(&lower[name_at..end]);
            }
            i = end.max(lt + 1);
        }
        names
    }
}

/// Whether the lower-cased text between `<` and `>` (`body`, which starts at
/// byte `body_at` of the input) is a tag; see [`strip_tags`].
/// `attrs_have_eq(at)` tells whether a `=` lies between byte `at` and the
/// `>`; `attrs_end_with_slash(at)` whether the text from byte `at` to the
/// `>`, with trailing whitespace trimmed, is non-empty and ends with `/`.
fn is_tag(
    body: &str,
    body_at: usize,
    names: &TagNames<'_>,
    attrs_have_eq: impl FnOnce(usize) -> bool,
    attrs_end_with_slash: impl FnOnce(usize) -> bool,
) -> bool {
    if body.starts_with(['!', '?']) {
        return true;
    }
    let (closing, after_slash) = match body.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let name_len = after_slash
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '_' | '.')))
        .unwrap_or(after_slash.len());
    let (name, attrs) = after_slash.split_at(name_len);
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return false;
    }
    if !(attrs.is_empty() || attrs.starts_with(|c: char| c.is_ascii_whitespace() || c == '/')) {
        return false;
    }
    if KNOWN_ELEMENTS.contains(&name) {
        return true;
    }
    let attrs_at = body_at + usize::from(closing) + name_len;
    if attrs_have_eq(attrs_at) || attrs_end_with_slash(attrs_at) {
        return true;
    }
    // An unknown name is a tag only when its partner is in the input too.
    if closing {
        names.opening.contains(name)
    } else {
        names.closing.contains(name)
    }
}

fn decode_entities(input: &str) -> String {
    // A tiny table of the entities you actually hit in scraped content.
    // Anything else is left intact — better than a wrong substitution.
    // `&amp;` is decoded last so that escaped entity text is decoded once
    // only (`&amp;lt;` → `&lt;`, not `<`).
    const ENTITIES: &[(&str, &str)] = &[
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&#34;", "\""),
        ("&mdash;", "—"),
        ("&ndash;", "–"),
        ("&hellip;", "…"),
        ("&amp;", "&"),
    ];
    let mut out = input.to_string();
    for (from, to) in ENTITIES {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out
}

fn strip_boilerplate(input: &str) -> String {
    let lower = input.to_lowercase();
    let mut keep = vec![true; input.len()];

    for phrase in BOILERPLATE_PHRASES {
        let phrase_lc = phrase.to_lowercase();
        let mut start = 0;
        while let Some(idx) = lower[start..].find(&phrase_lc) {
            let abs = start + idx;
            // Mark the byte range covered by this phrase for removal. Because
            // `input.to_lowercase()` produces a string of the same byte length
            // for the ASCII boilerplate we keep, the indices line up.
            for byte_idx in abs..abs + phrase_lc.len() {
                if byte_idx < keep.len() {
                    keep[byte_idx] = false;
                }
            }
            start = abs + phrase_lc.len();
        }
    }

    // Rebuild the string by filtering bytes. The phrases we remove are
    // ASCII or whole multi-byte UTF-8 sequences (e.g. `©`), so the byte mask
    // is always aligned to UTF-8 char boundaries. We still validate with
    // `from_utf8` and fall back to the input if anything goes wrong.
    let filtered: Vec<u8> = input
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| if keep[i] { Some(b) } else { None })
        .collect();
    String::from_utf8(filtered).unwrap_or_else(|_| input.to_string())
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_was_space = true; // start `true` so leading whitespace is dropped
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_was_space {
                out.push(' ');
                prev_was_space = true;
            }
        } else {
            out.push(ch);
            prev_was_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// 3. Semantic chunking
// ---------------------------------------------------------------------------

/// Split `text` into chunks no longer than `max_len` *characters* (Unicode
/// scalar values, not bytes), preserving semantic boundaries.
///
/// The algorithm walks three levels of granularity, falling through only when
/// a unit overflows `max_len`:
///
/// 1. **Paragraphs** — split on one or more blank lines (`\n\n`).
/// 2. **Sentences** — split on `.`, `!`, `?` followed by whitespace.
/// 3. **Words** — split on whitespace, packing as many as fit per chunk.
/// 4. **Hard fallback** — if a single word is longer than `max_len`, slice it
///    on character boundaries.
///
/// Each returned chunk is trimmed and non-empty. Whitespace-only inputs and
/// `max_len == 0` both return an empty vector.
///
/// # Example
/// ```
/// use oxide_compress::chunk_text;
/// let chunks = chunk_text("Hello world. Goodbye world.", 15);
/// assert!(chunks.iter().all(|c| c.chars().count() <= 15));
/// ```
pub fn chunk_text(text: &str, max_len: usize) -> Vec<String> {
    if max_len == 0 || text.trim().is_empty() {
        return Vec::new();
    }

    let mut chunks: Vec<String> = Vec::new();

    for paragraph in split_paragraphs(text) {
        let para = paragraph.trim();
        if para.is_empty() {
            continue;
        }
        if para.chars().count() <= max_len {
            chunks.push(para.to_string());
            continue;
        }
        // Paragraph too large — drop down to sentences.
        for sentence in split_sentences(para) {
            let sentence = sentence.trim();
            if sentence.is_empty() {
                continue;
            }
            if sentence.chars().count() <= max_len {
                push_or_merge(&mut chunks, sentence, max_len);
                continue;
            }
            // Sentence still too large — pack words.
            for piece in pack_words(sentence, max_len) {
                push_or_merge(&mut chunks, &piece, max_len);
            }
        }
    }

    chunks
}

/// Append `piece` as a new chunk, or merge with the previous chunk if both fit
/// within `max_len`. Keeps chunk counts low on inputs that have many tiny
/// sentences.
fn push_or_merge(chunks: &mut Vec<String>, piece: &str, max_len: usize) {
    if let Some(last) = chunks.last_mut() {
        // `+ 1` accounts for the joining space.
        if last.chars().count() + 1 + piece.chars().count() <= max_len {
            last.push(' ');
            last.push_str(piece);
            return;
        }
    }
    chunks.push(piece.to_string());
}

fn split_paragraphs(text: &str) -> Vec<&str> {
    // A paragraph is anything separated by a blank line. We split on `\n\n`
    // which is sufficient for already-normalized input (scraped content fed
    // through `strip_metadata` is normalized to single spaces, so paragraph
    // breaks survive only when the caller preserved `\n\n`).
    text.split("\n\n").collect()
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        current.push(ch);
        if matches!(ch, '.' | '!' | '?') {
            if let Some(&next) = chars.peek() {
                if next.is_whitespace() {
                    out.push(std::mem::take(&mut current));
                }
            } else {
                out.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn pack_words(text: &str, max_len: usize) -> Vec<String> {
    let mut packed: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if word_len > max_len {
            // Flush whatever is accumulated, then hard-slice the giant word.
            if !current.is_empty() {
                packed.push(std::mem::take(&mut current));
            }
            packed.extend(hard_slice(word, max_len));
            continue;
        }
        let needed = if current.is_empty() {
            word_len
        } else {
            current.chars().count() + 1 + word_len
        };
        if needed > max_len {
            packed.push(std::mem::take(&mut current));
            current.push_str(word);
        } else {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        packed.push(current);
    }
    packed
}

fn hard_slice(text: &str, max_len: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut count = 0;
    for ch in text.chars() {
        buf.push(ch);
        count += 1;
        if count == max_len {
            out.push(std::mem::take(&mut buf));
            count = 0;
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

// ---------------------------------------------------------------------------
// 4. WASM bindings
// ---------------------------------------------------------------------------
//
// These wrappers exist only when compiling to a wasm target. They adapt the
// idiomatic-Rust signatures from above to types that cross the JavaScript ↔
// wasm ABI cleanly. The native unit tests target the Rust functions directly.

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = selectFields)]
/// JavaScript-facing `selectFields(jsonData, fields)`.
///
/// `fields` is a `Vec<String>` because `wasm-bindgen` cannot marshal `&[&str]`.
pub fn select_fields_wasm(json_data: &str, fields: Vec<String>) -> String {
    let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
    select_fields(json_data, &refs)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = stripMetadata)]
/// JavaScript-facing `stripMetadata(text)`.
pub fn strip_metadata_wasm(text: &str) -> String {
    strip_metadata(text)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = chunkText)]
/// JavaScript-facing `chunkText(text, maxLen)`.
pub fn chunk_text_wasm(text: &str, max_len: usize) -> Vec<String> {
    chunk_text(text, max_len)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- select_fields ----

    #[test]
    fn strip_metadata_drops_script_style_and_comments_with_their_text() {
        let html =
            "<p>Price: 42</p><script type=\"application/ld+json\">{\"a\": \"b > c\"}</script>\
                    <STYLE>.x > .y { color: red }</STYLE><!-- a > b --><p>Kept</p>";
        assert_eq!(strip_metadata(html), "Price: 42 Kept");
    }

    #[test]
    fn strip_metadata_keeps_lookalike_elements_and_handles_unclosed() {
        assert_eq!(
            strip_metadata("<scripture>Psalm</scripture> <styles>x</styles>"),
            "Psalm x"
        );
        // Unclosed elements and comments are not dropped to the end of the
        // input: plain text that mentions a tag must keep what follows.
        assert_eq!(
            strip_metadata("before <script>var a = 1;"),
            "before var a = 1;"
        );
        assert_eq!(
            strip_metadata("Put the <script> tag last. Then reload."),
            "Put the tag last. Then reload."
        );
        assert_eq!(
            strip_metadata("Avoid inline <style> blocks. Use the stylesheet."),
            "Avoid inline blocks. Use the stylesheet."
        );
        assert_eq!(
            strip_metadata("before <!-- never closed"),
            "before <!-- never closed"
        );
        // A tag-like `<` with no `>` anywhere after it is text.
        assert_eq!(strip_metadata("see <b and the rest"), "see <b and the rest");
        // A closing tag with no `>` does not count as a close.
        assert_eq!(strip_metadata("a <script>x</script"), "a x</script");
        assert_eq!(strip_metadata("a < b and <b>c</b>"), "a < b and c");
        assert_eq!(
            strip_metadata("naïve <style>p{}</style> café"),
            "naïve café"
        );
    }

    /// Input built so that each `<` used to trigger a search to the end of
    /// the input (no `>`, no closer, unknown names without a partner, a long
    /// whitespace run before the only `>`). About 1 MB each; must finish in
    /// well under a second even in a debug build.
    #[test]
    fn strip_metadata_is_linear_on_hostile_input() {
        const MB: usize = 1 << 20;
        let unique_names: String = (0..MB / 10).map(|i| format!("<n{i} ")).collect();
        let cases: Vec<(&str, String)> = vec![
            ("no >", "<a".repeat(MB / 2)),
            ("unknown names, no >", "<x ".repeat(MB / 3)),
            ("unclosed comments", "<!--".repeat(MB / 4)),
            ("unclosed scripts", "<script ".repeat(MB / 8)),
            ("unclosed styles", "<style>".repeat(MB / 7)),
            (
                "one far > after spaces",
                format!("{}{}>", "<x ".repeat(MB / 6), " ".repeat(MB / 2)),
            ),
            ("unique names, one >", format!("{unique_names}>")),
            (
                "unique closed names",
                (0..MB / 12).map(|i| format!("<m{i}>")).collect(),
            ),
            ("many =", format!("{}>", "<q a=".repeat(MB / 5))),
        ];
        for (what, input) in cases {
            let t = std::time::Instant::now();
            let _ = strip_metadata(&input);
            let took = t.elapsed();
            assert!(
                took < std::time::Duration::from_secs(2),
                "{what}: {took:?} for {} bytes",
                input.len()
            );
        }
        // Same answers as before on the shapes the hostile cases use.
        assert_eq!(strip_metadata("<a<a<a"), "<a<a<a");
        assert_eq!(strip_metadata("<x <x  />"), "");
        assert_eq!(strip_metadata("<x <y a=1>z"), "z");
        assert_eq!(strip_metadata("<n1 <n2>t</n2>"), "<n1 t");
        assert_eq!(strip_metadata("<!--<!-- x -->y"), "y");
        assert_eq!(strip_metadata("<script <script>x</script>y"), "y");
    }

    #[test]
    fn select_fields_keeps_only_listed_keys() {
        let input = r#"{"id":1,"name":"alice","secret":"hush","age":30}"#;
        let out = select_fields(input, &["id", "name"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["id"], json!(1));
        assert_eq!(v["name"], json!("alice"));
        assert!(v.get("secret").is_none());
        assert!(v.get("age").is_none());
    }

    #[test]
    fn select_fields_missing_keys_are_silently_skipped() {
        let input = r#"{"id":1}"#;
        let out = select_fields(input, &["id", "ghost"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["id"], json!(1));
        assert!(v.get("ghost").is_none());
    }

    #[test]
    fn select_fields_handles_array_of_objects() {
        let input = r#"[{"id":1,"x":"a"},{"id":2,"x":"b"}]"#;
        let out = select_fields(input, &["id"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v[0], json!({"id":1}));
        assert_eq!(v[1], json!({"id":2}));
    }

    #[test]
    fn select_fields_passes_through_invalid_json() {
        let input = "not json at all";
        assert_eq!(select_fields(input, &["id"]), "not json at all");
    }

    #[test]
    fn select_fields_passes_through_scalar_json() {
        assert_eq!(select_fields("42", &["id"]), "42");
        assert_eq!(select_fields("true", &["id"]), "true");
        assert_eq!(select_fields("\"hi\"", &["id"]), "\"hi\"");
    }

    // ---- strip_metadata ----

    #[test]
    fn strip_metadata_removes_html_tags() {
        let html = "<p>Hello <b>World</b></p>";
        assert_eq!(strip_metadata(html), "Hello World");
    }

    #[test]
    fn strip_metadata_decodes_common_entities() {
        let s = "Tom &amp; Jerry &nbsp; said &quot;hi&quot;";
        assert_eq!(strip_metadata(s), "Tom & Jerry said \"hi\"");
    }

    #[test]
    fn strip_metadata_removes_boilerplate_phrases() {
        let s = "Read more. Privacy Policy. All Rights Reserved.";
        let out = strip_metadata(s);
        let lc = out.to_lowercase();
        assert!(!lc.contains("privacy policy"));
        assert!(!lc.contains("all rights reserved"));
        assert!(out.contains("Read more"));
    }

    #[test]
    fn strip_metadata_collapses_whitespace() {
        let s = "  too\t\tmuch\n\n\nspace   here  ";
        assert_eq!(strip_metadata(s), "too much space here");
    }

    #[test]
    fn strip_metadata_keeps_unicode_intact() {
        let s = "<p>café — résumé</p>";
        assert_eq!(strip_metadata(s), "café — résumé");
    }

    #[test]
    fn strip_metadata_keeps_a_bare_less_than_sign() {
        // Before this was fixed, everything from `<` to the next `>` was
        // dropped, however far apart they were.
        let s = "Alert if p95 < 400 ms.\n\n> quoted line\n\n1 <2 and 3<= 4";
        assert_eq!(
            strip_metadata(s),
            "Alert if p95 < 400 ms. > quoted line 1 <2 and 3<= 4"
        );
        // Real tags, closing tags, comments and doctypes still go.
        let html = "<!DOCTYPE html><p>a</p><!-- x --><?xml version=\"1.0\"?>b";
        assert_eq!(strip_metadata(html), "a b");
    }

    #[test]
    fn strip_metadata_keeps_placeholders_that_are_not_tags() {
        assert_eq!(
            strip_metadata("kubectl rollout undo deployment/<service-name> -n payments"),
            "kubectl rollout undo deployment/<service-name> -n payments"
        );
        assert_eq!(
            strip_metadata("ssh <user>@<host> and Vec<String>"),
            "ssh <user>@<host> and Vec<String>"
        );
        assert_eq!(strip_metadata("</not-opened> x"), "</not-opened> x");
        // Custom elements in real HTML still go: closed, with attributes, or
        // self-closing.
        assert_eq!(
            strip_metadata("<my-card>Hi</my-card> <x-icon name=\"a\"> <x-br/> end"),
            "Hi end"
        );
        assert_eq!(strip_metadata("<SPAN>Up</SPAN>"), "Up");
        // A known element name stays a tag even without a partner.
        assert_eq!(strip_metadata("line<br>next"), "line next");
    }

    #[test]
    fn strip_metadata_decodes_escaped_entities_once() {
        assert_eq!(
            strip_metadata("Write &amp;lt; to show &lt;"),
            "Write &lt; to show <"
        );
    }

    // ---- chunk_text ----

    #[test]
    fn chunk_text_returns_empty_on_empty_input() {
        assert!(chunk_text("", 10).is_empty());
        assert!(chunk_text("   \n  ", 10).is_empty());
    }

    #[test]
    fn chunk_text_returns_empty_when_max_len_is_zero() {
        assert!(chunk_text("hello world", 0).is_empty());
    }

    #[test]
    fn chunk_text_respects_max_len() {
        let text = "First sentence. Second sentence. Third sentence. Fourth one.";
        let chunks = chunk_text(text, 20);
        for c in &chunks {
            assert!(
                c.chars().count() <= 20,
                "chunk too long ({}): {c:?}",
                c.chars().count()
            );
        }
        // Reassembled chunks contain everything (modulo whitespace
        // normalization at sentence boundaries).
        let joined: String = chunks.join(" ");
        assert!(joined.contains("First"));
        assert!(joined.contains("Fourth"));
    }

    #[test]
    fn chunk_text_prefers_paragraph_boundaries() {
        let text = "Para one.\n\nPara two.";
        let chunks = chunk_text(text, 100);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "Para one.");
        assert_eq!(chunks[1], "Para two.");
    }

    #[test]
    fn chunk_text_handles_oversized_word() {
        let word = "x".repeat(50);
        let text = format!("ok {word} done");
        let chunks = chunk_text(&text, 10);
        for c in &chunks {
            assert!(c.chars().count() <= 10, "chunk too long: {c:?}");
        }
        // All chars are preserved when reassembled.
        let total_x: usize = chunks.iter().map(|c| c.matches('x').count()).sum();
        assert_eq!(total_x, 50);
    }

    #[test]
    fn chunk_text_unicode_is_counted_by_chars_not_bytes() {
        // Each "é" is 2 bytes but 1 char. With max_len=4 we should get one
        // chunk of "café" not panic on a byte boundary.
        let chunks = chunk_text("café café", 4);
        for c in &chunks {
            assert!(c.chars().count() <= 4);
        }
    }
}
