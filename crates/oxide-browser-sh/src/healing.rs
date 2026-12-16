//! Self-healing strategies.
//!
//! When an action against the [`backend`](crate::backend) fails, the
//! [`session`](crate::session) layer captures contextual evidence (current
//! URL, accessibility tree, HTML, the original selector) and forwards it to a
//! [`HealingStrategy`]. The strategy responds with a [`HealingDecision`] —
//! either an alternative [`Selector`] to retry with, an instruction to give
//! up, or an alternative full action to execute.
//!
//! Two strategies ship today:
//!
//! * [`DefaultHealing`] — pure-Rust. Inspects the AX tree synthesized from
//!   the page's HTML, looks for the one element that shares tag and whole
//!   id / class words, or role and name, with the failing selector, and
//!   rewrites the selector for it. It gives up rather than guess between
//!   several.
//! * [`LlmStubHealing`] — a placeholder for the eventual
//!   `oxide-llm-orchestrator` integration. Captures the failure context and
//!   logs it for the future LLM client; in the meantime it delegates to
//!   [`DefaultHealing`] so end-to-end flows still make progress.

use async_trait::async_trait;
use scraper::Html;
use serde::{Deserialize, Serialize};

use crate::accessibility::{synthesize_for_element, AxNode, AxQuery, AxResolveError};
use crate::action::Selector;

/// What the healing strategy wants the session to do next.
#[derive(Debug, Clone)]
pub enum HealingDecision {
    /// Retry the same action against a new selector.
    Retry(Selector),
    /// Give up; the session will surface the original error.
    GiveUp,
}

/// Information handed to a healing strategy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealingContext {
    /// The action that was attempted (free-form descriptor for logs).
    pub action: String,
    /// The selector that failed.
    pub selector: Selector,
    /// The current URL.
    pub url: Option<String>,
    /// Raw HTML of the page at the moment of failure.
    pub html: String,
    /// Whether the backend was able to produce a screenshot. The bytes
    /// themselves are not embedded to keep contexts copy-cheap; an LLM-based
    /// strategy fetches them lazily.
    pub screenshot_available: bool,
    /// 1-based attempt counter (the original try is attempt 1).
    pub attempt: usize,
    /// Original failure message.
    pub error: String,
}

/// Healing strategies implement this trait.
///
/// Strategies are async because realistic implementations (LLM-driven
/// rewrites, remote heuristic services) need to issue I/O. Pure-Rust
/// strategies are still trivial to write — they simply `async fn`-await
/// nothing.
#[async_trait]
pub trait HealingStrategy: Send + Sync {
    /// Suggest a recovery for `ctx`.
    async fn heal(&self, ctx: &HealingContext) -> HealingDecision;

    /// Maximum number of attempts to make per action. Default: 3.
    fn max_attempts(&self) -> usize {
        3
    }

    /// Human-readable label used in logs / events.
    fn label(&self) -> &'static str {
        "unnamed"
    }
}

// ---------------------------------------------------------------------------
// DefaultHealing
// ---------------------------------------------------------------------------

/// Rule-based healing that uses the accessibility tree to rewrite selectors.
#[derive(Debug, Default, Clone)]
pub struct DefaultHealing {
    /// Override for `max_attempts`. `None` keeps the trait default (3).
    pub max_attempts: Option<usize>,
}

impl DefaultHealing {
    /// Build the strategy with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the maximum attempts cap.
    pub fn with_max_attempts(mut self, max: usize) -> Self {
        self.max_attempts = Some(max);
        self
    }
}

#[async_trait]
impl HealingStrategy for DefaultHealing {
    async fn heal(&self, ctx: &HealingContext) -> HealingDecision {
        if let Some(retry) = upgrade_via_scraper(&ctx.selector, &ctx.html)
            .or_else(|| upgrade_to_semantic(&ctx.selector, &ctx.html))
            .or_else(|| rewrite_css_hint(&ctx.selector, &AxNode::from_html(&ctx.html)))
        {
            HealingDecision::Retry(retry)
        } else {
            HealingDecision::GiveUp
        }
    }

