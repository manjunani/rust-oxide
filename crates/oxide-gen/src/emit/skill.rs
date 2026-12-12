//! Emit `SKILL.md` — a Claude Code skill descriptor with YAML frontmatter.

use std::fmt::Write;

use crate::emit::safe::{self, md_code, md_inline};
use crate::ir::{ApiSpec, ParamLocation};

/// Render the SKILL.md contents for the given spec.
pub fn render(spec: &ApiSpec) -> String {
    let spec = &safe::harden(spec);
    let mut out = String::new();
    let skill_name = spec.name.replace('_', "-");
    let bin = format!("{skill_name}-cli");

    // YAML frontmatter — the form Claude Code expects.
    writeln!(out, "---").unwrap();
    writeln!(out, "name: {skill_name}").unwrap();
    writeln!(
        out,
        "description: {}",
        safe::yaml_str(spec.description.as_deref().unwrap_or(&spec.display_name))
    )
    .unwrap();
    writeln!(out, "version: {}", spec.version).unwrap();
    writeln!(out, "kind: {}", spec.kind.slug()).unwrap();
    writeln!(out, "binary: {bin}").unwrap();
    writeln!(out, "---").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "# {} — generated client",
        md_inline(&spec.display_name)
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "This skill wraps `{bin}`, an auto-generated client for the `{}` API.",
        md_code(&spec.display_name)
    )
    .unwrap();
    if let Some(base) = &spec.base_url {
        writeln!(out, "Default endpoint: `{}`.", md_code(base)).unwrap();
        writeln!(
            out,
            "Override with `--base-url <URL>` or the `OXIDE_BASE_URL` environment variable."
        )
        .unwrap();
    }
    writeln!(out).unwrap();

    writeln!(out, "## Commands").unwrap();
    writeln!(out).unwrap();
    for op in &spec.operations {
        writeln!(out, "### `{bin} {}`", kebab(&op.original_id)).unwrap();
        if let Some(desc) = &op.description {
            writeln!(out).unwrap();
            for line in desc.lines() {
                writeln!(out, "{}", md_inline(line)).unwrap();
            }
        }
        writeln!(out).unwrap();
        writeln!(out, "- **Endpoint:** `{}`", md_code(&op.endpoint)).unwrap();
        writeln!(out, "- **Returns:** `{}`", op.return_type).unwrap();
        if op.streaming.is_streaming() {
            writeln!(out, "- **Streaming:** `{}`", op.streaming.label()).unwrap();
        }
        if !op.params.is_empty() {
            writeln!(out, "- **Arguments:**").unwrap();
            for p in &op.params {
                let req = if p.required { "required" } else { "optional" };
                let loc = match p.location {
                    ParamLocation::Path => "path",
                    ParamLocation::Query => "query",
                    ParamLocation::Body => "body (JSON)",
                    ParamLocation::Header => "header",
                    ParamLocation::GrpcField => "grpc",
                    ParamLocation::GraphQlVariable => "graphql variable",
                };
                writeln!(
                    out,
                    "  - `--{}` ({req}, {loc}, `{}`)",
                    kebab(&p.name),
                    p.rust_type
                )
                .unwrap();
            }
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Output").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Every command writes a single JSON document (pretty-printed) to stdout. Errors are written to stderr and result in a non-zero exit code."
    )
    .unwrap();

    out
}

fn kebab(s: &str) -> String {
    heck::ToKebabCase::to_kebab_case(s)
}
