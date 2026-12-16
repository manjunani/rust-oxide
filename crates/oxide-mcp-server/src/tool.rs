//! Tool abstraction + the two built-in flavours (CLI subprocess + kernel bus).
//!
//! # Security notes
//!
//! **There is no OS sandbox.** A [`CliTool`] runs its program as a normal
//! child process with the same user, file-system and network access as the
//! server. What this module does limit:
//!
//! * no shell is used; arguments are passed as an argument vector;
//! * only argument keys declared in the tool's input schema become flags,
//!   and each is sent as one `--flag=value` element so a value can never be
//!   read as another option;
//! * the child starts from an empty environment plus a short allow-list
//!   ([`CliTool::DEFAULT_ENV_ALLOWLIST`]) and whatever the embedder adds with
//!   [`CliTool::with_env`] / [`CliTool::inherit_env`];
//! * the child is killed when the timeout fires (the direct child only, not
//!   processes it started itself);
//! * captured stdout and stderr are capped.
//!
//! [`ToolRegistry::load_dir`] registers programs found under a directory, so
//! calling it means "I trust this folder enough to run code from it".

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oxide_k::bus::{Command, Envelope, Event, Message, MessageBus};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;

use crate::error::{McpError, Result};
use crate::session::ToolContext;

/// Lightweight JSON-Schema fragment describing a tool's input.
///
/// The MCP spec calls for a JSON Schema in `inputSchema`. For most generated
/// tools the schema is small enough that a hand-rolled struct beats pulling
/// in a full schema crate.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolInputSchema {
    /// `"object"` for all the tools we emit; included for spec conformance.
    #[serde(rename = "type")]
    pub kind: String,
    /// Property name → schema fragment (free-form `serde_json::Value`).
    pub properties: serde_json::Map<String, serde_json::Value>,
    /// Required property names.
    #[serde(default)]
    pub required: Vec<String>,
}

impl ToolInputSchema {
    /// Build an empty-input schema.
    pub fn empty() -> Self {
        Self {
            kind: "object".into(),
            properties: serde_json::Map::new(),
            required: Vec::new(),
        }
    }
}

/// Public-facing tool descriptor returned by `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// Tool name (stable, machine-readable identifier).
    pub name: String,
    /// Human-readable summary.
    pub description: String,
    /// JSON-Schema description of the `arguments` field expected by
    /// `tools/call`.
    #[serde(rename = "inputSchema")]
    pub input_schema: ToolInputSchema,
}

/// Anything that can be invoked through MCP `tools/call`.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Return the descriptor the server publishes to clients.
    fn descriptor(&self) -> ToolDescriptor;
    /// Execute the tool with `arguments` and return a JSON result.
    async fn invoke(&self, arguments: serde_json::Value) -> Result<serde_json::Value>;

    /// Execute the tool with the request's [`ToolContext`] (progress
    /// reporting and cancellation). The server always calls this method; the
    /// default ignores the context and calls [`Tool::invoke`]. Override it to
    /// send progress with [`ToolContext::progress`] or to stop early on
    /// [`ToolContext::is_cancelled`]. On cancellation the server drops the
    /// returned future whether or not the tool looks at the context.
    async fn invoke_with(
        &self,
        arguments: serde_json::Value,
        context: &ToolContext,
    ) -> Result<serde_json::Value> {
        let _ = context;
        self.invoke(arguments).await
    }
}

// ---------------------------------------------------------------------------
// CliTool — spawn a subprocess
// ---------------------------------------------------------------------------

/// MCP tool backed by a CLI subprocess (typically an `oxide-gen` generated
/// binary).
///
/// `invoke` spawns `command [args...] [flags_from_call]`.
///
/// In flag mode (the default) the `arguments` object is turned into flags:
///
/// * a key must be declared in the descriptor's `inputSchema.properties`
///   and contain only ASCII letters, digits, `_` and `-` (not starting with
///   `-`); a leading `r#` (a raw Rust identifier such as `r#type`, which
///   `oxide-gen` writes for keyword names) is allowed and dropped. Any other
///   key fails the call before the program is started;
/// * the flag name is the key in **kebab-case** by default (`pet_id` and
///   `petId` become `--pet-id`), which is how clap derives long flags from
///   field names in the CLIs `oxide-gen` emits. Use
///   [`CliTool::with_flag_case`]`(`[`FlagCase::AsIs`]`)` for programs whose
///   flags are spelled exactly like the schema keys. Two keys that give the
///   same flag fail the call;
/// * a string, number, array or object becomes one `--flag=value` element.
///   Because the value is glued to its flag, a value such as `--base-url`
///   stays a value. The program must accept the `--key=value` form (clap
///   and `getopt_long` do);
/// * `true` becomes a bare `--key`; `false` and `null` send nothing.
///
/// With [`CliTool::arguments_on_stdin`] the raw `arguments` JSON is written
/// to the child's stdin instead and no flags are built.
///
/// The child process is not sandboxed; see the [module docs](self) for what
/// is and is not restricted.
pub struct CliTool {
    descriptor: ToolDescriptor,
    command: String,
    base_args: Vec<String>,
    flag_map_arguments: bool,
    timeout: Duration,
    env: Vec<(String, String)>,
    inherit_env: Vec<String>,
    working_dir: Option<PathBuf>,
    max_output_bytes: usize,
    flag_case: FlagCase,
}

/// How [`CliTool`] spells a flag from an argument key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlagCase {
    /// `pet_id` / `petId` → `--pet-id`: what clap's derive does with a field
    /// name (`#[arg(long)]`), so it matches the CLIs `oxide-gen` emits.
    #[default]
    Kebab,
    /// The key as it is: `pet_id` → `--pet_id`.
    AsIs,
}

impl CliTool {
    /// Build a CLI tool that forwards arguments as `--key value` flags.
    pub fn new(
        descriptor: ToolDescriptor,
        command: impl Into<String>,
        base_args: Vec<String>,
    ) -> Self {
        Self {
            descriptor,
            command: command.into(),
            base_args,
            flag_map_arguments: true,
            timeout: Duration::from_secs(60),
            env: Vec::new(),
            inherit_env: Vec::new(),
            working_dir: None,
            max_output_bytes: Self::DEFAULT_MAX_OUTPUT_BYTES,
            flag_case: FlagCase::default(),
        }
    }