    fn max_attempts(&self) -> usize {
        self.max_attempts.unwrap_or(3)
    }

    fn label(&self) -> &'static str {
        "default-rules"
    }
}

/// Re-resolve the failed CSS selector against the page via [`scraper`] and
/// translate the single matching element (if any) into a semantic role+name
/// selector. This is the most reliable heuristic — a CSS selector that
/// previously failed at the backend usually still matches the DOM snapshot,
/// at which point we can simply name the element semantically.
fn upgrade_via_scraper(failed: &Selector, html: &str) -> Option<Selector> {
    let Selector::Css(css) = failed else {
        return None;
    };
    let sel = scraper::Selector::parse(css).ok()?;
    let doc = Html::parse_document(html);
    let mut iter = doc.select(&sel);
    let el = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let node = synthesize_for_element(el)?;
    Some(Selector::Role {
        role: node.role,
        name: node.name,
    })
}

/// The last compound of a simple CSS selector (`form > button#go.primary`
/// gives tag `button`, id `go`, class `primary`).
#[derive(Debug, Default)]
struct CompoundTarget {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

impl CompoundTarget {
    /// Parse the last compound of `css`. `None` for selectors this heuristic
    /// does not understand (attributes, pseudo-classes, lists, escapes) and
    /// for a bare tag, which names no particular element.
    fn parse(css: &str) -> Option<Self> {
        if css
            .chars()
            .any(|c| matches!(c, '[' | ']' | ':' | '(' | ')' | ',' | '*' | '|' | '\\'))
        {
            return None;
        }
        let last = css
            .split(|c: char| c.is_whitespace() || matches!(c, '>' | '+' | '~'))
            .rfind(|part| !part.is_empty())?;
        let mut target = CompoundTarget::default();
        let mut rest = last;
        let ident_len = |s: &str| s.find(['.', '#']).unwrap_or(s.len());
        let tag_len = ident_len(rest);
        if tag_len > 0 {
            target.tag = Some(rest[..tag_len].to_string());
            rest = &rest[tag_len..];
        }
        while let Some(kind) = rest.chars().next() {
            rest = &rest[1..];
            let len = ident_len(rest);
            if len == 0 {
                return None;
            }
            let value = rest[..len].to_string();
            rest = &rest[len..];
            match kind {
                '#' if target.id.is_none() => target.id = Some(value),
                '.' => target.classes.push(value),
                _ => return None,
            }
        }
        if target.id.is_none() && target.classes.is_empty() {
            return None;
        }
        Some(target)
    }

