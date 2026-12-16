//! High-level browser session with self-healing.
//!
//! [`BrowserSession`] is the API agents talk to. It holds a [`BrowserBackend`]
//! plus a [`HealingStrategy`] and provides ergonomic, healing-aware versions
//! of every primitive action ([`navigate`](BrowserSession::navigate),
//! [`click`](BrowserSession::click),
//! [`input`](BrowserSession::input),
//! [`scroll`](BrowserSession::scroll)).
//!
//! Every action is recorded into [`SessionStats`] so callers can audit what
//! actually happened on the page — including healing attempts.

use std::sync::Arc;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::action::{ScrollDirection, Selector};
use crate::backend::BrowserBackend;
use crate::error::{BrowserError, Result};
use crate::healing::{
    targets_password_field, verify_healed_selector, DefaultHealing, HealingContext,
    HealingDecision, HealingStrategy,
};
use crate::netguard::{non_public_reason, HostResolver, SystemResolver};

/// Record of a single action attempted by a [`BrowserSession`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionRecord {
    /// Free-form name of the action (`navigate`, `click`, `input`, `scroll`).
    pub action: String,
    /// Selector involved, if any.
    pub selector: Option<Selector>,
    /// Whether the final attempt succeeded.
    pub ok: bool,
    /// Number of attempts (1 + number of healing iterations).
    pub attempts: usize,
}

/// Aggregate counters maintained by a [`BrowserSession`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStats {
    /// Every action attempted, in the order they happened.
    pub history: Vec<ActionRecord>,
    /// Total number of healing retries actually executed.
    pub healing_retries: usize,
}

/// Healing-aware session wrapper.
pub struct BrowserSession {
    backend: Arc<dyn BrowserBackend>,
    healing: Arc<dyn HealingStrategy>,
    stats: Mutex<SessionStats>,
    /// Lower-case URL schemes [`BrowserSession::navigate`] accepts.
    allowed_schemes: Vec<String>,
    /// Whether `navigate` may open private, loopback and other non-public
    /// hosts.
    private_hosts_allowed: bool,
    /// Resolves host names for the non-public host check.
    resolver: Arc<dyn HostResolver>,
}

/// URL schemes a session navigates to unless more are allowed with
/// [`BrowserSession::with_allowed_schemes`].
pub const DEFAULT_ALLOWED_SCHEMES: &[&str] = &["http", "https"];

impl BrowserSession {
    /// Build a session around an explicit healing strategy.
    pub fn new(backend: Arc<dyn BrowserBackend>, healing: Arc<dyn HealingStrategy>) -> Self {
        Self {
            backend,
            healing,
            stats: Mutex::new(SessionStats::default()),
            allowed_schemes: DEFAULT_ALLOWED_SCHEMES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            private_hosts_allowed: false,
            resolver: Arc::new(SystemResolver),
        }
    }

    /// Allow [`navigate`](BrowserSession::navigate) to open private,
    /// loopback, link-local and other non-public hosts (`localhost`,
    /// `127.0.0.1`, `10.x`, `192.168.x`, `169.254.169.254`, `[::1]`, names
    /// that resolve to them, ...).
    ///
    /// Off by default: the URL usually comes from a model or from the message
    /// bus, and a browser on the owner's machine could otherwise reach local
    /// services and cloud metadata endpoints. Turn it on for sessions that
    /// test a local server. See [`crate::netguard`] for what is and is not
    /// checked.
    #[must_use]
    pub fn with_private_hosts_allowed(mut self, allowed: bool) -> Self {
        self.private_hosts_allowed = allowed;
        self
    }