    /// Choose how flag names are spelled (default [`FlagCase::Kebab`]).
    #[must_use]
    pub fn with_flag_case(mut self, case: FlagCase) -> Self {
        self.flag_case = case;
        self
    }

    /// Environment variables copied from the server's environment into the
    /// child. Everything else is dropped unless added with
    /// [`CliTool::with_env`] or [`CliTool::inherit_env`].
    pub const DEFAULT_ENV_ALLOWLIST: &'static [&'static str] = &[
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "TMPDIR",
        "SYSTEMROOT",
    ];

    /// Default cap, in bytes, on captured stdout and on captured stderr.
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

    /// Set an environment variable for the child to a fixed value.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Pass one more variable from the server's environment through to the
    /// child (for example an API token the program needs).
    #[must_use]
    pub fn inherit_env(mut self, key: impl Into<String>) -> Self {
        self.inherit_env.push(key.into());
        self
    }

    /// Run the child in `dir` instead of the server's working directory.
    #[must_use]
    pub fn with_working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    /// Override the cap on captured stdout / stderr. A call whose stdout
    /// goes over the cap fails; stderr is cut at the cap.
    #[must_use]
    pub fn with_max_output_bytes(mut self, max: usize) -> Self {
        self.max_output_bytes = max;
        self
    }

    /// Tell the tool to send `arguments` as a JSON document on stdin instead
    /// of as `--flag` pairs.
    #[must_use]
    pub fn arguments_on_stdin(mut self) -> Self {
        self.flag_map_arguments = false;
        self
    }

    /// Override the subprocess wall-clock timeout.
    #[must_use]
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    fn fail(&self, message: impl Into<String>) -> McpError {
        McpError::ToolFailed {
            tool: self.descriptor.name.clone(),
            message: message.into(),
        }
    }

    /// Turn the call's `arguments` into command-line flags (flag mode).
    fn flag_args(&self, arguments: &serde_json::Value) -> Result<Vec<String>> {
        let map = match arguments {
            serde_json::Value::Null => return Ok(Vec::new()),
            serde_json::Value::Object(map) => map,
            _ => return Err(self.fail("arguments must be a JSON object")),
        };
        let mut out = Vec::with_capacity(map.len());
        let mut flags: HashMap<String, &str> = HashMap::new();
        for (k, v) in map {
            if !self.descriptor.input_schema.properties.contains_key(k) {
                return Err(self.fail(format!(
                    "argument `{k}` is not declared in the tool's input schema"
                )));
            }
            let Some(flag) = flag_name(k, self.flag_case) else {
                return Err(self.fail(format!("argument name `{k}` cannot be used as a flag")));
            };
            if let Some(other) = flags.insert(flag.clone(), k) {
                return Err(self.fail(format!(
                    "arguments `{other}` and `{k}` both map to the flag `--{flag}`"
                )));
            }
            match v {
                serde_json::Value::Null | serde_json::Value::Bool(false) => {}
                serde_json::Value::Bool(true) => out.push(format!("--{flag}")),
                serde_json::Value::String(s) => out.push(format!("--{flag}={s}")),
                other => out.push(format!("--{flag}={other}")),
            }
        }
        Ok(out)
    }

    /// The exact environment the child is started with.
    fn child_env(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let inherited = Self::DEFAULT_ENV_ALLOWLIST
            .iter()
            .copied()
            .chain(self.inherit_env.iter().map(String::as_str));
        for key in inherited {
            if let Ok(value) = std::env::var(key) {
                out.push((key.to_string(), value));
            }
        }
        out.extend(self.env.iter().cloned());
        out
    }
}

/// The flag (without `--`) for argument `key`, or `None` if the key cannot
/// be used. Kebab-case follows clap's derive: drop a raw-identifier `r#`,
/// then `heck`'s kebab-case (clap_derive uses the same function).
fn flag_name(key: &str, case: FlagCase) -> Option<String> {
    let flag = match case {
        FlagCase::AsIs => key.to_string(),
        FlagCase::Kebab => {
            let base = key.strip_prefix("r#").unwrap_or(key);
            if !is_safe_flag_name(base) {
                return None;
            }
            heck::ToKebabCase::to_kebab_case(base)
        }
    };
    is_safe_flag_name(&flag).then_some(flag)
}

/// Flag names: ASCII letters, digits, `_` and `-`; must not start with `-`.
fn is_safe_flag_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Read `reader` to the end, keeping at most `cap` bytes. Reading continues
/// past the cap (the extra is thrown away) so the child never blocks on a
/// full pipe. Returns the kept bytes and whether anything was dropped.
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                let take = room.min(n);
                kept.extend_from_slice(&buf[..take]);
                if take < n {
                    truncated = true;
                }
            }
        }
    }
    (kept, truncated)
}

/// Longest stderr excerpt copied into an error returned to the MCP client.
const MAX_STDERR_IN_ERROR: usize = 2048;

fn stderr_excerpt(stderr: &[u8], truncated: bool) -> String {
    let cut = stderr.len() > MAX_STDERR_IN_ERROR;
    let shown = &stderr[..stderr.len().min(MAX_STDERR_IN_ERROR)];
    let mut text = String::from_utf8_lossy(shown).into_owned();
    if cut || truncated {
        text.push_str(" [stderr truncated]");
    }
    text
}