    /// Does `el` fit: same tag (if one was given), and the id and every class
    /// found as whole words of the element's id and class tokens?
    fn fits(&self, el: scraper::ElementRef<'_>) -> bool {
        let v = el.value();
        if let Some(tag) = &self.tag {
            if !v.name().eq_ignore_ascii_case(tag) {
                return false;
            }
        }
        if let Some(id) = &self.id {
            if !v.attr("id").is_some_and(|have| has_words(have, id)) {
                return false;
            }
        }
        self.classes.iter().all(|class| {
            v.attr("class").is_some_and(|have| {
                have.split_ascii_whitespace()
                    .any(|token| has_words(token, class))
            })
        })
    }
}

/// Lower-case alphanumeric words of `s` (`submit-btn` → `submit`, `btn`).
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Do the words of `needle` appear, in order and next to each other, among
/// the words of `haystack`? `submit` is in `submit-btn`; `sub` is not.
fn has_words(haystack: &str, needle: &str) -> bool {
    let (hay, need) = (words(haystack), words(needle));
    !need.is_empty() && hay.windows(need.len()).any(|w| w == need.as_slice())
}

/// If the failed selector is a brittle CSS selector, look for the one
/// element that still fits it loosely and return a role+name selector for
/// it.
///
/// An element fits when it has the selector's tag (if it names one) and the
/// selector's id and classes appear as whole words of the element's own id
/// and class tokens of the same kind: `#submit` fits `id="submit-btn"`, but
/// `.btn` does not fit `id="submit-btn"` and `#sub` does not fit
/// `id="submit"`. Only elements with an accessibility role count, and
/// exactly one must fit.
fn upgrade_to_semantic(failed: &Selector, html: &str) -> Option<Selector> {
    let Selector::Css(css) = failed else {
        return None;
    };
    let target = CompoundTarget::parse(css)?;
    let doc = Html::parse_document(html);
    let mut candidates = doc
        .tree
        .root()
        .descendants()
        .filter_map(scraper::ElementRef::wrap)
        .filter(|el| target.fits(*el))
        .filter_map(synthesize_for_element);
    let node = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(Selector::Role {
        role: node.role,
        name: node.name,
    })
}

/// If the failed selector is semantic but mis-spelled / case-shifted, look
/// for the one AX node it names (same role, exact or else unique partial
/// name) and return its `css_hint`, a CSS selector for that element alone.
fn rewrite_css_hint(failed: &Selector, tree: &AxNode) -> Option<Selector> {
    let query = AxQuery::from_selector(failed)?;
    let node = query.find_in(tree)?;
    node.css_hint.clone().map(Selector::Css)
}

// ---------------------------------------------------------------------------
// Checks shared by the session and LLM-driven strategies
// ---------------------------------------------------------------------------

/// Is `el` a password field: `<input type="password">`, or an `autocomplete`
/// token for a password or a one-time code (`current-password`,
/// `new-password`, `one-time-code`)?
fn is_password_element(el: scraper::ElementRef<'_>) -> bool {
    let v = el.value();
    let typed_password = v.name().eq_ignore_ascii_case("input")
        && v.attr("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("password"));
    let autocomplete = v.attr("autocomplete").is_some_and(|a| {
        a.split_whitespace().any(|token| {
            ["current-password", "new-password", "one-time-code"]
                .iter()
                .any(|secret| token.eq_ignore_ascii_case(secret))
        })
    });
    typed_password || autocomplete
}

/// Elements of `doc` that `selector` points at, as far as an HTML snapshot
/// can tell, in document order and without duplicates.
///
/// Role and text selectors go through the synthesized accessibility tree and
/// the CSS hints of matching nodes. With `broad` every node whose name could
/// match counts (for safety checks that must see every possible target);
/// otherwise only the node the backends would act on, as
/// [`AxQuery::resolve`] picks it, and every equally good node when that pick
/// is ambiguous. XPath cannot be evaluated here and gives `None`; so does a
/// CSS selector that does not parse.
fn resolve_elements<'a>(
    selector: &Selector,
    html: &str,
    doc: &'a Html,
    broad: bool,
) -> Option<Vec<scraper::ElementRef<'a>>> {
    let css_matches = |css: &str| -> Option<Vec<scraper::ElementRef<'a>>> {
        let sel = scraper::Selector::parse(css).ok()?;
        Some(doc.select(&sel).collect())
    };
    match selector {
        Selector::Css(css) => css_matches(css),
        Selector::XPath(_) => None,
        Selector::Role { .. } | Selector::Text(_) => {
            let tree = AxNode::from_html(html);
            let query = AxQuery::from_selector(selector)?;
            let nodes = match query.resolve(&tree) {
                Ok(node) if !broad => vec![node],
                Err(AxResolveError::NotFound) if !broad => Vec::new(),
                _ => query.find_all_in(&tree),
            };
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for node in nodes {
                let Some(hint) = &node.css_hint else { continue };
                for el in css_matches(hint).unwrap_or_default() {
                    if seen.insert(el.id()) {
                        out.push(el);
                    }
                }
            }
            Some(out)
        }
    }
}