    /// Replace the resolver used for the non-public host check (the system
    /// resolver by default). Useful in tests, or to share a resolver
    /// configuration with the browser.
    #[must_use]
    pub fn with_host_resolver(mut self, resolver: Arc<dyn HostResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Allow [`navigate`](BrowserSession::navigate) to open extra URL schemes
    /// (for example `file` or `about`) on top of `http` and `https`.
    ///
    /// Off by default on purpose: the URL usually comes from a model or from
    /// the message bus, and `file://` plus `extract` would read local files.
    /// Only opt in for sessions whose URLs you control.
    #[must_use]
    pub fn with_allowed_schemes<I, S>(mut self, schemes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for scheme in schemes {
            let scheme = scheme.into().trim_end_matches(':').to_ascii_lowercase();
            if !scheme.is_empty() && !self.allowed_schemes.contains(&scheme) {
                self.allowed_schemes.push(scheme);
            }
        }
        self
    }

    /// Check `url` against the session's scheme allow-list.
    fn check_url(&self, url: &str) -> Result<()> {
        let reject = |message: String| {
            Err(BrowserError::Navigation {
                url: url.chars().take(200).collect(),
                message,
            })
        };
        // Browsers strip tabs and newlines inside a URL and trim spaces around
        // it, so `fi\nle:` or ` file:` would still load. Refuse them outright.
        if url.chars().any(|c| c.is_control()) || url != url.trim() {
            return reject("URL has control characters or surrounding whitespace".into());
        }
        let scheme = match url.split_once(':') {
            Some((scheme, _))
                if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
            {
                scheme.to_ascii_lowercase()
            }
            _ => {
                return reject(
                    "URL has no scheme; an absolute http:// or https:// URL is required".into(),
                )
            }
        };
        if !self.allowed_schemes.contains(&scheme) {
            return reject(format!(
                "URL scheme `{scheme}` is not allowed (allowed: {}); opt in with \
                 BrowserSession::with_allowed_schemes",
                self.allowed_schemes.join(", ")
            ));
        }
        if matches!(scheme.as_str(), "http" | "https") && !url[scheme.len() + 1..].starts_with("//")
        {
            return reject("http(s) URL must start with `scheme://`".into());
        }
        Ok(())
    }

    /// Refuse `url` if it points at a non-public host, unless private hosts
    /// were allowed. `file` URLs are governed by the scheme opt-in alone.
    async fn check_host(&self, url: &str) -> Result<()> {
        if self.private_hosts_allowed {
            return Ok(());
        }
        let Ok(parsed) = url::Url::parse(url) else {
            // The scheme check already passed; a URL the parser rejects has
            // no host we could check, and the browser will not load it.
            return Ok(());
        };
        if parsed.scheme() == "file" {
            return Ok(());
        }
        match non_public_reason(&parsed, &*self.resolver).await {
            None => Ok(()),
            Some(reason) => Err(BrowserError::Navigation {
                url: url.chars().take(200).collect(),
                message: format!(
                    "{reason}; opt in with BrowserSession::with_private_hosts_allowed"
                ),
            }),
        }
    }

    /// Navigate, then check where the page ended up: a public URL can
    /// redirect to a private host.
    async fn checked_navigate(&self, url: &str) -> Result<()> {
        self.check_url(url)?;
        self.check_host(url).await?;
        self.backend.navigate(url).await?;
        if self.private_hosts_allowed {
            return Ok(());
        }
        let Ok(final_url) = self.backend.url().await else {
            return Ok(());
        };
        if final_url == url {
            return Ok(());
        }
        if let Err(err) = self.check_host(&final_url).await {
            // Do not leave the private page loaded for `extract` to read.
            let _ = self.backend.navigate("about:blank").await;
            let message = match err {
                BrowserError::Navigation { message, .. } => {
                    format!("redirected to a refused host: {message}")
                }
                other => other.to_string(),
            };
            return Err(BrowserError::Navigation {
                url: final_url.chars().take(200).collect(),
                message,
            });
        }
        Ok(())
    }

    /// Build a session with the rule-based [`DefaultHealing`] strategy.
    pub fn with_default_healing(backend: Arc<dyn BrowserBackend>) -> Self {
        Self::new(backend, Arc::new(DefaultHealing::new()))
    }

    /// Snapshot the session stats.
    pub fn stats(&self) -> SessionStats {
        self.stats.lock().unwrap().clone()
    }

    /// Direct access to the backend, for read-only queries that do not need
    /// healing (`url`, `html`, `screenshot`, `accessibility_tree`).
    pub fn backend(&self) -> &dyn BrowserBackend {
        &*self.backend
    }

    // -----------------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------------

    /// Navigate to `url`. No healing — navigation failures bubble up.
    ///
    /// Only absolute `http://` and `https://` URLs are accepted unless more
    /// schemes were allowed with
    /// [`with_allowed_schemes`](BrowserSession::with_allowed_schemes). A
    /// refused URL returns [`BrowserError::Navigation`] and never reaches the
    /// backend.
    ///
    /// Private, loopback, link-local and other non-public hosts (also when a
    /// host name resolves to one) are refused unless
    /// [`with_private_hosts_allowed`](BrowserSession::with_private_hosts_allowed)
    /// is set. After the page loads, its final URL is checked again, so a
    /// redirect to such a host fails too (the page is then replaced with
    /// `about:blank`). Intermediate redirect hops, sub-resources and links a
    /// later click follows are not checked; see [`crate::netguard`].
    pub async fn navigate(&self, url: &str) -> Result<()> {
        let res = self.checked_navigate(url).await;
        self.record(ActionRecord {
            action: "navigate".into(),
            selector: None,
            ok: res.is_ok(),
            attempts: 1,
        });
        res
    }

    /// Click `selector`, healing on failure.
    pub async fn click(&self, selector: &Selector) -> Result<()> {
        self.heal_loop("click", selector.clone(), |s| {
            let backend = self.backend.clone();
            async move { backend.click(&s).await }
        })
        .await
    }

    /// Type `text` into `selector`, healing on failure.
    pub async fn input(&self, selector: &Selector, text: &str) -> Result<()> {
        let text_owned = text.to_string();
        self.heal_loop("input", selector.clone(), move |s| {
            let backend = self.backend.clone();
            let text = text_owned.clone();
            async move { backend.input(&s, &text).await }
        })
        .await
    }

    /// Scroll the viewport. Pure motor action — no healing applied.
    pub async fn scroll(&self, direction: ScrollDirection, amount: i32) -> Result<()> {
        let res = self.backend.scroll(direction, amount).await;
        self.record(ActionRecord {
            action: "scroll".into(),
            selector: None,
            ok: res.is_ok(),
            attempts: 1,
        });
        res
    }

    // -----------------------------------------------------------------------
    // Healing loop
    // -----------------------------------------------------------------------

    async fn heal_loop<F, Fut>(
        &self,
        action_name: &'static str,
        initial: Selector,
        operation: F,
    ) -> Result<()>
    where
        F: Fn(Selector) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let max_attempts = self.healing.max_attempts().max(1);
        let mut selector = initial.clone();
        let mut last_error: Option<BrowserError> = None;

        for attempt in 1..=max_attempts {
            match operation(selector.clone()).await {
                Ok(()) => {
                    self.record(ActionRecord {
                        action: action_name.into(),
                        selector: Some(selector),
                        ok: true,
                        attempts: attempt,
                    });
                    return Ok(());
                }
                Err(err) => {
                    tracing::warn!(
                        action = action_name,
                        attempt,
                        selector = %selector.label(),
                        "{err}"
                    );
                    // Last attempt? Give up.
                    if attempt == max_attempts {
                        last_error = Some(err);
                        break;
                    }
                    // Otherwise: ask the healing strategy for an alternative.
                    let ctx = self
                        .capture_context(action_name, &selector, attempt, &err)
                        .await;
                    // Never heal towards, or away from, a password field: the
                    // typed text may be a secret.
                    if targets_password_field(&selector, &ctx.html) {
                        tracing::warn!(
                            action = action_name,
                            "selector targets a password field; not healing"
                        );
                        last_error = Some(err);
                        break;
                    }
                    // Every healed selector is checked against the snapshot:
                    // one element, the original target's role, no password
                    // field. A strategy that names some other element is
                    // refused rather than acted on.
                    let decision = match self.healing.heal(&ctx).await {
                        HealingDecision::Retry(new_sel) => {
                            match verify_healed_selector(&selector, &new_sel, &ctx.html) {
                                Ok(()) => HealingDecision::Retry(new_sel),
                                Err(reason) => {
                                    tracing::warn!(
                                        action = action_name,
                                        strategy = self.healing.label(),
                                        to = %new_sel.label(),
                                        "healed selector refused: {reason}"
                                    );
                                    HealingDecision::GiveUp
                                }
                            }
                        }
                        other => other,
                    };
                    match decision {
                        HealingDecision::Retry(new_sel) => {
                            self.stats.lock().unwrap().healing_retries += 1;
                            tracing::info!(
                                action = action_name,
                                from = %selector.label(),
                                to = %new_sel.label(),
                                strategy = self.healing.label(),
                                "healing retry"
                            );
                            selector = new_sel;
                        }
                        HealingDecision::GiveUp => {
                            last_error = Some(err);
                            break;
                        }
                    }
                }
            }
        }

        let err = last_error.unwrap_or(BrowserError::HealingExhausted {
            attempts: max_attempts,
            last_error: "<none>".into(),
        });
        self.record(ActionRecord {
            action: action_name.into(),
            selector: Some(selector),
            ok: false,
            attempts: max_attempts,
        });
        Err(err)
    }