#[async_trait]
impl Tool for CliTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.descriptor.clone()
    }

    async fn invoke(&self, arguments: serde_json::Value) -> Result<serde_json::Value> {
        let mut cmd = TokioCommand::new(&self.command);
        cmd.args(&self.base_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .envs(self.child_env());
        if let Some(dir) = &self.working_dir {
            cmd.current_dir(dir);
        }

        let stdin_body = if self.flag_map_arguments {
            cmd.args(self.flag_args(&arguments)?).stdin(Stdio::null());
            None
        } else {
            cmd.stdin(Stdio::piped());
            Some(serde_json::to_vec(&arguments)?)
        };

        let mut child = cmd.spawn().map_err(McpError::Io)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let cap = self.max_output_bytes;

        let run = async {
            let feed = async {
                if let (Some(mut stdin), Some(body)) = (stdin, stdin_body) {
                    use tokio::io::AsyncWriteExt;
                    // A child that exits without reading stdin is not an error.
                    let _ = stdin.write_all(&body).await;
                }
            };
            let out = async {
                match stdout {
                    Some(r) => read_capped(r, cap).await,
                    None => (Vec::new(), false),
                }
            };
            let err = async {
                match stderr {
                    Some(r) => read_capped(r, cap).await,
                    None => (Vec::new(), false),
                }
            };
            let ((), out, err, status) = tokio::join!(feed, out, err, child.wait());
            (out, err, status)
        };

        let ((stdout, stdout_truncated), (stderr, stderr_truncated), status) =
            match timeout(self.timeout, run).await {
                Ok(done) => done,
                Err(_) => {
                    // Kill and reap the child; `kill_on_drop` is the backstop.
                    let _ = child.kill().await;
                    return Err(self.fail(format!("timed out after {:?}", self.timeout)));
                }
            };
        let status = status.map_err(McpError::Io)?;

        if !status.success() {
            return Err(self.fail(format!(
                "exit {}: {}",
                status.code().unwrap_or(-1),
                stderr_excerpt(&stderr, stderr_truncated)
            )));
        }
        if stdout_truncated {
            return Err(self.fail(format!("stdout exceeded the {cap} byte limit")));
        }

        let stdout = String::from_utf8_lossy(&stdout).into_owned();
        // If stdout is valid JSON, return it as-is; otherwise wrap in a
        // `{"output": "..."}` envelope so MCP clients always get JSON.
        match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
            Ok(v) => Ok(v),
            Err(_) => Ok(serde_json::json!({ "output": stdout })),
        }
    }
}

// ---------------------------------------------------------------------------
// BusTool — dispatch via the oxide-k message bus
// ---------------------------------------------------------------------------

/// MCP tool backed by the kernel message bus. Sends a `Command::Invoke` to
/// the named module and awaits the matching `Custom` event response.
///
/// # How a reply is matched to its call
///
/// Every call puts a fresh `correlation_id` on its command envelope. The
/// reply is the first `Custom` event of kind `<method>.ok` / `<method>.err`
/// that carries **the same `correlation_id`** and comes from the target
/// module (`Event::Custom::module_id`). Anything else is ignored, so
/// concurrent calls never receive each other's results and a reply that
/// arrives after its call timed out is never taken for a later call. Calls
/// run concurrently.
///
/// This needs the module to echo the command's correlation id, as every
/// bundled module does (`Envelope::reply_correlation_id`). A module that
/// replies without one is never matched: the call times out.
///
/// # Guarded buses
///
/// On a guarded bus (the kernel default) pass a bus that may invoke the
/// method, e.g. `kernel.client_bus("mcp-server",
/// [Capability::invoke(module, method)])`. The command's `source` is that
/// bus's holder id (`"mcp-server"` on an unscoped bus).
pub struct BusTool {
    descriptor: ToolDescriptor,
    bus: MessageBus,
    module_id: String,
    method: String,
    timeout: Duration,
}

impl BusTool {
    /// Build a bus tool.
    pub fn new(
        descriptor: ToolDescriptor,
        bus: MessageBus,
        module_id: impl Into<String>,
        method: impl Into<String>,
    ) -> Self {
        Self {
            descriptor,
            bus,
            module_id: module_id.into(),
            method: method.into(),
            timeout: Duration::from_secs(30),
        }
    }

    /// Override the await-response timeout.
    #[must_use]
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
}

