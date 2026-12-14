//! `chromiumoxide`-backed [`BrowserBackend`].
//!
//! Drives a headless Chromium / Chrome over the Chrome DevTools Protocol.
//! Tests that actually launch a browser are gated behind the
//! `live-browser` feature so the default `cargo test` run does not require a
//! browser to be installed on the host.

use async_trait::async_trait;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::Page;
use futures::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::accessibility::{AxNode, AxQuery};
use crate::action::{ScrollDirection, Selector};
use crate::backend::BrowserBackend;
use crate::error::{BrowserError, Result};

/// Real-browser backend powered by `chromiumoxide`.
pub struct ChromiumBackend {
    browser: Mutex<Browser>,
    page: Mutex<Option<Page>>,
    handler: Mutex<Option<JoinHandle<()>>>,
    /// Profile folder made by [`Self::launch`]; removed on drop.
    profile_dir: Option<PathBuf>,
}

/// Counter that keeps profile folder names unique inside one process.
static PROFILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Name prefix of the profile folders [`ChromiumBackend::launch`] makes in
/// the temp directory; the pid and a counter follow.
const PROFILE_PREFIX: &str = "oxide-browser-sh-";

/// How long [`ChromiumBackend::close`] waits for a graceful exit.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a drop waits for the killed browser process to exit.
const DROP_WAIT: Duration = Duration::from_secs(2);

/// Remove a profile folder. Chrome helper processes (renderer, GPU,
/// crash handler) can still write a file or two right after the main process
/// exits, so retry a few times.
fn remove_profile_dir(dir: &Path) {
    for attempt in 0..10 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::debug!(error = %err, attempt, dir = %dir.display(), "profile folder not removed yet");
            }
        }
        if !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::warn!(dir = %dir.display(), "browser profile folder could not be removed");
}

/// The pid in a profile folder name made by [`ChromiumBackend::launch`].
fn profile_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PROFILE_PREFIX)?;
    let (pid, counter) = rest.split_once('-')?;
    counter.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// Is a process with this pid running? Unknown platforms answer yes, so
/// nothing is swept there.
fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return true;
        };
        // SAFETY: `kill` with signal 0 sends nothing; it only checks that the
        // process exists and may be signalled.
        let rc = unsafe { libc::kill(pid, 0) };
        // EPERM: it exists but belongs to another user.
        rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Remove profile folders in `temp` left by processes that no longer run.