    async fn capture_context(
        &self,
        action_name: &'static str,
        selector: &Selector,
        attempt: usize,
        err: &BrowserError,
    ) -> HealingContext {
        let url = self.backend.url().await.ok();
        let html = self.backend.html().await.unwrap_or_default();
        let screenshot_available =
            matches!(self.backend.screenshot().await, Ok(b) if !b.is_empty());
        HealingContext {
            action: action_name.to_string(),
            selector: selector.clone(),
            url,
            html,
            screenshot_available,
            attempt,
            error: err.to_string(),
        }
    }

    fn record(&self, record: ActionRecord) {
        self.stats.lock().unwrap().history.push(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::healing::LlmStubHealing;
    use crate::mock::{MockAction, MockBackend};

    const HTML: &str = r#"<!doctype html>
        <html><body>
          <button id="cta" class="primary">Get started</button>
          <a id="learn-more" href="/docs">Learn more</a>
        </body></html>"#;

    const URL: &str = "https://example.test/";

    /// Resolver with a fixed table, so tests never touch real DNS. Names not
    /// in the table do not resolve.
    struct StaticResolver(Vec<(&'static str, &'static str)>);

    #[async_trait::async_trait]
    impl HostResolver for StaticResolver {
        async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<std::net::IpAddr>> {
            let found: Vec<_> = self
                .0
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(host))
                .map(|(_, ip)| ip.parse().unwrap())
                .collect();
            if found.is_empty() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such host",
                ))
            } else {
                Ok(found)
            }
        }
    }

    fn resolver() -> Arc<StaticResolver> {
        Arc::new(StaticResolver(vec![
            ("public.example", "93.184.216.34"),
            ("intranet.example", "192.168.1.10"),
            ("mixed.example", "93.184.216.34"),
            ("mixed.example", "10.0.0.7"),
            ("rebind.example", "::ffff:127.0.0.1"),
        ]))
    }

    fn session_with(backend: Arc<MockBackend>) -> BrowserSession {
        BrowserSession::with_default_healing(backend).with_host_resolver(resolver())
    }

    #[tokio::test]
    async fn click_succeeds_first_time() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, HTML);
        let session = session_with(mock.clone());
        session.navigate(URL).await.unwrap();
        session.click(&Selector::css("#cta")).await.unwrap();
        let stats = session.stats();
        let click = stats.history.iter().find(|r| r.action == "click").unwrap();
        assert!(click.ok);
        assert_eq!(click.attempts, 1);
        assert_eq!(stats.healing_retries, 0);
    }

    #[tokio::test]
    async fn healing_recovers_after_one_failure() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, HTML);
        let bad = Selector::css(".primary"); // unique among AX nodes → heal-able
        mock.fail_once(bad.clone());

        let session = session_with(mock.clone());
        session.navigate(URL).await.unwrap();
        session.click(&bad).await.expect("heals");

        let stats = session.stats();
        assert_eq!(stats.healing_retries, 1);
        let click = stats.history.iter().find(|r| r.action == "click").unwrap();
        assert!(click.ok);
        assert!(click.attempts >= 2);
    }

    #[tokio::test]
    async fn healing_exhausts_on_unrecoverable_failure() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, HTML);
        let session = session_with(mock);
        session.navigate(URL).await.unwrap();
        let err = session
            .click(&Selector::css(".does-not-exist"))
            .await
            .unwrap_err();
        // Either GiveUp surfaces NotFound, or HealingExhausted wraps it; both
        // outcomes are acceptable failure modes for the public API.
        assert!(matches!(
            err,
            BrowserError::NotFound(_) | BrowserError::HealingExhausted { .. }
        ));
    }

    #[tokio::test]
    async fn llm_stub_strategy_is_pluggable() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, HTML);
        let session = BrowserSession::new(mock.clone(), Arc::new(LlmStubHealing::new()));
        session.navigate(URL).await.unwrap();
        session
            .click(&Selector::role_named("button", "Get started"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn navigate_refuses_non_http_schemes_by_default() {
        let mock = Arc::new(MockBackend::new());
        for url in [
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            " file:///etc/passwd",
            "fi\nle:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<p>x</p>",
            "chrome://settings",
            "about:blank",
            "view-source:https://example.test/",
            "/etc/passwd",
            "example.test",
            "http:example.test",
            "",
        ] {
            mock.register_page(url, HTML);
            let session = session_with(mock.clone());
            let err = session.navigate(url).await.unwrap_err();
            assert!(
                matches!(err, BrowserError::Navigation { .. }),
                "{url:?} gave {err:?}"
            );
            assert!(!session.stats().history[0].ok);
        }
        // Nothing reached the backend.
        assert!(mock.actions().is_empty());
    }

    #[tokio::test]
    async fn navigate_allows_http_https_and_opted_in_schemes() {
        let mock = Arc::new(MockBackend::new());
        for url in ["http://example.test/", "HTTPS://example.test/a?b=c"] {
            mock.register_page(url, HTML);
            session_with(mock.clone()).navigate(url).await.unwrap();
        }
        let file_url = "file:///tmp/fixture.html";
        mock.register_page(file_url, HTML);
        let session = session_with(mock.clone()).with_allowed_schemes(["FILE:"]);
        session.navigate(file_url).await.unwrap();
        // Opting in to `file` does not open other schemes.
        assert!(session.navigate("javascript:alert(1)").await.is_err());
    }

    #[tokio::test]
    async fn navigate_refuses_private_loopback_and_link_local_hosts() {
        let mock = Arc::new(MockBackend::new());
        for url in [
            "http://127.0.0.1/",
            "http://127.1.2.3:8080/admin",
            "http://10.0.0.5/",
            "http://172.16.0.1/",
            "http://192.168.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/",
            "http://0x7f.1/",
            "http://2130706433/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[fe80::1]/",
            "http://localhost/",
            "http://LOCALHOST.:3000/",
            "http://app.localhost/",
            "http://intranet.example/",
            "http://mixed.example/",
            "https://rebind.example/",
        ] {
            mock.register_page(url, HTML);
            let session = session_with(mock.clone());
            let err = session.navigate(url).await.unwrap_err();
            match &err {
                BrowserError::Navigation { message, .. } => {
                    assert!(message.contains("with_private_hosts_allowed"), "{message}");
                }
                other => panic!("{url}: {other:?}"),
            }
            assert!(!session.stats().history[0].ok);
        }
        assert!(mock.actions().is_empty(), "nothing reached the backend");
    }

    #[tokio::test]
    async fn navigate_allows_public_hosts_and_private_hosts_after_opt_in() {
        let mock = Arc::new(MockBackend::new());
        for url in [
            "https://public.example/",
            "http://93.184.216.34/",
            "http://[2606:4700:4700::1111]/",
            // Does not resolve here: left to the browser, which cannot reach
            // it either.
            "https://unknown.example/",
        ] {
            mock.register_page(url, HTML);
            session_with(mock.clone()).navigate(url).await.unwrap();
        }
        // The opt-out for local test servers.
        for url in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://[::1]/",
        ] {
            mock.register_page(url, HTML);
            session_with(mock.clone())
                .with_private_hosts_allowed(true)
                .navigate(url)
                .await
                .unwrap();
        }
        // `file` stays governed by the scheme opt-in alone.
        let file_url = "file:///tmp/fixture.html";
        mock.register_page(file_url, HTML);
        session_with(mock.clone())
            .with_allowed_schemes(["file"])
            .navigate(file_url)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn navigate_refuses_a_redirect_to_a_private_host() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page("about:blank", "");
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:9000/",
            "http://localhost/admin",
            "http://[::1]/",
            "http://intranet.example/",
        ] {
            let start = "https://public.example/go";
            mock.register_page(target, "<p>secret</p>");
            mock.register_redirect(start, target);
            let session = session_with(mock.clone());
            let err = session.navigate(start).await.unwrap_err();
            match &err {
                BrowserError::Navigation { url, message } => {
                    assert_eq!(url, target);
                    assert!(
                        message.starts_with("redirected to a refused host"),
                        "{message}"
                    );
                }
                other => panic!("{target}: {other:?}"),
            }
            // The private page is not left loaded for `extract`.
            assert_eq!(mock.url().await.unwrap(), "about:blank");
        }
        // A redirect between public hosts is fine, and so is any redirect
        // after the opt-in.
        mock.register_page("https://public.example/final", HTML);
        mock.register_redirect("https://public.example/old", "https://public.example/final");
        session_with(mock.clone())
            .navigate("https://public.example/old")
            .await
            .unwrap();
        mock.register_redirect("https://public.example/go", "http://127.0.0.1:9000/");
        session_with(mock.clone())
            .with_private_hosts_allowed(true)
            .navigate("https://public.example/go")
            .await
            .unwrap();
        assert_eq!(mock.url().await.unwrap(), "http://127.0.0.1:9000/");
    }

    const LOGIN: &str = r#"<!doctype html><html><body><form>
          <input id="user" aria-label="Email">
          <input id="pw" class="secret" type="password" aria-label="Secret">
          <button id="go">Sign in</button>
        </form></body></html>"#;

    /// Strategy that always proposes the same selector, and counts calls.
    struct Propose(Selector, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl HealingStrategy for Propose {
        async fn heal(&self, _ctx: &HealingContext) -> HealingDecision {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            HealingDecision::Retry(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_healed_selector_with_another_role_is_refused() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, LOGIN);
        // The button fails; the strategy proposes the email textbox.
        let strategy = Arc::new(Propose(Selector::css("#user"), Default::default()));
        let session =
            BrowserSession::new(mock.clone(), strategy.clone()).with_host_resolver(resolver());
        session.navigate(URL).await.unwrap();
        let button = Selector::role_named("button", "Sign in");
        mock.fail_once(button.clone());
        assert!(session.click(&button).await.is_err());
        assert_eq!(strategy.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(session.stats().healing_retries, 0);
        assert!(!mock
            .actions()
            .iter()
            .any(|a| matches!(a, MockAction::Click(..))));
    }

    #[tokio::test]
    async fn a_password_field_is_never_healed() {
        let mock = Arc::new(MockBackend::new());
        mock.register_page(URL, LOGIN);
        // A failing selector on a password field: no strategy is asked.
        let strategy = Arc::new(Propose(Selector::css("#user"), Default::default()));
        let session =
            BrowserSession::new(mock.clone(), strategy.clone()).with_host_resolver(resolver());
        session.navigate(URL).await.unwrap();
        for failing in [
            Selector::css("input.secret"),
            Selector::role_named("textbox", "Secret"),
        ] {
            mock.fail_once(failing.clone());
            assert!(session.input(&failing, "hunter2").await.is_err());
        }
        assert_eq!(strategy.1.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(session.stats().healing_retries, 0);

        // A strategy that heals some other field into the password field is
        // refused: the text never reaches it.
        let strategy = Arc::new(Propose(Selector::css("#pw"), Default::default()));
        let session =
            BrowserSession::new(mock.clone(), strategy.clone()).with_host_resolver(resolver());
        let stale = Selector::css("#old-field");
        assert!(session.input(&stale, "typed text").await.is_err());
        assert_eq!(strategy.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(session.stats().healing_retries, 0);
        assert!(!mock
            .actions()
            .iter()
            .any(|a| matches!(a, MockAction::Input(..))));
    }
}
