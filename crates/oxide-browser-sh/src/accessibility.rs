//! Accessibility tree types + synthesis from raw HTML.
//!
//! When a backend exposes a real CDP `Accessibility.getFullAXTree` channel we
//! can deserialize directly into [`AxNode`]. When it does not (the mock
//! backend, or a backend that hasn't enabled the AX domain) we synthesize a
//! tree by walking the HTML and mapping tags / ARIA attributes to roles.
//!
//! The synthesized tree is intentionally lossy — it only knows about a
//! curated set of semantic tags — but it is the same shape callers see from
//! the real CDP path, which keeps the self-healing logic backend-agnostic.

use std::collections::HashMap;

use scraper::{ElementRef, Html, Node};
use serde::{Deserialize, Serialize};

use crate::action::Selector;
use crate::error::{BrowserError, Result};

/// A single node in the accessibility tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxNode {
    /// ARIA role (`button`, `link`, `heading`, …).
    pub role: String,
    /// Accessible name (visible text or `aria-label` / `alt`).
    pub name: Option<String>,
    /// Editable value, if any (input value, contenteditable text).
    pub value: Option<String>,
    /// Optional CSS selector that uniquely identifies this node on the source
    /// page. Used by the healing strategy to translate role queries back into
    /// targetable selectors.
    pub css_hint: Option<String>,
    /// Child nodes.
    pub children: Vec<AxNode>,
}

impl AxNode {
    /// An empty root for documents we cannot parse.
    pub fn empty_root() -> Self {
        Self {
            role: "WebArea".into(),
            name: None,
            value: None,
            css_hint: None,
            children: Vec::new(),
        }
    }

    /// Walk the tree pre-order, yielding a reference to every node.
    pub fn walk(&self) -> AxIter<'_> {
        AxIter { stack: vec![self] }
    }

    /// Render the tree as compact text, one node per line: role, quoted
    /// accessible name and CSS hint, indented by depth. Built for prompts, so
    /// it is far smaller than the page HTML.
    ///
    /// Node values are left out on purpose: an input's value can be a
    /// password or other typed secret. Names and hints are cut to 120
    /// characters each, and the whole text stops at `max_chars` characters
    /// (a final `…` line marks the cut).
    pub fn render_compact(&self, max_chars: usize) -> String {
        const FIELD_CHARS: usize = 120;
        fn clip(s: &str) -> String {
            let flat: String = s
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if flat.chars().count() > FIELD_CHARS {
                let mut cut: String = flat.chars().take(FIELD_CHARS).collect();
                cut.push('…');
                cut
            } else {
                flat
            }
        }
        let mut out = String::new();
        let mut used = 0usize;
        let mut stack: Vec<(&AxNode, usize)> = vec![(self, 0)];
        while let Some((node, depth)) = stack.pop() {
            let mut line = format!("{}- {}", "  ".repeat(depth.min(20)), clip(&node.role));
            if let Some(name) = &node.name {
                line.push_str(&format!(" {:?}", clip(name)));
            }
            if let Some(css) = &node.css_hint {
                line.push_str(&format!(" [css: {}]", clip(css)));
            }
            line.push('\n');
            let len = line.chars().count();
            if used + len > max_chars {
                out.push_str("…\n");
                break;
            }
            used += len;
            out.push_str(&line);
            for child in node.children.iter().rev() {
                stack.push((child, depth + 1));
            }
        }
        out
    }

    /// Synthesize an accessibility tree from a raw HTML document.
    pub fn from_html(html: &str) -> Self {
        let doc = Html::parse_document(html);
        let mut root = AxNode {
            role: "WebArea".into(),
            name: None,
            value: None,
            css_hint: Some("html".into()),
            children: Vec::new(),
        };
        let index = HintIndex::new(doc.root_element());
        for node in doc.tree.root().children() {
            if let Some(el) = ElementRef::wrap(node) {
                walk_element(el, &index, &mut root.children);
            }
        }
        root
    }
}