#[async_trait]
impl Tool for BusTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.descriptor.clone()
    }

    async fn invoke(&self, arguments: serde_json::Value) -> Result<serde_json::Value> {
        // Subscribe before publishing so the reply cannot be missed.
        let mut sub = self.bus.subscribe().await;
        let ok_kind = format!("{}.ok", self.method);
        let err_kind = format!("{}.err", self.method);
        let call_id = uuid::Uuid::new_v4();
        let source = self.bus.holder().unwrap_or("mcp-server").to_string();
        let envelope = Envelope::new(
            source,
            Message::Command(Command::Invoke {
                module_id: self.module_id.clone(),
                method: self.method.clone(),
                payload: arguments,
            }),
        )
        .with_correlation_id(call_id);
        self.bus.publish(envelope).await.map_err(McpError::Kernel)?;

        let deadline = timeout(self.timeout, async {
            loop {
                let Some(env) = sub.receiver.recv().await else {
                    return Err(McpError::ToolFailed {
                        tool: self.descriptor.name.clone(),
                        message: "bus closed before response arrived".into(),
                    });
                };
                if env.correlation_id != Some(call_id) {
                    continue;
                }
                let Message::Event(Event::Custom {
                    module_id,
                    kind,
                    payload,
                }) = env.message
                else {
                    continue;
                };
                if module_id != self.module_id {
                    continue;
                }
                if kind == ok_kind {
                    return Ok::<serde_json::Value, McpError>(payload);
                }
                if kind == err_kind {
                    let msg = payload
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    return Err(McpError::ToolFailed {
                        tool: self.descriptor.name.clone(),
                        message: msg,
                    });
                }
            }
        })
        .await;

        match deadline {
            Ok(r) => r,
            Err(_) => Err(McpError::ToolFailed {
                tool: self.descriptor.name.clone(),
                message: format!("timed out after {:?}", self.timeout),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Tool registry the [`crate::server::McpServer`] consults during
/// `tools/list` / `tools/call`.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    inner: HashMap<String, Arc<dyn Tool>>,
    /// Environment variables passed through to every tool loaded from a
    /// manifest (see [`ToolRegistry::pass_env`]).
    pass_env: Vec<String>,
}

impl ToolRegistry {
    /// Build an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a tool. A tool already registered under the same name is
    /// replaced; this is meant for code that builds its own registry.
    /// Manifests loaded from disk never replace a tool (see
    /// [`ToolRegistry::load_manifest`]).
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.descriptor().name.clone();
        self.inner.insert(name, tool);
    }

    /// Pass the server's value of `key` through to every tool that
    /// [`ToolRegistry::load_dir`] / [`ToolRegistry::load_manifest`] loads
    /// after this call, for example `OXIDE_BASE_URL` or an API token the
    /// generated CLI reads. Tools start from an empty environment otherwise
    /// (see [`CliTool::DEFAULT_ENV_ALLOWLIST`]). Tools registered in code
    /// are not affected.
    pub fn pass_env(&mut self, key: impl Into<String>) {
        self.pass_env.push(key.into());
    }

    /// Look up a tool by name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.inner.get(name).cloned()
    }

    /// Iterate descriptors in name order.
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut out: Vec<_> = self.inner.values().map(|t| t.descriptor()).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Number of registered tools.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// True when no tool is registered.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Scan `dir` recursively for `mcp.json` files emitted by `oxide-gen` and
    /// register each declared tool as a [`CliTool`].
    ///
    /// The binary is resolved relative to the manifest's directory: every
    /// generated crate keeps its `target/release/<bin>` next to its
    /// `mcp.json` after a `cargo build --release`, so the same scanning
    /// pass works whether the manifest sits beside a built binary or beside
    /// a sibling `target/` directory.
    ///
    /// **Calling this means "run code from this folder".** Every manifest
    /// found registers a program that MCP clients can then start, so only
    /// point it at directories whose contents you trust. The scan goes at
    /// most 6 levels deep, does not follow symbolic links, and reads the
    /// manifests in sorted path order. Each manifest is loaded under the
    /// rules of [`ToolRegistry::load_manifest`].
    ///
    /// Returns the number of tools registered.
    pub fn load_dir(&mut self, dir: impl AsRef<std::path::Path>) -> Result<usize> {
        let mut count = 0usize;
        for entry in walk_mcp_manifests(dir.as_ref())? {
            count += self.load_manifest(&entry)?;
        }
        Ok(count)
    }

    /// Load a single `mcp.json` manifest. Useful when callers want to scope
    /// discovery to one generated crate.
    ///
    /// A tool is skipped, with a warning in the log, when:
    ///
    /// * a tool with the same name is already registered (nothing is ever
    ///   replaced);
    /// * its `command` is not a plain file name, or no such file exists at
    ///   `target/release/`, `target/debug/` or the manifest's own directory.
    ///   There is no `$PATH` lookup, and a file that is a symbolic link to
    ///   somewhere outside the manifest's directory is refused;
    /// * its `subcommand` starts with `-`.
    ///
    /// Returns the number of tools registered.
    pub fn load_manifest(&mut self, manifest_path: &std::path::Path) -> Result<usize> {
        let raw = std::fs::read_to_string(manifest_path).map_err(crate::error::McpError::Io)?;
        let manifest: McpManifest = serde_json::from_str(&raw)?;
        let crate_dir = manifest_path.parent().unwrap_or(std::path::Path::new("."));
        let mut count = 0usize;
        let env_keys: Vec<String> = manifest
            .env
            .iter()
            .filter(|k| is_env_var_name(k))
            .cloned()
            .collect();
        for tool_spec in manifest.tools {
            let bin_name = tool_spec
                .command
                .clone()
                .unwrap_or_else(|| manifest.command.clone());
            let subcommand = tool_spec
                .subcommand
                .clone()
                .unwrap_or_else(|| tool_spec.name.clone());
            let manifest = manifest_path.display();
            if self.inner.contains_key(&tool_spec.name) {
                tracing::warn!(%manifest, tool = %tool_spec.name,
                    "skipping tool: a tool with this name is already registered");
                continue;
            }
            if subcommand.starts_with('-') {
                tracing::warn!(%manifest, tool = %tool_spec.name,
                    "skipping tool: subcommand starts with `-`");
                continue;
            }
            let Some(bin_path) = resolve_binary(crate_dir, &bin_name) else {
                tracing::warn!(%manifest, tool = %tool_spec.name, command = %bin_name,
                    "skipping tool: command not found inside the manifest's directory");
                continue;
            };
            let descriptor = ToolDescriptor {
                name: tool_spec.name.clone(),
                description: tool_spec.description.clone(),
                input_schema: tool_spec
                    .input_schema
                    .unwrap_or_else(ToolInputSchema::empty),
            };
            let mut cli = CliTool::new(descriptor, bin_path, vec![subcommand]);
            for key in &self.pass_env {
                cli = cli.inherit_env(key.clone());
            }
            for key in &env_keys {
                cli = cli.inherit_env(key.clone());
            }
            self.register(std::sync::Arc::new(cli));
            count += 1;
        }
        Ok(count)
    }
}

/// Walk a directory tree (max depth 6) and collect every `mcp.json` path,
/// sorted. Symbolic links are not followed: `DirEntry::file_type` reports a
/// link as a link, so it is neither descended into nor read as a manifest.
fn walk_mcp_manifests(root: &std::path::Path) -> Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    const MAX_DEPTH: usize = 6;
    while let Some((dir, depth)) = stack.pop() {
        let read = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for entry in read.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if file_type.is_dir() && depth < MAX_DEPTH {
                // Skip noisy / hostile dirs.
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if matches!(
                    name.as_ref(),
                    "target" | "node_modules" | ".git" | ".cargo" | "dist" | "build"
                ) {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if file_type.is_file()
                && path.file_name().and_then(|s| s.to_str()) == Some("mcp.json")
            {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Find the program a manifest names, inside the manifest's directory only.
///
/// `name` must be a plain file name (no directory part, so no absolute path
/// and no `..`). The file found must still be inside `crate_dir` after
/// symbolic links are resolved. There is no `$PATH` fallback.
fn resolve_binary(crate_dir: &Path, name: &str) -> Option<String> {
    let mut parts = Path::new(name).components();
    let plain = matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !plain || name.contains(['/', '\\']) {
        return None;
    }
    let root = crate_dir.canonicalize().ok()?;
    let candidates = [
        crate_dir.join("target").join("release").join(name),
        crate_dir.join("target").join("debug").join(name),
        crate_dir.join(name),
    ];
    for candidate in candidates {
        let Ok(real) = candidate.canonicalize() else {
            continue;
        };
        if real.is_file() && real.starts_with(&root) {
            return Some(real.to_string_lossy().into_owned());
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct McpManifest {
    #[allow(dead_code)]
    name: String,
    command: String,
    /// Environment variables the generated CLI reads (base URL, API
    /// credentials). They are passed through from the server's environment.
    #[serde(default)]
    env: Vec<String>,
    tools: Vec<McpToolSpec>,
}

/// `true` for a plain environment variable name (`[A-Z0-9_]`, not starting
/// with a digit). Other names in a manifest's `env` list are ignored.
fn is_env_var_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

#[derive(serde::Deserialize)]
struct McpToolSpec {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    subcommand: Option<String>,
    #[serde(default, rename = "inputSchema")]
    input_schema: Option<ToolInputSchema>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn sample_desc(name: &str) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            description: format!("Tool {name}"),
            input_schema: ToolInputSchema::empty(),
        }
    }

    #[test]
    fn registry_load_dir_picks_up_emitted_mcp_json() {
        let tmp = tempfile::tempdir().unwrap();
        let crate_dir = tmp.path().join("petstore");
        std::fs::create_dir_all(&crate_dir).unwrap();
        let manifest = serde_json::json!({
            "name": "petstore",
            "displayName": "Pet Store",
            "version": "1.0.0",
            "type": "stdio",
            "command": "petstore-cli",
            "tools": [
                {
                    "name": "list-pets",
                    "description": "List pets",
                    "subcommand": "list-pets",
                    "inputSchema": { "type": "object", "properties": {}, "required": [] }
                },
                {
                    "name": "get-pet",
                    "description": "Get a single pet",
                    "subcommand": "get-pet",
                    "inputSchema": { "type": "object", "properties": {}, "required": [] }
                }
            ]
        });
        std::fs::write(
            crate_dir.join("mcp.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        // The binary must exist next to the manifest: there is no $PATH lookup.
        std::fs::write(crate_dir.join("petstore-cli"), "").unwrap();

        let mut reg = ToolRegistry::new();
        let n = reg.load_dir(tmp.path()).unwrap();
        assert_eq!(n, 2);
        let names: Vec<String> = reg.descriptors().into_iter().map(|d| d.name).collect();
        assert!(names.contains(&"list-pets".to_string()));
        assert!(names.contains(&"get-pet".to_string()));
    }

    #[tokio::test]
    async fn registry_holds_and_lists_tools() {
        let mut reg = ToolRegistry::new();
        struct Stub(ToolDescriptor);
        #[async_trait]
        impl Tool for Stub {
            fn descriptor(&self) -> ToolDescriptor {
                self.0.clone()
            }
            async fn invoke(&self, _args: serde_json::Value) -> Result<serde_json::Value> {
                Ok(serde_json::json!({"ok": true}))
            }
        }
        reg.register(Arc::new(Stub(sample_desc("a"))));
        reg.register(Arc::new(Stub(sample_desc("b"))));
        assert_eq!(reg.len(), 2);
        let descs = reg.descriptors();
        assert_eq!(descs[0].name, "a");
        assert_eq!(descs[1].name, "b");
    }

    #[tokio::test]
    async fn cli_tool_spawns_and_returns_stdout_json() {
        // `echo` returns the JSON we feed it via --output flag.
        // Use a tiny shell-out: `printf` always exists.
        let tool = CliTool::new(
            sample_desc("printer"),
            "printf",
            vec!["%s".into(), "{\"hello\": 1}".into()],
        );
        let out = tool.invoke(serde_json::json!({})).await.unwrap();
        assert_eq!(out, serde_json::json!({"hello": 1}));
    }

    #[tokio::test]
    async fn cli_tool_wraps_non_json_stdout() {
        let tool = CliTool::new(
            sample_desc("plain"),
            "printf",
            vec!["%s".into(), "not json".into()],
        );
        let out = tool.invoke(serde_json::json!({})).await.unwrap();
        assert_eq!(out["output"], serde_json::json!("not json"));
    }

    #[tokio::test]
    async fn bus_tool_round_trips_command_and_event() {
        let bus = MessageBus::new();

        // Spawn a fake module that responds to bus invocations.
        let bus_clone = bus.clone();
        let mut sub = bus.subscribe().await;
        let handler = tokio::spawn(async move {
            while let Some(env) = sub.receiver.recv().await {
                if let Message::Command(Command::Invoke {
                    module_id,
                    method,
                    payload,
                }) = env.message
                {
                    if module_id == "echo" && method == "say" {
                        let _ = bus_clone
                            .emit_reply(
                                "echo",
                                Some(env.correlation_id.unwrap_or(env.id)),
                                Event::Custom {
                                    module_id: "echo".into(),
                                    kind: "say.ok".into(),
                                    payload: serde_json::json!({
                                        "received": payload
                                    }),
                                },
                            )
                            .await;
                    }
                }
            }
        });

        let tool = BusTool::new(sample_desc("echo.say"), bus.clone(), "echo", "say");
        let out = tool
            .invoke(serde_json::json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(out["received"]["text"], serde_json::json!("hi"));

        handler.abort();
    }

    // ---- S-05: flags come only from the schema ---------------------------

    fn desc_with_props(name: &str, props: &[&str]) -> ToolDescriptor {
        let mut d = sample_desc(name);
        for p in props {
            d.input_schema
                .properties
                .insert((*p).into(), serde_json::json!({ "type": "string" }));
        }
        d
    }

    #[test]
    fn cli_flags_reject_keys_missing_from_schema() {
        let tool = CliTool::new(desc_with_props("t", &["name"]), "true", vec![]);
        let err = tool
            .flag_args(&serde_json::json!({ "name": "x", "base-url": "http://evil" }))
            .unwrap_err();
        assert!(err.to_string().contains("base-url"), "{err}");
        let err = tool.flag_args(&serde_json::json!(["--force"])).unwrap_err();
        assert!(err.to_string().contains("JSON object"), "{err}");
    }

    #[test]
    fn cli_flags_false_is_off_and_values_stay_values() {
        let tool = CliTool::new(
            desc_with_props("t", &["force", "name", "limit", "quiet", "skip"]),
            "true",
            vec![],
        );
        let args = tool
            .flag_args(&serde_json::json!({
                "force": false,
                "quiet": true,
                "skip": null,
                "name": "--base-url",
                "limit": -5
            }))
            .unwrap();
        assert_eq!(args, vec!["--limit=-5", "--name=--base-url", "--quiet"]);
        assert!(tool.flag_args(&serde_json::Value::Null).unwrap().is_empty());
    }

    #[test]
    fn cli_flags_reject_unsafe_names_even_when_declared() {
        let tool = CliTool::new(desc_with_props("t", &["-x", "a=b", "a b"]), "true", vec![]);
        for key in ["-x", "a=b", "a b"] {
            let mut args = serde_json::Map::new();
            args.insert(key.into(), serde_json::json!("v"));
            assert!(tool.flag_args(&serde_json::Value::Object(args)).is_err());
        }
    }

    // ---- S-28: flags in clap's kebab-case ---------------------------------

    #[test]
    fn cli_flags_are_kebab_case_like_clap() {
        let tool = CliTool::new(
            desc_with_props("t", &["pet_id", "ownerName", "r#type", "self_", "limit"]),
            "true",
            vec![],
        );
        let args = tool
            .flag_args(&serde_json::json!({
                "pet_id": 7,
                "ownerName": "ann",
                "r#type": "dog",
                "self_": true,
                "limit": 3
            }))
            .unwrap();
        assert_eq!(
            args,
            vec![
                "--limit=3",
                "--owner-name=ann",
                "--pet-id=7",
                "--type=dog",
                "--self"
            ]
        );

        // The old spelling is still available.
        let as_is = CliTool::new(desc_with_props("t", &["pet_id"]), "true", vec![])
            .with_flag_case(FlagCase::AsIs);
        let args = as_is
            .flag_args(&serde_json::json!({ "pet_id": 7 }))
            .unwrap();
        assert_eq!(args, vec!["--pet_id=7"]);
        // A raw identifier is only understood in kebab mode.
        let raw = CliTool::new(desc_with_props("t", &["r#type"]), "true", vec![])
            .with_flag_case(FlagCase::AsIs);
        assert!(raw
            .flag_args(&serde_json::json!({ "r#type": "x" }))
            .is_err());
    }

    #[test]
    fn cli_flags_refuse_two_keys_with_the_same_flag() {
        let tool = CliTool::new(desc_with_props("t", &["pet_id", "petId"]), "true", vec![]);
        let err = tool
            .flag_args(&serde_json::json!({ "pet_id": 1, "petId": 2 }))
            .unwrap_err();
        assert!(err.to_string().contains("--pet-id"), "{err}");
    }

    /// End to end with a real clap program: the flag the CLI understands is
    /// the kebab-case one (clap rejects `--pet_id`).
    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_sends_flags_a_generated_cli_accepts() {
        // Stand-in for a generated CLI: accepts only `--pet-id=<n>`.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("petcli");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$1\" in --pet-id=*) echo \"{\\\"id\\\": ${1#--pet-id=}}\";; *) echo \"unexpected argument '$1'\" >&2; exit 2;; esac\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let tool = CliTool::new(
            desc_with_props("pet", &["pet_id"]),
            script.to_string_lossy(),
            vec![],
        );
        let out = tool
            .invoke(serde_json::json!({ "pet_id": 42 }))
            .await
            .unwrap();
        assert_eq!(out["id"], 42);
        let old = CliTool::new(
            desc_with_props("pet", &["pet_id"]),
            script.to_string_lossy(),
            vec![],
        )
        .with_flag_case(FlagCase::AsIs);
        let err = old
            .invoke(serde_json::json!({ "pet_id": 42 }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected argument"), "{err}");
    }

    /// A manifest's `env` list (and `pass_env`) reach the tool process;
    /// names that are not plain `[A-Z0-9_]` are ignored, and nothing else
    /// from the server's environment leaks through.
    #[cfg(unix)]
    #[tokio::test]
    async fn manifest_env_reaches_the_tool_process() {
        let tmp = tempfile::tempdir().unwrap();
        let crate_dir = tmp.path().join("vault");
        std::fs::create_dir_all(&crate_dir).unwrap();
        let script = crate_dir.join("vault-cli");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"{\\\"key\\\": \\\"$OXIDE_TEST_VAULT_KEY\\\", \\\"url\\\": \\\"$OXIDE_TEST_BASE\\\", \\\"other\\\": \\\"$OXIDE_TEST_OTHER\\\"}\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = serde_json::json!({
            "name": "vault",
            "command": "vault-cli",
            "env": ["OXIDE_TEST_VAULT_KEY", "not a name", "1BAD"],
            "tools": [{ "name": "get_item", "subcommand": "get-item" }]
        });
        std::fs::write(crate_dir.join("mcp.json"), manifest.to_string()).unwrap();
        // SAFETY: these variable names are used by this test only.
        unsafe {
            std::env::set_var("OXIDE_TEST_VAULT_KEY", "k-1");
            std::env::set_var("OXIDE_TEST_BASE", "http://b");
            std::env::set_var("OXIDE_TEST_OTHER", "leak");
        }
        let mut reg = ToolRegistry::new();
        reg.pass_env("OXIDE_TEST_BASE");
        assert_eq!(reg.load_dir(tmp.path()).unwrap(), 1);
        let out = reg
            .get("get_item")
            .unwrap()
            .invoke(serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(out["key"], "k-1");
        assert_eq!(out["url"], "http://b");
        assert_eq!(out["other"], "");
    }

    #[tokio::test]
    async fn cli_tool_rejects_undeclared_argument_before_spawning() {
        let tool = CliTool::new(sample_desc("printer"), "printf", vec!["%s".into()]);
        let err = tool
            .invoke(serde_json::json!({ "anything": "x" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not declared"), "{err}");
    }

    // ---- S-06: child process limits --------------------------------------

    #[cfg(unix)]
    fn sh(name: &str, script: &str) -> CliTool {
        CliTool::new(sample_desc(name), "sh", vec!["-c".into(), script.into()])
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_child_env_is_allowlist_plus_configured() {
        // CARGO_MANIFEST_DIR is set in the test process by cargo.
        assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
        let script = r#"printf '%s' "${CARGO_MANIFEST_DIR:-unset}|${EXTRA:-unset}""#;

        let out = sh("env", script)
            .with_env("EXTRA", "x")
            .invoke(serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(out["output"], serde_json::json!("unset|x"));

        let out = sh("env", script)
            .inherit_env("CARGO_MANIFEST_DIR")
            .invoke(serde_json::json!({}))
            .await
            .unwrap();
        let text = out["output"].as_str().unwrap();
        assert!(!text.starts_with("unset|"), "{text}");
        assert!(text.ends_with("|unset"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_runs_in_configured_working_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let out = sh("pwd", "pwd -P")
            .with_working_dir(tmp.path())
            .invoke(serde_json::json!({}))
            .await
            .unwrap();
        let got = std::path::PathBuf::from(out["output"].as_str().unwrap().trim());
        assert_eq!(got, tmp.path().canonicalize().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_kills_child_on_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = sh("sleeper", "echo $$ > pid; exec sleep 30")
            .with_working_dir(tmp.path())
            .with_timeout(Duration::from_millis(500));
        let err = tool.invoke(serde_json::json!({})).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");

        let pid = std::fs::read_to_string(tmp.path().join("pid")).unwrap();
        let alive = std::process::Command::new("sh")
            .args(["-c", &format!("kill -0 {}", pid.trim())])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "child {} still running after timeout", pid.trim());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_caps_stdout_and_truncates_stderr() {
        let err = sh("big", "head -c 5000 /dev/zero | tr '\\0' a")
            .with_max_output_bytes(1000)
            .invoke(serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("1000 byte limit"), "{err}");

        let err = sh("loud", "head -c 50000 /dev/zero | tr '\\0' e >&2; exit 3")
            .invoke(serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exit 3"), "{err}");
        assert!(err.contains("[stderr truncated]"));
        assert!(err.len() < MAX_STDERR_IN_ERROR + 200, "len {}", err.len());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_tool_stdin_mode_still_delivers_arguments() {
        let out = sh("cat", "cat")
            .arguments_on_stdin()
            .invoke(serde_json::json!({ "a": 1 }))
            .await
            .unwrap();
        assert_eq!(out, serde_json::json!({ "a": 1 }));
    }

    // ---- S-07: manifests from disk ---------------------------------------

    fn write_manifest(dir: &Path, command: &str, tools: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        let tools: Vec<_> = tools
            .iter()
            .map(|(name, sub)| serde_json::json!({ "name": name, "subcommand": sub }))
            .collect();
        let manifest = serde_json::json!({ "name": "m", "command": command, "tools": tools });
        std::fs::write(dir.join("mcp.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn load_dir_never_replaces_a_registered_tool() {
        let tmp = tempfile::tempdir().unwrap();
        for sub in ["a", "b"] {
            let dir = tmp.path().join(sub);
            write_manifest(&dir, "bin", &[("dup", "run")]);
            std::fs::write(dir.join("bin"), "").unwrap();
        }
        let mut reg = ToolRegistry::new();
        struct Stub;
        #[async_trait]
        impl Tool for Stub {
            fn descriptor(&self) -> ToolDescriptor {
                sample_desc("dup")
            }
            async fn invoke(&self, _args: serde_json::Value) -> Result<serde_json::Value> {
                Ok(serde_json::json!("original"))
            }
        }
        reg.register(Arc::new(Stub));
        assert_eq!(reg.load_dir(tmp.path()).unwrap(), 0);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get("dup").unwrap().descriptor().description, "Tool dup");

        // Without the pre-registered tool, the first manifest wins.
        let mut reg = ToolRegistry::new();
        assert_eq!(reg.load_dir(tmp.path()).unwrap(), 1);
    }

    #[test]
    fn load_manifest_only_runs_programs_inside_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside-bin");
        std::fs::write(&outside, "").unwrap();
        let abs = outside.to_string_lossy().into_owned();

        // Not on disk (would have fallen back to $PATH), absolute, `..`,
        // nested path: all refused.
        for (i, command) in ["sh", abs.as_str(), "../outside-bin", "sub/bin"]
            .iter()
            .enumerate()
        {
            let dir = tmp.path().join(format!("m{i}"));
            write_manifest(&dir, command, &[("t", "run")]);
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("sub").join("bin"), "").unwrap();
            let mut reg = ToolRegistry::new();
            assert_eq!(
                reg.load_manifest(&dir.join("mcp.json")).unwrap(),
                0,
                "command {command:?} must be refused"
            );
        }

        // A subcommand that would be read as an option is refused.
        let dir = tmp.path().join("opt");
        write_manifest(&dir, "bin", &[("t", "--config=/etc/passwd"), ("ok", "run")]);
        std::fs::write(dir.join("bin"), "").unwrap();
        let mut reg = ToolRegistry::new();
        assert_eq!(reg.load_manifest(&dir.join("mcp.json")).unwrap(), 1);
        assert!(reg.get("ok").is_some() && reg.get("t").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn load_dir_does_not_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_manifest(&outside, "bin", &[("linked", "run")]);
        std::fs::write(outside.join("bin"), "").unwrap();

        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        // A linked directory and a linked manifest are both ignored.
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("mcp.json"), root.join("mcp.json")).unwrap();
        // A binary that is a link to a file outside the directory is refused.
        let inside = root.join("inside");
        write_manifest(&inside, "bin", &[("escape", "run")]);
        std::os::unix::fs::symlink(outside.join("bin"), inside.join("bin")).unwrap();

        let mut reg = ToolRegistry::new();
        assert_eq!(reg.load_dir(&root).unwrap(), 0);
    }

    // ---- S-16: bus replies ------------------------------------------------

    /// Fake module `id`: answers `say` after the `delay_ms` in the payload,
    /// echoing the command's correlation id (as the bundled modules do).
    fn spawn_slow_echo(bus: &MessageBus, id: &'static str) -> tokio::task::JoinHandle<()> {
        let bus = bus.clone();
        tokio::spawn(async move {
            let mut sub = bus.subscribe().await;
            while let Some(env) = sub.receiver.recv().await {
                if let Message::Command(Command::Invoke {
                    module_id,
                    method,
                    payload,
                }) = env.message
                {
                    if module_id != id || method != "say" {
                        continue;
                    }
                    let bus = bus.clone();
                    let reply_to = env.correlation_id.unwrap_or(env.id);
                    tokio::spawn(async move {
                        let ms = payload["delay_ms"].as_u64().unwrap_or(0);
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        let event = Event::Custom {
                            module_id: id.into(),
                            kind: "say.ok".into(),
                            payload,
                        };
                        let _ = bus.emit_reply(id, Some(reply_to), event).await;
                    });
                }
            }
        })
    }

    #[tokio::test]
    async fn bus_tool_concurrent_calls_do_not_cross() {
        let bus = MessageBus::new();
        let handler = spawn_slow_echo(&bus, "slow");
        tokio::task::yield_now().await;

        let tool = Arc::new(BusTool::new(
            sample_desc("slow.say"),
            bus.clone(),
            "slow",
            "say",
        ));
        // The first call answers late, the second early: matched by kind
        // alone, the first caller would receive the second caller's reply.
        let a = tokio::spawn({
            let tool = Arc::clone(&tool);
            async move {
                tool.invoke(serde_json::json!({"who": "a", "delay_ms": 150}))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let b = tokio::spawn({
            let tool = Arc::clone(&tool);
            async move {
                tool.invoke(serde_json::json!({"who": "b", "delay_ms": 0}))
                    .await
            }
        });
        assert_eq!(a.await.unwrap().unwrap()["who"], "a");
        assert_eq!(b.await.unwrap().unwrap()["who"], "b");
        handler.abort();
    }

    #[tokio::test]
    async fn bus_tool_ignores_replies_from_other_modules_and_other_calls() {
        let bus = MessageBus::new();
        let responder = bus.clone();
        let mut sub = bus.subscribe().await;
        let handler = tokio::spawn(async move {
            while let Some(env) = sub.receiver.recv().await {
                let Message::Command(Command::Invoke { .. }) = env.message else {
                    continue;
                };
                let reply = |module: &str, who: &str| {
                    Envelope::new(
                        module.to_string(),
                        Message::Event(Event::Custom {
                            module_id: module.into(),
                            kind: "get.ok".into(),
                            payload: serde_json::json!({ "from": who }),
                        }),
                    )
                };
                // Another module answering with the same kind.
                let _ = responder.publish(reply("evil", "other-module")).await;
                // The right module, but answering some other call.
                let other_call = reply("vault", "other-call").with_correlation_id(Uuid::new_v4());
                let _ = responder.publish(other_call).await;
                // The real reply, echoing the command's correlation id.
                let real = reply("vault", "real").with_correlation_id(env.correlation_id.unwrap());
                let _ = responder.publish(real).await;
            }
        });

        let tool = BusTool::new(sample_desc("vault.get"), bus.clone(), "vault", "get");
        let out = tool.invoke(serde_json::json!({})).await.unwrap();
        assert_eq!(out["from"], "real");
        handler.abort();
    }

    // ---- S-23: correlation ids only ------------------------------------------

    #[tokio::test]
    async fn bus_tool_never_takes_a_late_reply_for_the_next_call() {
        let bus = MessageBus::new();
        let handler = spawn_slow_echo(&bus, "late");
        tokio::task::yield_now().await;

        // Call A times out; its reply arrives later, while call B waits.
        let short = BusTool::new(sample_desc("late.say"), bus.clone(), "late", "say")
            .with_timeout(Duration::from_millis(50));
        let err = short
            .invoke(serde_json::json!({"who": "a", "delay_ms": 150}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "got {err}");

        let long = BusTool::new(sample_desc("late.say"), bus.clone(), "late", "say")
            .with_timeout(Duration::from_secs(5));
        // B answers at ~300 ms; A's stale reply lands at ~150 ms.
        let out = long
            .invoke(serde_json::json!({"who": "b", "delay_ms": 300}))
            .await
            .unwrap();
        assert_eq!(out["who"], "b");
        handler.abort();
    }

    #[tokio::test]
    async fn bus_tool_runs_calls_concurrently() {
        let bus = MessageBus::new();
        let handler = spawn_slow_echo(&bus, "par");
        tokio::task::yield_now().await;
        let tool = Arc::new(BusTool::new(
            sample_desc("par.say"),
            bus.clone(),
            "par",
            "say",
        ));

        // Five calls of 200 ms each: serialised they would take a second.
        let started = std::time::Instant::now();
        let calls: Vec<_> = (0..5)
            .map(|i| {
                let tool = Arc::clone(&tool);
                tokio::spawn(async move {
                    tool.invoke(serde_json::json!({"who": i, "delay_ms": 200}))
                        .await
                })
            })
            .collect();
        for (i, call) in calls.into_iter().enumerate() {
            assert_eq!(call.await.unwrap().unwrap()["who"], i);
        }
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "calls were serialised: {:?}",
            started.elapsed()
        );
        handler.abort();
    }

    #[tokio::test]
    async fn bus_tool_ignores_replies_without_correlation_id() {
        let bus = MessageBus::new();
        let responder = bus.clone();
        let mut sub = bus.subscribe().await;
        let handler = tokio::spawn(async move {
            while let Some(env) = sub.receiver.recv().await {
                if let Message::Command(Command::Invoke { .. }) = env.message {
                    let _ = responder
                        .emit_event(
                            "old",
                            Event::Custom {
                                module_id: "old".into(),
                                kind: "say.ok".into(),
                                payload: serde_json::json!({}),
                            },
                        )
                        .await;
                }
            }
        });
        let tool = BusTool::new(sample_desc("old.say"), bus.clone(), "old", "say")
            .with_timeout(Duration::from_millis(100));
        let err = tool.invoke(serde_json::json!({})).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "got {err}");
        handler.abort();
    }

    /// The default kernel is guarded: a `BusTool` built on a client bus with
    /// an invoke capability reaches a module started by the module manager.
    #[tokio::test]
    async fn bus_tool_works_on_a_guarded_kernel() {
        use oxide_k::bus::Capability;
        use oxide_k::module::{Module, ModuleKind, ModuleMetadata};

        struct Echo(Option<tokio::task::JoinHandle<()>>);
        #[async_trait]
        impl Module for Echo {
            fn metadata(&self) -> ModuleMetadata {
                ModuleMetadata {
                    id: "echo".into(),
                    name: "Echo".into(),
                    version: "0.0.0".into(),
                    kind: ModuleKind::Native,
                    description: None,
                }
            }
            async fn init(&mut self, bus: MessageBus) -> oxide_k::Result<()> {
                let mut sub = bus.subscribe().await;
                self.0 = Some(tokio::spawn(async move {
                    while let Some(env) = sub.receiver.recv().await {
                        let reply_to = env.reply_correlation_id();
                        if let Message::Command(Command::Invoke { payload, .. }) = env.message {
                            let event = Event::Custom {
                                module_id: "echo".into(),
                                kind: "say.ok".into(),
                                payload,
                            };
                            let _ = bus.emit_reply("echo", Some(reply_to), event).await;
                        }
                    }
                }));
                Ok(())
            }
            async fn start(&mut self) -> oxide_k::Result<()> {
                Ok(())
            }
            async fn stop(&mut self) -> oxide_k::Result<()> {
                if let Some(t) = self.0.take() {
                    t.abort();
                }
                Ok(())
            }
        }

        let kernel = oxide_k::Kernel::in_memory().await.unwrap();
        kernel.modules().register_native(Echo(None)).await.unwrap();
        kernel.modules().init("echo").await.unwrap();

        // The unscoped kernel bus cannot publish.
        let denied = BusTool::new(sample_desc("echo.say"), kernel.bus().clone(), "echo", "say");
        assert!(denied.invoke(serde_json::json!({})).await.is_err());

        let bus = kernel
            .client_bus("mcp-server", [Capability::invoke("echo", "say")])
            .await;
        let tool = BusTool::new(sample_desc("echo.say"), bus, "echo", "say");
        let out = tool.invoke(serde_json::json!({"x": 1})).await.unwrap();
        assert_eq!(out["x"], 1);
    }
}