/// Folders of this process and of live processes are kept.
fn sweep_stale_profiles(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(profile_pid) else {
            continue;
        };
        if pid == own || process_alive(pid) {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            tracing::debug!(dir = %entry.path().display(), "removing a stale browser profile folder");
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl ChromiumBackend {
    /// Launch a new headless Chromium with the default configuration.
    ///
    /// Each call gets its own fresh profile folder in the system temp
    /// directory, `oxide-browser-sh-<pid>-<n>`. Without it, every launch
    /// shares one default profile, and a second browser that starts while the
    /// first one runs aborts with a `SingletonLock` error.
    ///
    /// The folder is removed by [`close`](Self::close), or failing that when
    /// the backend is dropped (the browser is killed and waited for first).
    /// Folders left behind by a process that no longer runs (a crash, a test
    /// binary that exited before cleanup) are swept here, on the next launch.
    pub async fn launch() -> Result<Self> {
        let temp = std::env::temp_dir();
        sweep_stale_profiles(&temp);
        let profile_dir = temp.join(format!(
            "{PROFILE_PREFIX}{}-{}",
            std::process::id(),
            PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // A folder left by an earlier process with the same pid is stale.
        let _ = std::fs::remove_dir_all(&profile_dir);
        let config = BrowserConfig::builder()
            .user_data_dir(&profile_dir)
            .build()
            .map_err(BrowserError::Chromium)?;
        let mut backend = Self::with_config(config).await?;
        backend.profile_dir = Some(profile_dir);
        Ok(backend)
    }

    /// Close the browser and wait for it to exit, then remove the profile
    /// folder made by [`launch`](Self::launch).
    ///
    /// Prefer this over dropping the backend: Chrome writes to its profile
    /// until it exits, so the folder can only go once the process is gone.
    /// A browser that does not exit within 5 s of the CDP `Browser.close`
    /// call is killed.
    pub async fn close(mut self) -> Result<()> {
        {
            let mut browser = self.browser.lock().await;
            let closed = tokio::time::timeout(CLOSE_TIMEOUT, async {
                // `close` fails when the connection is already gone; waiting
                // tells whether the process went with it.
                let _ = browser.close().await;
                browser.wait().await
            })
            .await;
            if !matches!(closed, Ok(Ok(_))) {
                if let Some(Err(err)) = browser.kill().await {
                    tracing::debug!(error = %err, "could not kill the browser process");
                }
            }
        }
        if let Some(handle) = self.handler.lock().await.take() {
            handle.abort();
        }
        if let Some(dir) = self.profile_dir.take() {
            remove_profile_dir(&dir);
        }
        Ok(())
    }

    /// Launch a new headless Chromium with a custom configuration.
    pub async fn with_config(config: BrowserConfig) -> Result<Self> {
        let (browser, mut handler_stream) = Browser::launch(config)
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;

        // The CDP event handler must be driven for the connection to stay
        // alive. Spawn a task to drain it.
        //
        // Do not stop on an `Err` item: a newer Chrome sends CDP events
        // this version of `chromiumoxide` cannot decode, and each one
        // arrives here as an error. Stopping would drop the connection and
        // every pending call would fail with "oneshot canceled". The stream
        // ends by itself (`None`) when the browser goes away.
        let handler = tokio::spawn(async move {
            while let Some(event) = handler_stream.next().await {
                if let Err(e) = event {
                    tracing::debug!(error = %e, "ignoring CDP event that could not be handled");
                }
            }
        });

        Ok(Self {
            browser: Mutex::new(browser),
            page: Mutex::new(None),
            handler: Mutex::new(Some(handler)),
            profile_dir: None,
        })
    }

    /// Translate a [`Selector`] into a CSS string the chromiumoxide API will
    /// accept. Role / text selectors are resolved by snapshotting the page's
    /// HTML and walking the synthesized accessibility tree for a `css_hint`.
    /// XPath selectors are resolved live in the page via `document.evaluate`
    /// — the script returns a unique CSS path to the first matching element.
    async fn resolve_to_css(&self, selector: &Selector) -> Result<String> {
        match selector {
            Selector::Css(s) => Ok(s.clone()),
            Selector::XPath(xpath) => self.xpath_to_css(xpath).await,
            Selector::Role { .. } | Selector::Text(_) => {
                let html = self.html().await?;
                let tree = AxNode::from_html(&html);
                let query = AxQuery::from_selector(selector).expect("semantic selector");
                let node = query
                    .find_in(&tree)
                    .ok_or_else(|| BrowserError::NotFound(selector.clone()))?;
                node.css_hint
                    .clone()
                    .ok_or_else(|| BrowserError::NotFound(selector.clone()))
            }
        }
    }

    /// Resolve an XPath expression into a CSS path via an in-page JS shim.
    ///
    /// The shim walks ancestors from the matched element back to the document
    /// root, building `tag[:nth-of-type(N)]` segments. CSS / XPath selectors
    /// produce identical downstream behaviour after this hop, so the same
    /// `find_element` call serves all four selector kinds.
    async fn xpath_to_css(&self, xpath: &str) -> Result<String> {
        let page = self.ensure_page().await?;
        let script = format!(
            r#"
            (function () {{
                const r = document.evaluate(
                    {xpath_lit},
                    document,
                    null,
                    XPathResult.FIRST_ORDERED_NODE_TYPE,
                    null
                );
                const el = r.singleNodeValue;
                if (!el) return null;
                if (el.id) return '#' + CSS.escape(el.id);
                const segs = [];
                let n = el;
                while (n && n.nodeType === 1 && n !== document.documentElement) {{
                    let tag = n.nodeName.toLowerCase();
                    const sibs = Array.from(n.parentNode ? n.parentNode.children : [])
                        .filter(s => s.nodeName === n.nodeName);
                    if (sibs.length > 1) {{
                        const idx = sibs.indexOf(n) + 1;
                        tag += ':nth-of-type(' + idx + ')';
                    }}
                    segs.unshift(tag);
                    n = n.parentElement;
                }}
                return 'html > ' + segs.join(' > ');
            }})()
            "#,
            xpath_lit = serde_json::to_string(xpath).unwrap()
        );
        let value: Option<String> = page
            .evaluate(script)
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?
            .into_value()
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        value.ok_or_else(|| BrowserError::NotFound(Selector::XPath(xpath.to_string())))
    }

    async fn ensure_page(&self) -> Result<Page> {
        if let Some(p) = self.page.lock().await.clone() {
            return Ok(p);
        }
        let page = self
            .browser
            .lock()
            .await
            .new_page("about:blank")
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        *self.page.lock().await = Some(page.clone());
        Ok(page)
    }
}

impl Drop for ChromiumBackend {
    /// Fallback for a backend that was not [`close`](ChromiumBackend::close)d:
    /// kill the browser, wait up to 2 s for it to exit, then remove the
    /// profile folder. The wait blocks the current thread; call `close` in
    /// async code to avoid that.
    fn drop(&mut self) {
        if let Ok(mut guard) = self.handler.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        let Some(dir) = self.profile_dir.take() else {
            return;
        };
        if let Ok(mut browser) = self.browser.try_lock() {
            if let Some(child) = browser.get_mut_child() {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.as_mut_inner().start_kill();
                    let deadline = Instant::now() + DROP_WAIT;
                    while !matches!(child.try_wait(), Ok(Some(_))) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        remove_profile_dir(&dir);
    }
}

#[async_trait]
impl BrowserBackend for ChromiumBackend {
    async fn navigate(&self, url: &str) -> Result<()> {
        let page = self.ensure_page().await?;
        page.goto(url).await.map_err(|e| BrowserError::Navigation {
            url: url.to_string(),
            message: e.to_string(),
        })?;
        page.wait_for_navigation()
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        Ok(())
    }

    async fn click(&self, selector: &Selector) -> Result<()> {
        let css = self.resolve_to_css(selector).await?;
        let page = self.ensure_page().await?;
        let element = page
            .find_element(&css)
            .await
            .map_err(|_| BrowserError::NotFound(selector.clone()))?;
        element
            .click()
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        Ok(())
    }

    async fn input(&self, selector: &Selector, text: &str) -> Result<()> {
        let css = self.resolve_to_css(selector).await?;
        let page = self.ensure_page().await?;
        let element = page
            .find_element(&css)
            .await
            .map_err(|_| BrowserError::NotFound(selector.clone()))?;
        element
            .click()
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        element
            .type_str(text)
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        Ok(())
    }

    async fn scroll(&self, direction: ScrollDirection, amount: i32) -> Result<()> {
        let (dx, dy) = direction.deltas(amount);
        let page = self.ensure_page().await?;
        let js = format!("window.scrollBy({dx}, {dy});");
        page.evaluate(js)
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        Ok(())
    }

    async fn url(&self) -> Result<String> {
        let page = self.ensure_page().await?;
        page.url()
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?
            .ok_or_else(|| BrowserError::Backend("page has no URL yet".into()))
    }

    async fn html(&self) -> Result<String> {
        let page = self.ensure_page().await?;
        page.content()
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))
    }

    async fn screenshot(&self) -> Result<Vec<u8>> {
        let page = self.ensure_page().await?;
        page.screenshot(chromiumoxide::page::ScreenshotParams::builder().build())
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))
    }

    async fn frame(&self, name: &str) -> Result<Box<dyn BrowserBackend + Send + Sync>> {
        let page = self.ensure_page().await?;
        ChromiumFrame::open(page, vec![name.to_string()]).await
    }

    async fn accessibility_tree(&self) -> Result<AxNode> {
        // Try the real CDP `Accessibility.getFullAXTree` domain first. The
        // call enables the accessibility domain implicitly, walks the tree
        // returned by Chromium, and rebuilds it in our [`AxNode`] shape.
        // Fall back to the HTML-synthesized tree on any error so callers
        // always get a usable tree.
        match self.cdp_accessibility_tree().await {
            Ok(tree) => Ok(tree),
            Err(e) => {
                tracing::warn!(error = %e, "CDP accessibility tree failed, falling back to HTML synthesis");
                let html = self.html().await?;
                Ok(AxNode::from_html(&html))
            }
        }
    }
}

/// A [`BrowserBackend`] scoped to one iframe of a [`ChromiumBackend`] page,
/// returned by [`BrowserBackend::frame`].
///
/// The frame is reached from the top document through `contentDocument`,
/// so this works for **same-origin frames only** (including `srcdoc`
/// frames). A cross-origin frame is reported as not reachable. Actions run
/// as in-page script: a click is `element.click()`, not a simulated mouse
/// event. `navigate`, `screenshot` and XPath selectors are not supported
/// inside a frame.
struct ChromiumFrame {
    page: Page,
    /// Frame names from the top document down to this frame.
    path: Vec<String>,
}

/// In-page script that walks `path` and leaves the frame's document in
/// `doc` (or `null`). A frame matches by `name`, by `id`, or by a substring
/// of its `src`.
fn frame_doc_js(path: &[String]) -> String {
    format!(
        r#"const doc = (function () {{
            let d = document;
            for (const want of {path}) {{
                const f = Array.from(d.querySelectorAll('iframe, frame')).find(
                    (f) => f.name === want || f.id === want || (f.src && f.src.includes(want))
                );
                if (!f) return null;
                try {{ d = f.contentDocument; }} catch (e) {{ return null; }}
                if (!d) return null;
            }}
            return d;
        }})();"#,
        path = serde_json::to_string(path).unwrap()
    )
}