/// Does `selector` target a password field on the page in `html`?
///
/// True when any element the selector resolves to in the HTML snapshot is a
/// password field (`<input type="password">`, or `autocomplete` set to
/// `current-password`, `new-password` or `one-time-code`), and also when the
/// selector text itself names a password (`password`, `passwd`), because a
/// selector that failed often no longer matches the snapshot at all. The
/// text rule is deliberately broad: it also matches a "Forgot password?"
/// link, which is then not healed either. XPath selectors are only checked
/// by the text rule.
///
/// [`BrowserSession`](crate::session::BrowserSession) never heals such a
/// selector and never retries with one: typed text may be a secret, and a
/// healed selector could send it to the wrong field.
pub fn targets_password_field(selector: &Selector, html: &str) -> bool {
    let text = match selector {
        Selector::Role { role, name } => format!("{role} {}", name.as_deref().unwrap_or("")),
        Selector::Text(t) | Selector::Css(t) | Selector::XPath(t) => t.clone(),
    }
    .to_ascii_lowercase();
    if text.contains("password") || text.contains("passwd") {
        return true;
    }
    let doc = Html::parse_document(html);
    resolve_elements(selector, html, &doc, true)
        .is_some_and(|els| els.into_iter().any(is_password_element))
}

/// Role the failed selector was aimed at: its own role for a role selector,
/// otherwise the role of the one element it still matches in the snapshot.
/// `None` when that cannot be told (no match, several matches, XPath).
fn intended_role(failed: &Selector, html: &str, doc: &Html) -> Option<String> {
    if let Selector::Role { role, .. } = failed {
        return Some(role.clone());
    }
    match resolve_elements(failed, html, doc, false)?.as_slice() {
        [one] => synthesize_for_element(*one).map(|n| n.role),
        _ => None,
    }
}