fn walk_element(el: ElementRef<'_>, index: &HintIndex, out: &mut Vec<AxNode>) {
    let tag = el.value().name();
    if matches!(tag, "script" | "style" | "head" | "meta" | "link") {
        return;
    }

    if let Some(node) = synthesize(el, Some(index)) {
        let mut node = node;
        for child in el.children() {
            if let Some(child_el) = ElementRef::wrap(child) {
                walk_element(child_el, index, &mut node.children);
            }
        }
        out.push(node);
    } else {
        // Container without a semantic role (div/span/section/…): inline its
        // children into the parent so the tree stays compact.
        for child in el.children() {
            if let Some(child_el) = ElementRef::wrap(child) {
                walk_element(child_el, index, out);
            }
        }
    }
}

/// Synthesize an [`AxNode`] for a single HTML element. Visible to the
/// healing strategies so they can translate a brittle CSS selector into a
/// semantic role+name selector for the matching element.
pub(crate) fn synthesize_for_element(el: ElementRef<'_>) -> Option<AxNode> {
    synthesize(el, None)
}

/// `index` describes `el`'s document; `None` builds one when the element
/// turns out to have a role.
fn synthesize(el: ElementRef<'_>, index: Option<&HintIndex>) -> Option<AxNode> {
    let tag = el.value().name();
    let attrs = el.value();
    let text = collect_text(el);
    let aria_role = attrs.attr("role").map(|s| s.to_string());
    let aria_label = attrs.attr("aria-label").map(|s| s.to_string());

    let (role, name, value) = match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => ("heading".to_string(), Some(text), None),
        "a" if attrs.attr("href").is_some() => ("link".to_string(), Some(text), None),
        "button" => ("button".to_string(), Some(text), None),
        "input" => match attrs.attr("type").unwrap_or("text") {
            "button" | "submit" | "reset" => (
                "button".to_string(),
                Some(
                    attrs
                        .attr("value")
                        .map(|s| s.to_string())
                        .unwrap_or_default(),
                ),
                None,
            ),
            "checkbox" => (
                "checkbox".to_string(),
                attrs.attr("name").map(|s| s.to_string()),
                None,
            ),
            "radio" => (
                "radio".to_string(),
                attrs.attr("name").map(|s| s.to_string()),
                None,
            ),
            _ => (
                "textbox".to_string(),
                attrs
                    .attr("aria-label")
                    .or_else(|| attrs.attr("placeholder"))
                    .or_else(|| attrs.attr("name"))
                    .map(|s| s.to_string()),
                attrs.attr("value").map(|s| s.to_string()),
            ),
        },
        "textarea" => (
            "textbox".to_string(),
            attrs
                .attr("aria-label")
                .or_else(|| attrs.attr("placeholder"))
                .or_else(|| attrs.attr("name"))
                .map(|s| s.to_string()),
            Some(text),
        ),
        "img" => (
            "img".to_string(),
            attrs.attr("alt").map(|s| s.to_string()),
            None,
        ),
        "nav" => ("navigation".to_string(), aria_label.clone(), None),
        "main" => ("main".to_string(), aria_label.clone(), None),
        "form" => ("form".to_string(), aria_label.clone(), None),
        "ul" | "ol" => ("list".to_string(), None, None),
        "li" => ("listitem".to_string(), Some(text), None),
        "table" => ("table".to_string(), aria_label.clone(), None),
        "p" => ("paragraph".to_string(), Some(text), None),
        // Honour an explicit ARIA role override even on otherwise-unknown
        // elements (e.g. `<div role="dialog">`).
        _ if aria_role.is_some() => (aria_role.clone().unwrap(), aria_label.or(Some(text)), None),
        _ => return None,
    };

    let role = aria_role.unwrap_or(role);
    // `aria-label` wins over text content for every role, as in the
    // accessible-name rules browsers follow (`<button aria-label="Close">×`).
    let name = attrs
        .attr("aria-label")
        .map(str::to_string)
        .into_iter()
        .chain(name)
        .map(|n| n.trim().to_string())
        .find(|n| !n.is_empty());
    let css_hint = match index {
        Some(index) => build_css_hint(el, index),
        None => {
            let root = el
                .ancestors()
                .filter_map(ElementRef::wrap)
                .last()
                .unwrap_or(el);
            build_css_hint(el, &HintIndex::new(root))
        }
    };

    Some(AxNode {
        role,
        name,
        value,
        css_hint,
        children: Vec::new(),
    })
}