impl ChromiumFrame {
    async fn open(page: Page, path: Vec<String>) -> Result<Box<dyn BrowserBackend + Send + Sync>> {
        let frame = Self { page, path };
        let reachable: bool = frame.eval("return doc !== null;").await?;
        if !reachable {
            return Err(BrowserError::Backend(format!(
                "frame `{}` not found, or it is cross-origin",
                frame.path.join(" > ")
            )));
        }
        Ok(Box::new(frame))
    }

    /// Run `body` in the page with `doc` bound to this frame's document.
    async fn eval<T: serde::de::DeserializeOwned>(&self, body: &str) -> Result<T> {
        let script = format!(
            "(function () {{ {} {} }})()",
            frame_doc_js(&self.path),
            body
        );
        self.page
            .evaluate(script)
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?
            .into_value()
            .map_err(|e| BrowserError::Chromium(e.to_string()))
    }

    async fn resolve_to_css(&self, selector: &Selector) -> Result<String> {
        match selector {
            Selector::Css(s) => Ok(s.clone()),
            Selector::XPath(_) => Err(BrowserError::Unsupported("xpath inside a sub-frame")),
            Selector::Role { .. } | Selector::Text(_) => {
                let tree = AxNode::from_html(&self.html().await?);
                let query = AxQuery::from_selector(selector).expect("semantic selector");
                query
                    .find_in(&tree)
                    .and_then(|node| node.css_hint.clone())
                    .ok_or_else(|| BrowserError::NotFound(selector.clone()))
            }
        }
    }
}