/// Check a healed selector against the HTML snapshot before it is used.
///
/// * The healed selector must resolve to exactly one element.
/// * That element must have the same role as the original target: the
///   failed selector's role for a role selector, otherwise the role of the
///   one element the failed selector still matches in the snapshot. When the
///   failed selector matches nothing (the usual case for a stale CSS
///   selector) there is no role to compare and this check is skipped.
/// * The element must not be a password field ([`targets_password_field`]).
/// * XPath and unparsable CSS cannot be checked and are refused.
///
/// Returns why the selector was refused. This catches a model that names
/// some other element; it cannot prove the element is the one the caller
/// meant.
pub fn verify_healed_selector(
    failed: &Selector,
    healed: &Selector,
    html: &str,
) -> std::result::Result<(), String> {
    if targets_password_field(healed, html) {
        return Err("healed selector targets a password field".into());
    }
    let doc = Html::parse_document(html);
    let elements = resolve_elements(healed, html, &doc, false)
        .ok_or_else(|| "healed selector cannot be checked against the page".to_string())?;
    let [element] = elements.as_slice() else {
        return Err(format!(
            "healed selector resolves to {} elements, not exactly one",
            elements.len()
        ));
    };
    if let Some(want) = intended_role(failed, html, &doc) {
        let got = synthesize_for_element(*element).map(|n| n.role);
        if !got
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(&want))
        {
            return Err(format!(
                "healed selector points at role {:?}, the original target has role {want:?}",
                got.unwrap_or_else(|| "none".into())
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// LlmStubHealing
// ---------------------------------------------------------------------------

/// Placeholder strategy that simulates calling out to an LLM-driven
/// orchestrator.
///
/// Logs the [`HealingContext`] (so the future `oxide-llm-orchestrator`
/// integration has a working hand-off shape), then delegates the actual
/// decision to [`DefaultHealing`]. Once the orchestrator lands this struct
/// can route the context to it and unwrap the suggestion verbatim.
pub struct LlmStubHealing {
    inner: DefaultHealing,
}

impl LlmStubHealing {
    /// Build a stub backed by the default rule engine.
    pub fn new() -> Self {
        Self {
            inner: DefaultHealing::new(),
        }
    }
}

impl Default for LlmStubHealing {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HealingStrategy for LlmStubHealing {
    async fn heal(&self, ctx: &HealingContext) -> HealingDecision {
        tracing::info!(
            target: "oxide_browser_sh::llm",
            action = %ctx.action,
            selector = %ctx.selector.label(),
            url = ?ctx.url,
            attempt = ctx.attempt,
            error = %ctx.error,
            "LLM placeholder: would forward this context to oxide-llm-orchestrator"
        );
        self.inner.heal(ctx).await
    }

    fn max_attempts(&self) -> usize {
        self.inner.max_attempts()
    }

    fn label(&self) -> &'static str {
        "llm-stub"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML: &str = r#"<!doctype html>
        <html><body>
          <button id="cta" class="primary">Get started</button>
          <a id="learn-more" href="/docs">Learn more</a>
        </body></html>"#;

    fn ctx_for(selector: Selector) -> HealingContext {
        HealingContext {
            action: "click".into(),
            selector,
            url: Some("https://example.com".into()),
            html: HTML.into(),
            screenshot_available: false,
            attempt: 1,
            error: "element not found".into(),
        }
    }

    #[tokio::test]
    async fn default_upgrades_unique_css_to_role_name() {
        let dh = DefaultHealing::new();
        let decision = dh.heal(&ctx_for(Selector::css("#cta"))).await;
        match decision {
            HealingDecision::Retry(Selector::Role { role, name }) => {
                assert_eq!(role, "button");
                assert_eq!(name.as_deref(), Some("Get started"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn default_rewrites_role_to_css_hint() {
        let dh = DefaultHealing::new();
        let decision = dh
            .heal(&ctx_for(Selector::role_named("link", "Learn more")))
            .await;
        match decision {
            HealingDecision::Retry(Selector::Css(css)) => {
                assert_eq!(css, "#learn-more");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn default_gives_up_on_unrecognisable_selector() {
        let dh = DefaultHealing::new();
        let decision = dh
            .heal(&ctx_for(Selector::css(".no-such-thing-here")))
            .await;
        assert!(matches!(decision, HealingDecision::GiveUp));
    }

    const LOGIN: &str = r#"<form>
          <input id="user" name="user" aria-label="Email">
          <input id="pw" type="password" aria-label="Secret">
          <input id="pw2" class="newpw" autocomplete="new-password">
          <button id="go">Sign in</button>
          <button class="dup">A</button><button class="dup">B</button>
        </form>"#;

    #[test]
    fn password_fields_are_detected_by_dom_and_by_selector_text() {
        for sel in [
            Selector::css("#pw"),
            Selector::css("input.newpw"),
            Selector::role_named("textbox", "Secret"),
            Selector::text("Secret"),
            Selector::css("#gone-password-box"),
            Selector::XPath("//input[@name='passwd']".into()),
        ] {
            assert!(targets_password_field(&sel, LOGIN), "{sel:?}");
        }
        for sel in [
            Selector::css("#user"),
            Selector::role_named("button", "Sign in"),
            Selector::XPath("//button".into()),
        ] {
            assert!(!targets_password_field(&sel, LOGIN), "{sel:?}");
        }
    }

    #[test]
    fn healed_selector_must_be_unique_same_role_and_not_a_password() {
        let button = Selector::role_named("button", "Sign in");
        // Same role, unique: accepted, through css, role and text.
        for healed in [
            Selector::css("#go"),
            Selector::role_named("button", "Sign in"),
            Selector::text("Sign in"),
        ] {
            verify_healed_selector(&button, &healed, LOGIN).unwrap();
        }
        // Another role.
        let err = verify_healed_selector(&button, &Selector::css("#user"), LOGIN).unwrap_err();
        assert!(err.contains("role"), "{err}");
        // Not exactly one element.
        let css = Selector::css("#old");
        assert!(verify_healed_selector(&css, &Selector::css("button.dup"), LOGIN).is_err());
        assert!(verify_healed_selector(&css, &Selector::css("#nothing"), LOGIN).is_err());
        assert!(verify_healed_selector(&css, &Selector::role("button"), LOGIN).is_err());
        // A non-role failed selector only needs one element.
        verify_healed_selector(&css, &Selector::css("#user"), LOGIN).unwrap();
        // Password fields, XPath and bad CSS are refused.
        assert!(verify_healed_selector(&css, &Selector::css("#pw2"), LOGIN).is_err());
        assert!(verify_healed_selector(&css, &Selector::XPath("//button".into()), LOGIN).is_err());
        assert!(verify_healed_selector(&css, &Selector::css("##"), LOGIN).is_err());
    }

    #[test]
    fn healed_selector_keeps_the_role_of_a_stale_css_target_and_skips_otp_fields() {
        // The failed CSS selector still matches the button in the snapshot,
        // so the healed selector must be a button too.
        let failed = Selector::css("form > button#go");
        verify_healed_selector(&failed, &Selector::role_named("button", "Sign in"), LOGIN).unwrap();
        let err = verify_healed_selector(&failed, &Selector::css("#user"), LOGIN).unwrap_err();
        assert!(err.contains("role"), "{err}");
        // Elements without id or class get a structural hint that names them
        // alone, so "Delete" next to a plain "Save" checks out; two equally
        // good "Delete" buttons do not.
        let plain = "<button>Save</button><button>Delete</button>";
        verify_healed_selector(
            &Selector::css("#old"),
            &Selector::role_named("button", "Delete"),
            plain,
        )
        .unwrap();
        let twice = "<button>Delete</button><button>Delete</button>";
        assert!(verify_healed_selector(
            &Selector::css("#old"),
            &Selector::role_named("button", "Delete"),
            twice
        )
        .is_err());
        // One-time codes count as secrets too.
        let otp = r#"<input id="code" autocomplete="one-time-code" aria-label="Code">"#;
        assert!(targets_password_field(&Selector::css("#code"), otp));
        assert!(
            verify_healed_selector(&Selector::css("#old"), &Selector::css("#code"), otp).is_err()
        );
    }

    #[tokio::test]
    async fn dot_btn_does_not_heal_to_an_element_whose_id_merely_contains_btn() {
        let html = r#"<body><button id="submit-btn">Delete account</button>
            <a href="/home">Home</a></body>"#;
        let ctx = HealingContext {
            html: html.into(),
            ..ctx_for(Selector::css(".btn"))
        };
        let decision = DefaultHealing::new().heal(&ctx).await;
        assert!(matches!(decision, HealingDecision::GiveUp), "{decision:?}");
        // A whole word of the same kind (id) still heals; a part of a word,
        // or the word under another tag, does not.
        let heal = |css: &'static str| {
            let ctx = HealingContext {
                html: html.into(),
                ..ctx_for(Selector::css(css))
            };
            async move { DefaultHealing::new().heal(&ctx).await }
        };
        match heal("#submit").await {
            HealingDecision::Retry(Selector::Role { role, name }) => {
                assert_eq!(
                    (role.as_str(), name.as_deref()),
                    ("button", Some("Delete account"))
                );
            }
            other => panic!("{other:?}"),
        }
        for css in ["#sub", "a#submit", "button.submit", "#submit-btn-old"] {
            assert!(matches!(heal(css).await, HealingDecision::GiveUp), "{css}");
        }
    }

    #[tokio::test]
    async fn llm_stub_delegates_to_default() {
        let stub = LlmStubHealing::new();
        let decision = stub.heal(&ctx_for(Selector::css("#cta"))).await;
        assert!(matches!(decision, HealingDecision::Retry(_)));
        assert_eq!(stub.label(), "llm-stub");
    }
}