fn collect_text(el: ElementRef<'_>) -> String {
    let mut buf = String::new();
    for node in el.descendants() {
        if let Node::Text(t) = node.value() {
            buf.push_str(t);
            buf.push(' ');
        }
    }
    buf.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Attribute kinds a CSS hint may use, besides the element's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HintAttr {
    Id,
    Name,
    Class,
    Href,
    Type,
}

/// Per-document counts behind [`build_css_hint`], built in one pass so a
/// page's hints cost linear rather than quadratic time.
struct HintIndex {
    /// How many elements carry each (kind, tag, value). Tag and value are
    /// ASCII-lower-cased; the tag is empty for ids, which ignore it.
    counts: HashMap<(HintAttr, String, String), usize>,
    /// For every element below the root, keyed by [`element_key`]: its
    /// 1-based position among the parent's child elements of the same tag,
    /// and how many such children there are.
    positions: HashMap<usize, (usize, usize)>,
}

/// Identity of an element within its (borrowed, unchanging) document: the
/// address of its data in the tree.
fn element_key(el: ElementRef<'_>) -> usize {
    std::ptr::from_ref(el.value()) as usize
}

impl HintIndex {
    /// Index the document whose root element is `root`.
    fn new(root: ElementRef<'_>) -> Self {
        let mut counts = HashMap::new();
        let mut positions = HashMap::new();
        for el in root.descendent_elements() {
            let mut by_tag: HashMap<&str, Vec<usize>> = HashMap::new();
            for child in el.child_elements() {
                by_tag
                    .entry(child.value().name())
                    .or_default()
                    .push(element_key(child));
            }
            for keys in by_tag.values() {
                for (i, key) in keys.iter().enumerate() {
                    positions.insert(*key, (i + 1, keys.len()));
                }
            }
            let v = el.value();
            let tag = v.name().to_ascii_lowercase();
            let mut keys = Vec::new();
            if let Some(id) = v.attr("id").filter(|id| !id.is_empty()) {
                keys.push((HintAttr::Id, String::new(), id.to_ascii_lowercase()));
            }
            for (kind, attr) in [
                (HintAttr::Name, "name"),
                (HintAttr::Href, "href"),
                (HintAttr::Type, "type"),
            ] {
                if let Some(val) = v.attr(attr) {
                    keys.push((kind, tag.clone(), val.to_ascii_lowercase()));
                }
            }
            if let Some(class) = v.attr("class") {
                let mut tokens: Vec<String> = class
                    .split_ascii_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect();
                tokens.sort();
                tokens.dedup();
                for token in tokens {
                    keys.push((HintAttr::Class, tag.clone(), token));
                }
            }
            for key in keys {
                *counts.entry(key).or_insert(0) += 1;
            }
        }
        Self { counts, positions }
    }

    /// Does exactly one element carry this (kind, tag, value)?
    fn unique(&self, kind: HintAttr, tag: &str, value: &str) -> bool {
        let key = (kind, tag.to_ascii_lowercase(), value.to_ascii_lowercase());
        self.counts.get(&key) == Some(&1)
    }
}

