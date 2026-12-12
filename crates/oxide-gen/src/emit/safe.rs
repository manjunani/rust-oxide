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
//! * [`comment_inline`], [`doc_lines`], [`md_inline`], [`md_code`] make text
//!   safe inside comments and Markdown.
//! * [`rust_format_literal`] escapes text that sits inside a `format!`
//!   template.

use crate::ir::{ApiSpec, Field, Operation, Param, TypeDef};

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

/// Single-line Markdown text (headings, list items).
pub(crate) fn md_inline(s: &str) -> String {
    comment_inline(s)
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
/// identifiers with optional single generic argument, nested to any depth
/// (`Vec<Option<foo::Bar>>`). Anything else becomes `serde_json::Value`.
pub(crate) fn rust_type(s: &str) -> String {
    if is_plain_type(s) {
        s.to_string()
    } else {
        FALLBACK_TYPE.to_string()
    }
}

fn is_plain_type(s: &str) -> bool {
    let (path, arg) = match s.find('<') {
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
    path_ok && arg.is_none_or(is_plain_type)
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
    spec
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