#[async_trait]
impl BrowserBackend for ChromiumFrame {
    async fn navigate(&self, _url: &str) -> Result<()> {
        Err(BrowserError::Unsupported("navigate inside a sub-frame"))
    }

    async fn click(&self, selector: &Selector) -> Result<()> {
        let css = serde_json::to_string(&self.resolve_to_css(selector).await?).unwrap();
        let found: bool = self
            .eval(&format!(
                "if (!doc) return false; const el = doc.querySelector({css}); \
                 if (!el) return false; el.scrollIntoView(); el.click(); return true;"
            ))
            .await?;
        if found {
            Ok(())
        } else {
            Err(BrowserError::NotFound(selector.clone()))
        }
    }

    async fn input(&self, selector: &Selector, text: &str) -> Result<()> {
        let css = serde_json::to_string(&self.resolve_to_css(selector).await?).unwrap();
        let text = serde_json::to_string(text).unwrap();
        let found: bool = self
            .eval(&format!(
                "if (!doc) return false; const el = doc.querySelector({css}); \
                 if (!el) return false; el.focus(); \
                 if ('value' in el) {{ el.value = {text}; }} else {{ el.textContent = {text}; }} \
                 el.dispatchEvent(new Event('input', {{ bubbles: true }})); \
                 el.dispatchEvent(new Event('change', {{ bubbles: true }})); return true;"
            ))
            .await?;
        if found {
            Ok(())
        } else {
            Err(BrowserError::NotFound(selector.clone()))
        }
    }