/// Build a CSS selector that matches `el` and nothing else in its document.
///
/// Tries, in order: `#id`, `tag[name="…"]`, `tag.class` (each class token),
/// `tag[href="…"]` and `tag[type="…"]`, keeping the first that no other
/// element of the document shares. Values are compared without regard to
/// ASCII case, because selectors match ids and classes that way in quirks
/// mode and some attribute values (`type`) that way always; this only makes
/// the check stricter. When none is unique, the hint is a structural path
/// from the root (`:root > body > div:nth-of-type(2) > button`), which is.
/// Identifiers are escaped as `CSS.escape` does and attribute values are
/// quoted, so ids such as `1st:btn` still give valid CSS.
fn build_css_hint(el: ElementRef<'_>, index: &HintIndex) -> Option<String> {
    let v = el.value();
    let tag = v.name();
    let tag_css = css_escape_ident(tag);
    if let Some(id) = v.attr("id").filter(|id| !id.is_empty()) {
        if index.unique(HintAttr::Id, "", id) {
            return Some(format!("#{}", css_escape_ident(id)));
        }
    }
    if let Some(val) = v.attr("name") {
        if index.unique(HintAttr::Name, tag, val) {
            return Some(format!("{tag_css}[name={}]", css_string(val)));
        }
    }
    if let Some(class) = v.attr("class") {
        for token in class.split_ascii_whitespace() {
            if index.unique(HintAttr::Class, tag, token) {
                return Some(format!("{tag_css}.{}", css_escape_ident(token)));
            }
        }
    }
    for (kind, attr) in [(HintAttr::Href, "href"), (HintAttr::Type, "type")] {
        if let Some(val) = v.attr(attr) {
            if index.unique(kind, tag, val) {
                return Some(format!("{tag_css}[{attr}={}]", css_string(val)));
            }
        }
    }
    Some(structural_path(el, index))
}

/// `:root > body > … > tag:nth-of-type(n)` path to `el`. The position is only
/// written where a parent has more than one child element of that tag.
fn structural_path(el: ElementRef<'_>, index: &HintIndex) -> String {
    let mut segments = Vec::new();
    let mut current = Some(el);
    while let Some(e) = current {
        let parent = e.parent().and_then(ElementRef::wrap);
        if parent.is_none() {
            segments.push(":root".to_string());
            break;
        }
        let mut segment = css_escape_ident(e.value().name());
        if let Some(&(position, count)) = index.positions.get(&element_key(e)) {
            if count > 1 {
                segment.push_str(&format!(":nth-of-type({position})"));
            }
        }
        segments.push(segment);
        current = parent;
    }
    segments.reverse();
    segments.join(" > ")
}

/// Escape `s` for use as a CSS identifier, following the CSSOM
/// `CSS.escape()` algorithm.
pub(crate) fn css_escape_ident(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars == ['-'] {
        return "\\-".to_string();
    }
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        let leading_digit = c.is_ascii_digit() && (i == 0 || (i == 1 && chars[0] == '-'));
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => out.push_str(&format!("\\{:x} ", c as u32)),
            _ if leading_digit => out.push_str(&format!("\\{:x} ", c as u32)),
            _ if c as u32 >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() => {
                out.push(c)
            }
            _ => {
                out.push('\\');
                out.push(c);
            }
        }
    }
    out
}

/// Quote `s` as a CSS string for an attribute selector value.
fn css_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\{:x} ", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Resolve a role or text selector to the CSS hint of the one element it
/// names in `html`, the way the Chromium backend and the mock act on it.
///
/// Errors with [`BrowserError::NotFound`] when nothing matches (or the
/// selector is CSS / XPath) and [`BrowserError::AmbiguousSelector`] when
/// several elements match equally well; see [`AxQuery::resolve`].
pub(crate) fn resolve_semantic_css(selector: &Selector, html: &str) -> Result<String> {
    let not_found = || BrowserError::NotFound(selector.clone());
    let query = AxQuery::from_selector(selector).ok_or_else(not_found)?;
    let tree = AxNode::from_html(html);
    let node = query.resolve(&tree).map_err(|err| match err {
        AxResolveError::NotFound => not_found(),
        AxResolveError::Ambiguous(matches) => BrowserError::AmbiguousSelector {
            selector: selector.clone(),
            matches,
        },
    })?;
    node.css_hint.clone().ok_or_else(not_found)
}

