//! Escaping and sanitising helpers shared by every emitter.
//!
//! Everything in an [`ApiSpec`] is untrusted: it comes from a spec file that
//! may have been written by someone else. The emitters write that text into
//! Rust source, TOML, YAML and Markdown, so each value must be made safe for
//! the place it lands in:
//!
//! * [`harden`] rewrites the spec so every value used as *code* (identifiers,
//!   type expressions, the crate name, the version) is valid for that role.
//! * [`rust_str`], [`toml_str`], [`yaml_str`] quote a value as a string
//!   literal of the target language.
//! * [`comment_inline`], [`doc_lines`], [`md_code`] make text safe inside
//!   comments and Markdown code spans; `skill::untrusted` neutralises spec
//!   text shown to agents in `SKILL.md`.
//! * [`rust_format_literal`] escapes text that sits inside a `format!`
//!   template.

use crate::ir::{ApiKind, ApiSpec, Field, Operation, Param, ParamLocation, ProtoBundle, TypeDef};

/// Version used when the spec's version is not valid semver.
pub(crate) const DEFAULT_VERSION: &str = "0.1.0";

/// Type used when a type expression from the IR is not a plain Rust type.
const FALLBACK_TYPE: &str = "serde_json::Value";

/// Rust keywords (strict and reserved). Mirrors `parsers::naming`.
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "Self", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "union",
];

/// Keywords that cannot be written as raw identifiers (`r#self` is an error).
const NON_RAW_KEYWORDS: &[&str] = &["self", "Self", "super", "crate"];

pub(crate) fn is_rust_keyword(s: &str) -> bool {
    RUST_KEYWORDS.contains(&s)
}

// ---------------------------------------------------------------------------
// String literals
// ---------------------------------------------------------------------------

/// Quote `s` as a Rust string literal, including the surrounding quotes.
pub(crate) fn rust_str(s: &str) -> String {
    // `Debug` for `str` escapes quotes, backslashes and control characters
    // using escapes that are valid Rust source.
    format!("{s:?}")
}

/// Escape `s` for use inside a Rust `format!` template literal (without the
/// surrounding quotes): string-literal escapes plus doubled braces.
pub(crate) fn rust_format_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '{' => out.push_str("{{"),
            '}' => out.push_str("}}"),
            other => {
                // Escape one char at a time so the braces of `\u{..}`
                // escapes are not doubled.
                let piece = rust_str(other.encode_utf8(&mut [0u8; 4]));
                out.push_str(&piece[1..piece.len() - 1]);
            }
        }
    }
    out
}