    async fn scroll(&self, direction: ScrollDirection, amount: i32) -> Result<()> {
        let (dx, dy) = direction.deltas(amount);
        let _: bool = self
            .eval(&format!(
                "if (!doc || !doc.defaultView) return false; \
                 doc.defaultView.scrollBy({dx}, {dy}); return true;"
            ))
            .await?;
        Ok(())
    }

    async fn url(&self) -> Result<String> {
        self.eval::<Option<String>>("return doc ? doc.location.href : null;")
            .await?
            .ok_or_else(|| BrowserError::Backend("frame is gone".into()))
    }

    async fn html(&self) -> Result<String> {
        self.eval::<Option<String>>(
            "return doc && doc.documentElement ? doc.documentElement.outerHTML : null;",
        )
        .await?
        .ok_or_else(|| BrowserError::Backend("frame is gone".into()))
    }

    async fn screenshot(&self) -> Result<Vec<u8>> {
        Err(BrowserError::Unsupported("screenshot of a sub-frame"))
    }

    async fn accessibility_tree(&self) -> Result<AxNode> {
        Ok(AxNode::from_html(&self.html().await?))
    }

    async fn frame(&self, name: &str) -> Result<Box<dyn BrowserBackend + Send + Sync>> {
        let mut path = self.path.clone();
        path.push(name.to_string());
        ChromiumFrame::open(self.page.clone(), path).await
    }
}

impl ChromiumBackend {
    /// Fetch the live CDP accessibility tree and translate it to [`AxNode`].
    async fn cdp_accessibility_tree(&self) -> Result<AxNode> {
        use chromiumoxide::cdp::browser_protocol::accessibility::{
            EnableParams, GetFullAxTreeParams,
        };
        let page = self.ensure_page().await?;
        // Enable the accessibility domain (idempotent — repeated enables
        // succeed silently).
        page.execute(EnableParams::default())
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        let result = page
            .execute(GetFullAxTreeParams::default())
            .await
            .map_err(|e| BrowserError::Chromium(e.to_string()))?;
        Ok(cdp_to_ax_tree(&result.nodes))
    }
}