/// Pre-order iterator over the accessibility tree.
pub struct AxIter<'a> {
    stack: Vec<&'a AxNode>,
}

impl<'a> Iterator for AxIter<'a> {
    type Item = &'a AxNode;
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.stack.pop()?;
        // Push children in reverse so the iteration order is parent → first
        // child → grandchild …
        for child in node.children.iter().rev() {
            self.stack.push(child);
        }
        Some(node)
    }
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

/// Why [`AxQuery::resolve`] could not pick a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxResolveError {
    /// No node matches.
    NotFound,
    /// This many nodes match equally well.
    Ambiguous(usize),
}

/// How well a node's accessible name fits a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Same name, ignoring case and runs of whitespace (or the query has no
    /// name).
    Exact,
    /// The name contains the wanted one.
    Partial,
}

/// Lower-case `s` and collapse runs of whitespace to one space.
fn normalize_name(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A pre-compiled query over an accessibility tree.
#[derive(Debug, Clone)]
pub enum AxQuery {
    /// Match by role and optional accessible name.
    Role {
        /// ARIA role.
        role: String,
        /// Optional accessible name, case-insensitive. An exact name wins
        /// over names that only contain it; see [`AxQuery::resolve`].
        name: Option<String>,
    },
    /// Match by accessible name only.
    Text(String),
}

impl AxQuery {
    /// Build a query from a [`Selector`], if the selector has a semantic
    /// representation. CSS / XPath selectors have no AX equivalent and return
    /// `None`.
    pub fn from_selector(sel: &Selector) -> Option<Self> {
        match sel {
            Selector::Role { role, name } => Some(AxQuery::Role {
                role: role.clone(),
                name: name.clone(),
            }),
            Selector::Text(t) => Some(AxQuery::Text(t.clone())),
            _ => None,
        }
    }

    /// The one node in `tree` the query names, or `None` when it names no
    /// node or several; [`resolve`](AxQuery::resolve) tells which.
    pub fn find_in<'a>(&self, tree: &'a AxNode) -> Option<&'a AxNode> {
        self.resolve(tree).ok()
    }

    /// Pick the one node in `tree` the query names.
    ///
    /// Names are compared without regard to case or runs of whitespace. Nodes
    /// whose name equals the wanted name win; only when there are none do
    /// nodes whose name merely contains it count. Either way exactly one node
    /// must be left, otherwise the result is
    /// [`AxResolveError::Ambiguous`]: two "Edit" buttons, or two buttons
    /// that both contain "edit", are never settled by document order. A node
    /// that matches only because a descendant gives it the same name (a list
    /// item around its link) yields to that descendant.
    pub fn resolve<'a>(&self, tree: &'a AxNode) -> std::result::Result<&'a AxNode, AxResolveError> {
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        self.collect(tree, &mut exact, &mut partial);
        let pick = if exact.is_empty() { partial } else { exact };
        match pick.as_slice() {
            [] => Err(AxResolveError::NotFound),
            [one] => Ok(one),
            many => Err(AxResolveError::Ambiguous(many.len())),
        }
    }

    /// Every node in `tree` the query could match, exact or partial, in
    /// document order. Broad on purpose: safety checks use it to see every
    /// element a selector might reach.
    pub fn find_all_in<'a>(&self, tree: &'a AxNode) -> Vec<&'a AxNode> {
        tree.walk().filter(|n| self.fit(n).is_some()).collect()
    }

    /// Gather the innermost exact and partial matches under `node`, in
    /// document order. Returns whether the subtree holds an exact and a
    /// partial match.
    fn collect<'a>(
        &self,
        node: &'a AxNode,
        exact: &mut Vec<&'a AxNode>,
        partial: &mut Vec<&'a AxNode>,
    ) -> (bool, bool) {
        let (at_exact, at_partial) = (exact.len(), partial.len());
        let mut below = (false, false);
        for child in &node.children {
            let (e, p) = self.collect(child, exact, partial);
            below.0 |= e;
            below.1 |= p;
        }
        let fit = self.fit(node);
        match fit {
            Some(Fit::Exact) if !below.0 => exact.insert(at_exact, node),
            Some(Fit::Partial) if !below.1 => partial.insert(at_partial, node),
            _ => {}
        }
        (
            below.0 || fit == Some(Fit::Exact),
            below.1 || fit == Some(Fit::Partial),
        )
    }

    fn fit(&self, node: &AxNode) -> Option<Fit> {
        let want = match self {
            AxQuery::Role { role, name } => {
                if !node.role.eq_ignore_ascii_case(role) {
                    return None;
                }
                match name {
                    None => return Some(Fit::Exact),
                    Some(want) => want,
                }
            }
            AxQuery::Text(t) => t,
        };
        let have = normalize_name(node.name.as_deref()?);
        let want = normalize_name(want);
        if have == want {
            Some(Fit::Exact)
        } else if have.contains(&want) {
            Some(Fit::Partial)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML: &str = r#"<!doctype html>
        <html><body>
          <h1>Welcome</h1>
          <nav aria-label="Primary"><a href="/about">About us</a></nav>
          <form>
            <label for="email">Email</label>
            <input id="email" type="email" name="email" placeholder="you@example.com">
            <button id="submit">Sign up</button>
          </form>
        </body></html>"#;

    #[test]
    fn aria_label_wins_over_text_content() {
        let tree = AxNode::from_html(
            r#"<button id="x" aria-label="Close dialog">×</button><button id="y">Save</button>"#,
        );
        let by_label = AxQuery::from_selector(&Selector::Role {
            role: "button".into(),
            name: Some("Close dialog".into()),
        })
        .unwrap();
        assert_eq!(
            by_label.find_in(&tree).and_then(|n| n.css_hint.as_deref()),
            Some("#x")
        );
        let by_text = AxQuery::from_selector(&Selector::Role {
            role: "button".into(),
            name: Some("Save".into()),
        })
        .unwrap();
        assert_eq!(
            by_text.find_in(&tree).and_then(|n| n.css_hint.as_deref()),
            Some("#y")
        );
    }

    #[test]
    fn compact_rendering_lists_roles_names_and_hints_but_no_values() {
        let tree = AxNode::from_html(
            r#"<h1>Welcome</h1><input id="pw" type="password" aria-label="Password" value="hunter2">
               <button id="go">Go</button>"#,
        );
        let text = tree.render_compact(10_000);
        assert!(text.starts_with("- WebArea [css: html]\n"), "{text}");
        assert!(text.contains("  - heading \"Welcome\""));
        assert!(text.contains("  - button \"Go\" [css: #go]"));
        assert!(text.contains("textbox \"Password\" [css: #pw]"));
        assert!(!text.contains("hunter2"), "values never appear");
        // The budget is respected and the cut is marked.
        let short = tree.render_compact(30);
        assert!(short.chars().count() <= 32, "{short}");
        assert!(short.ends_with("…\n"));
    }

    #[test]
    fn synthesizes_basic_roles() {
        let tree = AxNode::from_html(HTML);
        let roles: Vec<_> = tree.walk().map(|n| n.role.as_str()).collect();
        assert!(roles.contains(&"heading"));
        assert!(roles.contains(&"navigation"));
        assert!(roles.contains(&"link"));
        assert!(roles.contains(&"button"));
        assert!(roles.contains(&"textbox"));
    }

    #[test]
    fn query_finds_button_by_name() {
        let tree = AxNode::from_html(HTML);
        let q = AxQuery::Role {
            role: "button".into(),
            name: Some("sign up".into()),
        };
        let n = q.find_in(&tree).expect("found");
        assert_eq!(n.css_hint.as_deref(), Some("#submit"));
    }

    /// Elements of `html` that `css` selects, parsed by `scraper` (the
    /// selector must be valid CSS).
    fn select_texts(html: &str, css: &str) -> Vec<String> {
        let sel = scraper::Selector::parse(css)
            .unwrap_or_else(|e| panic!("hint {css:?} is not valid CSS: {e:?}"));
        Html::parse_document(html)
            .select(&sel)
            .map(|el| el.text().collect::<String>().trim().to_string())
            .collect()
    }

    #[test]
    fn delete_button_next_to_a_plain_save_button_never_resolves_to_save() {
        let html = "<body><button>Save</button><button>Delete</button></body>";
        match resolve_semantic_css(&Selector::role_named("button", "Delete"), html) {
            Ok(css) => assert_eq!(select_texts(html, &css), vec!["Delete"], "hint {css:?}"),
            Err(err) => assert!(
                matches!(err, crate::error::BrowserError::AmbiguousSelector { .. }),
                "{err}"
            ),
        }
    }

    #[test]
    fn exact_name_beats_a_longer_name_that_contains_it() {
        let html = "<body><button>Delete all</button><button>Delete</button></body>";
        for name in ["Delete", "  delete ", "DELETE"] {
            let css = resolve_semantic_css(&Selector::role_named("button", name), html)
                .expect("exact match resolves");
            assert_eq!(
                select_texts(html, &css),
                vec!["Delete"],
                "{name:?} gave {css:?}"
            );
        }
        // A substring alone still resolves when it names exactly one element.
        let css = resolve_semantic_css(&Selector::role_named("button", "all"), html).unwrap();
        assert_eq!(select_texts(html, &css), vec!["Delete all"]);
    }

    #[test]
    fn identical_names_are_an_ambiguity_error() {
        let html =
            "<body><ul><li><button>Edit</button></li><li><button>Edit</button></li></ul></body>";
        let err = resolve_semantic_css(&Selector::role_named("button", "Edit"), html).unwrap_err();
        assert!(
            matches!(
                err,
                crate::error::BrowserError::AmbiguousSelector { matches: 2, .. }
            ),
            "{err}"
        );
        // Two substring candidates are ambiguous too, not "the first".
        let html = "<body><button>Edit name</button><button>Edit email</button></body>";
        let err = resolve_semantic_css(&Selector::role_named("button", "edit"), html).unwrap_err();
        assert!(
            matches!(err, crate::error::BrowserError::AmbiguousSelector { .. }),
            "{err}"
        );
    }

    #[test]
    fn ids_that_are_not_css_identifiers_give_a_valid_unique_selector() {
        let html = r#"<body><button id="1st:btn">Go</button><button>Stop</button>
            <a class="a.b" href="/x">Next</a><a class="a.b" href="/y">Prev</a></body>"#;
        let css = resolve_semantic_css(&Selector::role_named("button", "Go"), html).unwrap();
        assert_eq!(select_texts(html, &css), vec!["Go"], "hint {css:?}");
        let sel = scraper::Selector::parse(&css).unwrap();
        let doc = Html::parse_document(html);
        let el = doc.select(&sel).next().unwrap();
        assert_eq!(el.value().attr("id"), Some("1st:btn"));
        // Every hint in the tree is valid CSS that selects exactly its node.
        let tree = AxNode::from_html(html);
        for node in tree.walk() {
            let hint = node.css_hint.as_deref().unwrap();
            let count = Html::parse_document(html)
                .select(&scraper::Selector::parse(hint).unwrap())
                .count();
            assert_eq!(count, 1, "{hint:?} for {:?}", node.name);
        }
    }

    #[test]
    fn query_falls_back_to_text() {
        let tree = AxNode::from_html(HTML);
        let q = AxQuery::Text("about us".into());
        let n = q.find_in(&tree).expect("found");
        assert_eq!(n.role, "link");
    }
}