/// Quote `s` as a TOML basic string, including the surrounding quotes.
pub(crate) fn toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render `s` as a single-line YAML scalar. Plain when it is obviously safe,
/// double-quoted (JSON style, which YAML accepts) otherwise.
pub(crate) fn yaml_str(s: &str) -> String {
    let plain_ok = s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && !s.ends_with(' ')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | ',' | '/'));
    if plain_ok {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{:04X}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Comments and Markdown
// ---------------------------------------------------------------------------

fn is_line_break_like(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Make `s` safe as part of one comment or Markdown line: every line break
/// and control character becomes a space, so the text cannot end the line.
pub(crate) fn comment_inline(s: &str) -> String {
    s.chars()
        .map(|c| if is_line_break_like(c) { ' ' } else { c })
        .collect()
}

/// Split free text into lines that are safe after `///` or `//!`.
///
/// Besides removing line breaks, this stops the text from opening a code
/// block: `rustdoc` compiles and runs code blocks in doc comments as tests,
/// so a fenced or indented block in a spec description would be executed by
/// `cargo test` in the generated crate.
pub(crate) fn doc_lines(text: &str) -> Vec<String> {
    text.lines()
        .flat_map(|line| line.split(['\r', '\u{2028}', '\u{2029}', '\u{85}']))
        .map(|line| {
            comment_inline(line)
                .trim()
                .replace("```", "'''")
                .replace("~~~", "---")
        })
        .collect()
}

/// Text for the inside of a Markdown or rustdoc `code span`.
pub(crate) fn md_code(s: &str) -> String {
    comment_inline(s).replace('`', "'")
}

// ---------------------------------------------------------------------------
// Identifiers, types, names, versions
// ---------------------------------------------------------------------------

/// Make `s` a valid Rust identifier. A valid identifier (optionally with a
/// `r#` prefix) is returned unchanged.
pub(crate) fn rust_ident(s: &str) -> String {
    let (was_raw, body) = match s.strip_prefix("r#") {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let mut out: String = body
        .chars()
        .map(|c| {
            if c == '_' || c.is_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out == "_" {
        out = "field".to_string();
    }
    if out.chars().next().is_some_and(|c| c.is_numeric()) {
        out.insert(0, '_');
    }
    if NON_RAW_KEYWORDS.contains(&out.as_str()) {
        format!("{out}_")
    } else if is_rust_keyword(&out) || was_raw {
        format!("r#{out}")
    } else {
        out
    }
}

/// Like [`rust_ident`] but never produces a raw identifier, for places where
/// the name is glued to other text (`{name}Client`) or names a type.
pub(crate) fn plain_ident(s: &str) -> String {
    let id = rust_ident(s.strip_prefix("r#").unwrap_or(s));
    match id.strip_prefix("r#") {
        Some(kw) => format!("{kw}_"),
        None => id,
    }
}

/// Accept only plain Rust type expressions: a `::`-separated path of
/// identifiers with optional generic arguments, nested to any depth
/// (`Vec<Option<foo::Bar>>`, `std::collections::HashMap<String, Vec<u8>>`).
/// Anything else becomes `serde_json::Value`.
pub(crate) fn rust_type(s: &str) -> String {
    if is_plain_type(s) {
        s.to_string()
    } else {
        FALLBACK_TYPE.to_string()
    }
}

fn is_plain_type(s: &str) -> bool {
    let (path, args) = match s.find('<') {
        Some(open) => {
            let Some(inner) = s[open + 1..].strip_suffix('>') else {
                return false;
            };
            (&s[..open], Some(inner))
        }
        None => (s, None),
    };
    let path_ok = path.split("::").all(|seg| {
        !seg.is_empty()
            && !seg.starts_with(|c: char| c.is_numeric())
            && seg.chars().all(|c| c == '_' || c.is_alphanumeric())
            && seg != "_"
            && !is_rust_keyword(seg)
    });
    path_ok
        && args.is_none_or(|args| {
            split_generic_args(args).is_some_and(|a| a.iter().all(|arg| is_plain_type(arg)))
        })
}

/// Split `A, B<C, D>` at the commas that are not inside `<>`. Arguments are
/// separated by `, ` exactly; `None` when the brackets do not balance.
fn split_generic_args(s: &str) -> Option<Vec<&str>> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                args.push(&s[start..i]);
                start = i + 1 + usize::from(s[i + 1..].starts_with(' '));
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    args.push(s.get(start..)?);
    Some(args)
}

/// A `::`-separated module path as `prost-build` writes it: plain
/// identifiers, raw identifiers (`r#type`) and `self_`-style escapes.
pub(crate) fn is_module_path(s: &str) -> bool {
    s.split("::").all(|seg| {
        let (raw, body) = match seg.strip_prefix("r#") {
            Some(body) => (true, body),
            None => (false, seg),
        };
        !body.is_empty()
            && body != "_"
            && !body.starts_with(|c: char| c.is_numeric())
            && body.chars().all(|c| c == '_' || c.is_alphanumeric())
            && if raw {
                is_rust_keyword(body) && !NON_RAW_KEYWORDS.contains(&body)
            } else {
                !is_rust_keyword(body)
            }
    })
}

/// Make `s` usable both as a Cargo package name (after `_` → `-`) and as a
/// Rust crate identifier. Valid names are returned unchanged.
pub(crate) fn crate_ident(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.trim_matches('_').is_empty() {
        out = "generated".to_string();
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    if is_rust_keyword(&out) {
        out.push_str("_api");
    }
    out
}

/// Return `s` if it is a valid semantic version, pad `1` / `1.2` to three
/// numeric parts, and fall back to [`DEFAULT_VERSION`] for everything else.
pub(crate) fn semver_or_default(s: &str) -> String {
    if is_semver(s) {
        return s.to_string();
    }
    let parts: Vec<&str> = s.split('.').collect();
    if (1..=2).contains(&parts.len()) && parts.iter().all(|p| is_numeric_ident(p)) {
        let mut padded = parts.join(".");
        for _ in parts.len()..3 {
            padded.push_str(".0");
        }
        return padded;
    }
    DEFAULT_VERSION.to_string()
}

fn is_numeric_ident(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 18
        && p.bytes().all(|b| b.is_ascii_digit())
        && (p == "0" || !p.starts_with('0'))
}

fn is_semver(s: &str) -> bool {
    let (rest, build) = match s.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (s, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let core_parts: Vec<&str> = core.split('.').collect();
    let ident_chars =
        |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    core_parts.len() == 3
        && core_parts.iter().all(|p| is_numeric_ident(p))
        && pre.is_none_or(|p| {
            p.split('.').all(|id| {
                ident_chars(id) && (!id.bytes().all(|b| b.is_ascii_digit()) || is_numeric_ident(id))
            })
        })
        && build.is_none_or(|b| b.split('.').all(ident_chars))
}

// ---------------------------------------------------------------------------
// Whole-spec hardening
// ---------------------------------------------------------------------------

/// Return a copy of `spec` in which every value the emitters use as code is
/// valid for that role. Values that are already valid are left as they are,
/// so hardening twice gives the same result as hardening once.
pub(crate) fn harden(spec: &ApiSpec) -> ApiSpec {
    let mut spec = spec.clone();
    spec.name = crate_ident(&spec.name);
    spec.version = semver_or_default(&spec.version);

    for td in &mut spec.types {
        match td {
            TypeDef::Struct { name, fields, .. } => {
                *name = plain_ident(name);
                for f in fields {
                    harden_field(f);
                }
            }
            TypeDef::Enum { name, variants, .. } => {
                *name = plain_ident(name);
                for v in variants {
                    let fixed = plain_ident(&v.name);
                    if fixed != v.name && v.serde_rename.is_none() {
                        v.serde_rename = Some(v.name.clone());
                    }
                    v.name = fixed;
                }
            }
            TypeDef::Alias { name, target } => {
                *name = plain_ident(name);
                *target = rust_type(target);
            }
        }
    }

    for op in &mut spec.operations {
        harden_operation(op);
    }
    spec.proto = spec.proto.take().and_then(harden_proto_bundle);
    normalize(&mut spec);
    spec
}

// ---------------------------------------------------------------------------
// Making the IR compile
// ---------------------------------------------------------------------------

/// Single-segment type names the generated code may use without defining.
const BUILTIN_TYPES: &[&str] = &[
    "String", "bool", "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "f32",
    "f64", "usize", "isize", "Vec", "Option", "Box",
];

/// Names a spec type must not take: the generated `lib.rs` / `main.rs`
/// define or import them, or they would shadow the Rust prelude.
pub(crate) const RESERVED_TYPE_NAMES: &[&str] = &[
    "Client",
    "Serialize",
    "Deserialize",
    "Cli",
    "Command",
    "Parser",
    "Subcommand",
    "Option",
    "Vec",
    "String",
    "Box",
    "Result",
    "Some",
    "None",
    "Ok",
    "Err",
];

/// Local variables of the generated method bodies. A parameter with one of
/// these names would be shadowed before it is used.
const RESERVED_LOCALS: &[&str] = &[
    "url",
    "req",
    "response",
    "parsed",
    "query",
    "vars",
    "envelope",
    "data",
    "client",
    "msg",
    "ws_url",
    "ws_stream",
    "write",
    "read",
    "init_msg",
    "payload",
    "sub_msg",
    "sub_text",
    "stream",
    "req_stream",
    "result",
    "cli",
];

/// Rewrite the single-segment type names in a type expression. `f` gets the
/// name and whether generic arguments follow it (`Vec<…>`), and returns the
/// replacement, or `None` to keep the name. Paths (`serde_json::Value`) are
/// left alone.
fn map_type_names(expr: &str, f: &mut dyn FnMut(&str, bool) -> Option<String>) -> String {
    let mut out = String::with_capacity(expr.len());
    let mut token = String::new();
    let mut flush = |token: &mut String, out: &mut String, generic: bool| {
        if !token.is_empty() {
            match (!token.contains("::")).then(|| f(token, generic)).flatten() {
                Some(replacement) => out.push_str(&replacement),
                None => out.push_str(token),
            }
            token.clear();
        }
    };
    for c in expr.chars() {
        if c == '_' || c == ':' || c.is_alphanumeric() {
            token.push(c);
        } else {
            flush(&mut token, &mut out, c == '<');
            out.push(c);
        }
    }
    flush(&mut token, &mut out, false);
    out
}

fn for_each_type_expr(spec: &mut ApiSpec, f: &mut dyn FnMut(&mut String)) {
    for td in &mut spec.types {
        match td {
            TypeDef::Struct { fields, .. } => fields.iter_mut().for_each(|x| f(&mut x.rust_type)),
            TypeDef::Alias { target, .. } => f(target),
            TypeDef::Enum { .. } => {}
        }
    }
    for op in &mut spec.operations {
        f(&mut op.return_type);
        op.params.iter_mut().for_each(|p| f(&mut p.rust_type));
    }
}

/// First name of `base`, `base_2`, `base_3`, … (or `base2`, … without
/// `sep`) that `taken` does not hold yet; the result is added to `taken`.
fn unique_name(base: &str, sep: &str, taken: &mut std::collections::HashSet<String>) -> String {
    let mut name = base.to_string();
    let mut n = 2usize;
    while !taken.insert(name.clone()) {
        name = format!("{}{sep}{n}", base.trim_start_matches("r#"));
        n += 1;
    }
    name
}

/// Fix what would stop the generated crate from compiling even though every
/// single name and type expression is valid: duplicate names, names that
/// clash with the generated code, references to types that do not exist,
/// alias cycles and structs that contain themselves by value.
///
/// Running it twice gives the same result as running it once.
fn normalize(spec: &mut ApiSpec) {
    use std::collections::{HashMap, HashSet};

    // gRPC types are re-exports of what `prost-build` generates, so only
    // the checks on operations apply to them.
    if spec.kind != ApiKind::Grpc {
        // 1. Type names: unique and not reserved. References follow the
        //    first type that had the old name.
        let mut taken: HashSet<String> =
            RESERVED_TYPE_NAMES.iter().map(|s| s.to_string()).collect();
        let mut renamed: HashMap<String, String> = HashMap::new();
        for td in &mut spec.types {
            let name = match td {
                TypeDef::Struct { name, .. }
                | TypeDef::Enum { name, .. }
                | TypeDef::Alias { name, .. } => name,
            };
            let fixed = unique_name(name, "", &mut taken);
            if fixed != *name {
                renamed.entry(name.clone()).or_insert_with(|| fixed.clone());
                *name = fixed;
            } else {
                // A later duplicate must not capture references to this one.
                renamed.insert(name.clone(), name.clone());
            }
        }
        renamed.retain(|old, new| old != new);

        // 2. References: follow renames; unknown types become JSON values.
        let defined: HashSet<String> = spec.types.iter().map(|t| t.name().to_string()).collect();
        for_each_type_expr(spec, &mut |expr| {
            *expr = map_type_names(expr, &mut |name, generic| {
                // `Option<…>`, `Vec<…>` and `Box<…>` are always the std
                // types; the bare word is a spec type of that name, if
                // there is one. Other built-in names are never spec types.
                let std_type = BUILTIN_TYPES.contains(&name)
                    && (generic || !matches!(name, "Option" | "Vec" | "Box"));
                if std_type {
                    None
                } else if let Some(new) = renamed.get(name) {
                    Some(new.clone())
                } else if BUILTIN_TYPES.contains(&name) || defined.contains(name) {
                    None
                } else {
                    Some(FALLBACK_TYPE.to_string())
                }
            });
        });

        break_alias_cycles(spec);
        box_recursive_fields(spec);
    }

    // 3. Names inside one scope are unique.
    for td in &mut spec.types {
        match td {
            TypeDef::Struct { fields, .. } => {
                let mut taken = HashSet::new();
                for f in fields {
                    let fixed = unique_name(&f.name, "_", &mut taken);
                    if fixed != f.name {
                        if f.serde_rename.is_none() {
                            f.serde_rename = Some(f.name.trim_start_matches("r#").to_string());
                        }
                        f.name = fixed;
                    }
                }
            }
            TypeDef::Enum { variants, .. } => {
                let mut taken = HashSet::new();
                for v in variants {
                    let fixed = unique_name(&v.name, "", &mut taken);
                    if fixed != v.name {
                        if v.serde_rename.is_none() {
                            v.serde_rename = Some(v.name.clone());
                        }
                        v.name = fixed;
                    }
                }
            }
            TypeDef::Alias { .. } => {}
        }
    }
    let mut taken_ids = HashSet::new();
    for op in &mut spec.operations {
        op.id = unique_name(&op.id, "_", &mut taken_ids);
        let mut taken: HashSet<String> = RESERVED_LOCALS.iter().map(|s| s.to_string()).collect();
        // The CLI flag (`--pet-id`) must be unique too: `r#type` and `type_`
        // are different identifiers but both become `--type`, and `--help`
        // belongs to clap.
        let mut taken_flags: HashSet<String> = HashSet::from(["help".to_string()]);
        for p in &mut op.params {
            let base = p.name.clone();
            let mut name = base.clone();
            let mut n = 2usize;
            while taken.contains(&name) || taken_flags.contains(&cli_flag(&name)) {
                name = format!("{}_{n}", base.trim_start_matches("r#"));
                n += 1;
            }
            taken.insert(name.clone());
            taken_flags.insert(cli_flag(&name));
            p.name = name;
            // A path segment is always present.
            if p.location == ParamLocation::Path {
                p.required = true;
            }
        }
    }
}

/// The long flag `clap` derives from a field name (`pet_id` → `pet-id`,
/// `r#type` and `type_` → `type`).
pub(crate) fn cli_flag(field: &str) -> String {
    use heck::ToKebabCase;
    field.trim_start_matches("r#").to_kebab_case()
}

/// One CLI subcommand per operation, in order: the `Command` variant name
/// and the subcommand name `clap` derives from it. Two operation ids can
/// give the same variant or subcommand name; later ones get a number.
/// `help` is taken by `clap`.
pub(crate) fn cli_subcommands(spec: &ApiSpec) -> Vec<(String, String)> {
    use heck::{ToKebabCase, ToPascalCase};
    let mut taken_variants = std::collections::HashSet::new();
    let mut taken_names = std::collections::HashSet::from(["help".to_string()]);
    spec.operations
        .iter()
        .map(|op| {
            let pascal = op.original_id.to_pascal_case();
            let pascal = if pascal.is_empty() {
                "Op".to_string()
            } else if pascal.starts_with(|c: char| c.is_ascii_digit()) {
                format!("T{pascal}")
            } else {
                pascal
            };
            let base = plain_ident(&pascal);
            let mut variant = base.clone();
            let mut n = 2usize;
            while taken_variants.contains(&variant)
                || taken_names.contains(&variant.to_kebab_case())
            {
                variant = format!("{base}{n}");
                n += 1;
            }
            taken_variants.insert(variant.clone());
            let name = variant.to_kebab_case();
            taken_names.insert(name.clone());
            (variant, name)
        })
        .collect()
}

/// Names of the types a type expression mentions.
fn type_names_in(expr: &str) -> Vec<String> {
    let mut names = Vec::new();
    map_type_names(expr, &mut |name, _| {
        names.push(name.to_string());
        None
    });
    names
}

/// `type A = B; type B = A;` (or `type A = A;`) does not compile. Such an
/// alias becomes a JSON value.
fn break_alias_cycles(spec: &mut ApiSpec) {
    use std::collections::{HashMap, HashSet};
    let mut targets: HashMap<String, String> = spec
        .types
        .iter()
        .filter_map(|t| match t {
            TypeDef::Alias { name, target } => Some((name.clone(), target.clone())),
            _ => None,
        })
        .collect();
    for td in &mut spec.types {
        let TypeDef::Alias { name, target } = td else {
            continue;
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack = type_names_in(target);
        let mut cyclic = false;
        while let Some(next) = stack.pop() {
            if next == *name {
                cyclic = true;
                break;
            }
            if let Some(t) = targets.get(&next) {
                if seen.insert(next) {
                    stack.extend(type_names_in(t));
                }
            }
        }
        if cyclic {
            *target = FALLBACK_TYPE.to_string();
            targets.insert(name.clone(), target.clone());
        }
    }
}

/// The type a field holds by value (not behind `Vec`, `Box` or a map), with
/// `Option` layers removed.
fn by_value_name(expr: &str) -> Option<&str> {
    let mut inner = expr;
    while let Some(rest) = inner
        .strip_prefix("Option<")
        .and_then(|r| r.strip_suffix('>'))
    {
        inner = rest;
    }
    (!inner.is_empty() && inner.chars().all(|c| c == '_' || c.is_alphanumeric())).then_some(inner)
}

/// A struct that contains itself by value (directly, through other structs
/// or through aliases) has infinite size. Every field on such a cycle is
/// boxed: `T` → `Box<T>`, `Option<T>` → `Option<Box<T>>`.
fn box_recursive_fields(spec: &mut ApiSpec) {
    use std::collections::HashMap;
    let index: HashMap<String, usize> = spec
        .types
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name().to_string(), i))
        .collect();
    // Struct a field holds by value, looking through aliases.
    let resolve = |expr: &str| -> Option<usize> {
        let mut name = by_value_name(expr)?;
        for _ in 0..=spec.types.len() {
            let idx = *index.get(name)?;
            match &spec.types[idx] {
                TypeDef::Struct { .. } => return Some(idx),
                TypeDef::Alias { target, .. } => name = by_value_name(target)?,
                TypeDef::Enum { .. } => return None,
            }
        }
        None
    };
    let edges: Vec<Vec<(usize, usize)>> = spec
        .types
        .iter()
        .map(|t| match t {
            TypeDef::Struct { fields, .. } => fields
                .iter()
                .enumerate()
                .filter_map(|(fi, f)| resolve(&f.rust_type).map(|to| (fi, to)))
                .collect(),
            _ => Vec::new(),
        })
        .collect();

    // Tarjan's strongly connected components, without recursion.
    let n = spec.types.len();
    let mut component = vec![usize::MAX; n];
    let mut order = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut next_order = 0usize;
    let mut next_component = 0usize;
    for root in 0..n {
        if order[root] != usize::MAX {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(&(v, edge)) = work.last() {
            if edge == 0 {
                order[v] = next_order;
                low[v] = next_order;
                next_order += 1;
                stack.push(v);
                on_stack[v] = true;
            }
            if let Some(&(_, w)) = edges[v].get(edge) {
                work.last_mut().expect("non-empty").1 += 1;
                if order[w] == usize::MAX {
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(order[w]);
                }
            } else {
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if low[v] == order[v] {
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        component[w] = next_component;
                        if w == v {
                            break;
                        }
                    }
                    next_component += 1;
                }
            }
        }
    }

    for (from, list) in edges.iter().enumerate() {
        for &(field_idx, to) in list {
            if component[from] != component[to] {
                continue;
            }
            let TypeDef::Struct { fields, .. } = &mut spec.types[from] else {
                continue;
            };
            let ty = &mut fields[field_idx].rust_type;
            *ty = match ty.strip_prefix("Option<").and_then(|r| r.strip_suffix('>')) {
                Some(inner) => format!("Option<Box<{inner}>>"),
                None => format!("Box<{ty}>"),
            };
        }
    }
}

/// Keep a [`ProtoBundle`] only if everything in it is safe to hand to
/// `prost-build` and to write as Rust paths. A bundle that is dropped makes
/// the emitters fall back to the `protoc`-based layout.
fn harden_proto_bundle(mut bundle: ProtoBundle) -> Option<ProtoBundle> {
    if let Some(module) = &bundle.package_module {
        if !module.is_empty() && !is_module_path(module) {
            return None;
        }
    }
    bundle.descriptor_set = clean_descriptor_set(&bundle.descriptor_set)?;
    bundle
        .type_paths
        .retain(|t| plain_ident(&t.name) == t.name && is_module_path(&t.path));
    Some(bundle)
}

fn is_proto_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Dotted protobuf name, with an optional leading dot.
fn is_proto_path(s: &str) -> bool {
    s.strip_prefix('.')
        .unwrap_or(s)
        .split('.')
        .all(is_proto_ident)
}

/// Decode a descriptor set, check that every name in it is a protobuf
/// identifier (`prost-build` turns them into Rust identifiers without
/// further checks), drop comments, and encode it again.
fn clean_descriptor_set(bytes: &[u8]) -> Option<Vec<u8>> {
    use prost::Message as _;
    use prost_types::field_descriptor_proto::Type;
    use prost_types::{DescriptorProto, EnumDescriptorProto, FieldDescriptorProto};

    fn field_ok(f: &FieldDescriptorProto) -> bool {
        let default_ok = match (f.default_value.as_deref(), f.r#type()) {
            (None, _) | (Some(_), Type::String | Type::Bytes) => true,
            (Some(d), _) => d
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-' | '.')),
        };
        is_proto_ident(f.name())
            && f.type_name.as_deref().is_none_or(is_proto_path)
            && f.extendee.as_deref().is_none_or(is_proto_path)
            && default_ok
    }
    fn enum_ok(e: &EnumDescriptorProto) -> bool {
        is_proto_ident(e.name()) && e.value.iter().all(|v| is_proto_ident(v.name()))
    }
    fn message_ok(m: &DescriptorProto) -> bool {
        is_proto_ident(m.name())
            && m.field.iter().all(field_ok)
            && m.extension.iter().all(field_ok)
            && m.oneof_decl.iter().all(|o| is_proto_ident(o.name()))
            && m.enum_type.iter().all(enum_ok)
            && m.nested_type.iter().all(message_ok)
    }

    let mut fds = prost_types::FileDescriptorSet::decode(bytes).ok()?;
    for file in &mut fds.file {
        file.source_code_info = None;
        let ok = (file.package().is_empty() || is_proto_path(file.package()))
            && !file.package().starts_with('.')
            && file.message_type.iter().all(message_ok)
            && file.enum_type.iter().all(enum_ok)
            && file.extension.iter().all(field_ok)
            && file.service.iter().all(|s| {
                is_proto_ident(s.name())
                    && s.method.iter().all(|m| {
                        is_proto_ident(m.name())
                            && is_proto_path(m.input_type())
                            && is_proto_path(m.output_type())
                    })
            });
        if !ok {
            return None;
        }
    }
    Some(fds.encode_to_vec())
}

fn harden_field(f: &mut Field) {
    let fixed = rust_ident(&f.name);
    if fixed != f.name && f.serde_rename.is_none() {
        // Keep the wire name when the identifier had to change.
        f.serde_rename = Some(f.name.trim_start_matches("r#").to_string());
    }
    f.name = fixed;
    f.rust_type = rust_type(&f.rust_type);
}

fn harden_operation(op: &mut Operation) {
    op.id = rust_ident(&op.id);
    op.return_type = rust_type(&op.return_type);
    for p in &mut op.params {
        harden_param(p);
    }
}

fn harden_param(p: &mut Param) {
    p.name = rust_ident(&p.name);
    p.rust_type = rust_type(&p.rust_type);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_str_escapes_quotes_and_newlines() {
        assert_eq!(rust_str("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }

    #[test]
    fn format_literal_doubles_braces() {
        assert_eq!(rust_format_literal("/a/{x}\"\n"), r#"/a/{{x}}\"\n"#);
    }

    #[test]
    fn toml_str_escapes_table_injection() {
        let s = toml_str("1.0\"\n[dependencies]\nevil = \"*\"");
        assert_eq!(s, r#""1.0\"\n[dependencies]\nevil = \"*\"""#);
        assert!(!s.contains('\n'));
    }

    #[test]
    fn yaml_str_quotes_anything_unusual() {
        assert_eq!(yaml_str("Pet Store"), "Pet Store");
        assert_eq!(yaml_str("a: b"), "\"a: b\"");
        assert_eq!(yaml_str("x\nname: evil"), "\"x\\nname: evil\"");
        assert_eq!(yaml_str("- item"), "\"- item\"");
    }

    #[test]
    fn doc_lines_cannot_open_code_blocks() {
        let lines = doc_lines("intro\n```\nstd::process::exit(1);\n```\n    indented()\rnext");
        assert!(lines.iter().all(|l| !l.contains("```")));
        assert!(lines
            .iter()
            .all(|l| !l.starts_with(' ') && !l.starts_with('\t')));
        assert!(lines.iter().all(|l| !l.contains(['\n', '\r'])));
        assert_eq!(doc_lines("one\r\n\r\ntwo"), vec!["one", "", "two"]);
        assert_eq!(doc_lines("a\rb"), vec!["a", "b"]);
        assert_eq!(doc_lines("plain line"), vec!["plain line"]);
    }

    #[test]
    fn rust_ident_keeps_valid_and_fixes_invalid() {
        assert_eq!(rust_ident("pet_id"), "pet_id");
        assert_eq!(rust_ident("r#type"), "r#type");
        assert_eq!(rust_ident("type"), "r#type");
        assert_eq!(rust_ident("r#self"), "self_");
        assert_eq!(rust_ident("a b\"c"), "a_b_c");
        assert_eq!(rust_ident("x) { evil() }"), "x____evil____");
        assert_eq!(rust_ident(""), "field");
        assert_eq!(rust_ident("1a"), "_1a");
        assert_eq!(plain_ident("Self"), "Self_");
        assert_eq!(plain_ident("Pet"), "Pet");
        assert_eq!(plain_ident("r#fn"), "fn_");
    }

    #[test]
    fn rust_type_allows_only_plain_types() {
        for ok in [
            "String",
            "i64",
            "Vec<u8>",
            "Vec<Option<Pet>>",
            "serde_json::Value",
            "Option<serde_json::Value>",
            "std::collections::HashMap<String, Vec<u8>>",
            "std::collections::HashMap<String, std::collections::HashMap<i32, Pet>>",
            "Vec<std::collections::HashMap<String, Pet>>",
        ] {
            assert_eq!(rust_type(ok), ok);
        }
        for bad in [
            "String> { evil() } fn x() -> Vec<u8",
            "A, b: B",
            "Vec<",
            "",
            "fn()",
            "a b",
            "Vec<u8>>",
            "[u8; 4]",
            "HashMap<String, >",
            "HashMap<, String>",
            "HashMap<String,  Pet>",
            "HashMap<String, Pet>, evil",
            "HashMap<A, b: B>",
            "HashMap<A>>, <B>",
        ] {
            assert_eq!(rust_type(bad), FALLBACK_TYPE, "{bad}");
        }
    }

    #[test]
    fn crate_ident_is_a_safe_package_name() {
        assert_eq!(crate_ident("pet_store"), "pet_store");
        assert_eq!(crate_ident("my-crate"), "my_crate");
        assert_eq!(crate_ident("a\"\n[dependencies]"), "a___dependencies_");
        assert_eq!(crate_ident(""), "generated");
        assert_eq!(crate_ident("9lives"), "_9lives");
        assert_eq!(crate_ident("fn"), "fn_api");
    }

    #[test]
    fn semver_validation() {
        for ok in [
            "1.0.0",
            "0.1.0",
            "1.2.3-alpha.1",
            "1.2.3+build.5",
            "1.0.0-rc-1+x",
        ] {
            assert_eq!(semver_or_default(ok), ok);
        }
        assert_eq!(semver_or_default("1"), "1.0.0");
        assert_eq!(semver_or_default("2.1"), "2.1.0");
        for bad in [
            "",
            "v1",
            "1.0.0\"\n[dependencies]\nevil = \"*\"",
            "01.0.0",
            "1.0.0-",
            "1.0.0 ",
            "2024-01-01",
            "1.0.0-a..b",
        ] {
            assert_eq!(semver_or_default(bad), DEFAULT_VERSION, "{bad:?}");
        }
    }
}