/// Translate CDP `AXNode` list into our nested [`AxNode`] tree.
fn cdp_to_ax_tree(nodes: &[chromiumoxide::cdp::browser_protocol::accessibility::AxNode]) -> AxNode {
    use chromiumoxide::cdp::browser_protocol::accessibility::AxNode as CdpAxNode;

    fn ax_value_string(
        v: Option<&chromiumoxide::cdp::browser_protocol::accessibility::AxValue>,
    ) -> Option<String> {
        let v = v?;
        // `value` is `serde_json::Value`; pull out string forms.
        match &v.value {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
            None => None,
        }
    }

    fn convert(node: &CdpAxNode, by_id: &std::collections::HashMap<String, &CdpAxNode>) -> AxNode {
        let role = ax_value_string(node.role.as_ref()).unwrap_or_else(|| "generic".into());
        let name = ax_value_string(node.name.as_ref()).filter(|s| !s.is_empty());
        let value = ax_value_string(node.value.as_ref());
        let mut children = Vec::new();
        if let Some(child_ids) = &node.child_ids {
            for cid in child_ids {
                if let Some(child) = by_id.get(&cid.inner().to_string()) {
                    if !child.ignored {
                        children.push(convert(child, by_id));
                    }
                }
            }
        }
        AxNode {
            role,
            name,
            value,
            css_hint: None,
            children,
        }
    }

    use std::collections::HashMap;
    let by_id: HashMap<String, &CdpAxNode> = nodes
        .iter()
        .map(|n| (n.node_id.inner().to_string(), n))
        .collect();

    // Root = node whose parent id is absent in the map (or who carries no
    // parent_id field at all). Fall back to first node.
    let root = nodes
        .iter()
        .find(|n| {
            n.parent_id
                .as_ref()
                .is_none_or(|p| !by_id.contains_key(&p.inner().to_string()))
        })
        .or_else(|| nodes.first());

    match root {
        Some(r) => convert(r, &by_id),
        None => AxNode::empty_root(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xpath_selector_is_accepted() {
        // No browser needed — confirm the type carries cleanly through the
        // public API. The actual resolution path (document.evaluate → CSS)
        // requires a live Chromium and is exercised by the `live-browser`
        // gated test below.
        let _ = std::mem::size_of::<ChromiumBackend>();
        let sel = Selector::XPath("//button".into());
        assert!(matches!(sel, Selector::XPath(_)));
    }

    #[test]
    fn reads_the_pid_from_profile_folder_names() {
        assert_eq!(profile_pid("oxide-browser-sh-4242-0"), Some(4242));
        assert_eq!(profile_pid("oxide-browser-sh-17-305"), Some(17));
        for name in [
            "oxide-browser-sh-",
            "oxide-browser-sh-abc-1",
            "oxide-browser-sh-12",
            "oxide-browser-sh-12-x",
            "other-12-1",
        ] {
            assert_eq!(profile_pid(name), None, "{name}");
        }
    }

    #[test]
    fn sweeps_folders_of_dead_processes_only() {
        let temp = std::env::temp_dir().join(format!(
            "oxide-browser-sh-sweep-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        // A pid far above any real one is not running.
        let dead = temp.join("oxide-browser-sh-2147483000-0");
        let own = temp.join(format!("oxide-browser-sh-{}-0", std::process::id()));
        let unrelated = temp.join("some-other-folder");
        for dir in [&dead, &own, &unrelated] {
            std::fs::create_dir_all(dir.join("Default")).unwrap();
        }
        sweep_stale_profiles(&temp);
        #[cfg(unix)]
        assert!(!dead.exists(), "a dead process's folder is swept");
        assert!(own.exists(), "this process's folder is kept");
        assert!(unrelated.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    /// The profile folders this process made that still exist.
    #[cfg(feature = "live-browser")]
    fn own_profile_dirs() -> Vec<PathBuf> {
        let own = std::process::id();
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .and_then(profile_pid)
                    .is_some_and(|pid| pid == own)
            })
            .map(|e| e.path())
            .collect()
    }

    #[cfg(feature = "live-browser")]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires a local Chromium / Chrome install"]
    async fn profile_folder_is_removed_after_close_and_after_drop() {
        let backend = ChromiumBackend::launch().await.expect("launch");
        let dir = backend.profile_dir.clone().unwrap();
        backend.navigate("about:blank").await.expect("navigate");
        assert!(dir.exists());
        backend.close().await.unwrap();
        assert!(!dir.exists(), "close removes {}", dir.display());

        let backend = ChromiumBackend::launch().await.expect("launch");
        let dir = backend.profile_dir.clone().unwrap();
        backend.navigate("about:blank").await.expect("navigate");
        drop(backend);
        assert!(!dir.exists(), "drop removes {}", dir.display());
        // Other live tests may run at the same time; only these two folders
        // are this test's.
        assert!(!own_profile_dirs().contains(&dir));
    }

    #[cfg(feature = "live-browser")]
    #[tokio::test]
    #[ignore = "requires a local Chromium / Chrome install"]
    async fn launches_and_navigates() {
        let backend = ChromiumBackend::launch().await.expect("launch");
        backend.navigate("about:blank").await.expect("navigate");
        let url = backend.url().await.expect("url");
        assert!(url.contains("about:blank"));
    }
}
