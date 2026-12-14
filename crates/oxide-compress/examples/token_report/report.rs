//! Shared measurement code for the `token_report` example and the
//! `token_report` integration test. Both include this file, so the table in
//! `docs/compress-benchmarks.md` and the test invariants come from the same
//! code path.
//!
//! Token counts here are **estimates**, not the output of any model's
//! tokenizer. See [`est_tokens_chars4`] and [`est_tokens_pieces`].

use oxide_compress::{chunk_text, select_fields, strip_metadata};

/// Chunk size (in characters) used for the chunking modes.
pub const CHUNK_LEN: usize = 2000;

/// What a sample is, which decides the modes that are run on it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Html,
    Json,
    Text,
}

/// One sample input with the strings a reader must still be able to find
/// after compression.
pub struct Sample {
    pub name: &'static str,
    pub kind: Kind,
    pub input: &'static str,
    /// Exact substrings that carry "the answer" of the document.
    pub must_keep: &'static [&'static str],
    /// Top-level fields passed to `select_fields` (JSON samples only).
    pub fields: &'static [&'static str],
}

/// The synthetic samples under `examples/samples/`.
pub const SAMPLES: &[Sample] = &[
    Sample {
        name: "article_news.html",
        kind: Kind::Html,
        input: include_str!("../samples/article_news.html"),
        must_keep: &[
            "Harrow Bay ferry trial cuts crossing time to 14 minutes",
            "A single adult fare stayed at £2.40 throughout the trial.",
            "The council will vote on a permanent service on 9 March.",
            "41,300",
        ],
        fields: &[],
    },
    Sample {
        name: "product_page.html",
        kind: Kind::Html,
        input: include_str!("../samples/product_page.html"),
        must_keep: &[
            "Lakeshore Ceramic Pour-Over Set",
            "$64.00",
            "SKU NF-PO-2210",
            "Ships in 2 business days",
            "Dishwasher safe; not suitable for induction hobs",
        ],
        fields: &[],
    },
    Sample {
        name: "docs_page.html",
        kind: Kind::Html,
        input: include_str!("../samples/docs_page.html"),
        must_keep: &[
            "Configuring retries",
            "max_attempts = 5",
            "tessel worker --queue emails --concurrency 8",
            "Jobs that exhaust their attempts are moved to the dead-letter queue.",
        ],
        fields: &[],
    },
    Sample {
        name: "api_order_detail.json",
        kind: Kind::Json,
        input: include_str!("../samples/api_order_detail.json"),
        must_keep: &[
            "ORD-2026-004417",
            "\"status\":\"shipped\"",
            "Lakeshore Ceramic Pour-Over Set",
            "NFX88201934GB",
            "\"total_minor\":18576",
        ],
        fields: &["data"],
    },
    Sample {
        name: "api_product_list.json",
        kind: Kind::Json,
        input: include_str!("../samples/api_product_list.json"),
        must_keep: &[
            "Lakeshore Ceramic Pour-Over Set",
            "NF-PO-2210",
            "\"price_minor\":6400",
            "Alder Hand Grinder",
        ],
        fields: &["sku", "name", "price_minor", "currency", "in_stock"],
    },
    Sample {
        name: "api_search_envelope.json",
        kind: Kind::Json,
        input: include_str!("../samples/api_search_envelope.json"),
        must_keep: &[
            "\"total\":128",
            "Lakeshore Ceramic Pour-Over Set",
            "NF-PO-2210",
        ],
        fields: &["total", "results"],
    },
    Sample {
        name: "runbook.md",
        kind: Kind::Text,
        input: include_str!("../samples/runbook.md"),
        must_keep: &[
            "## Rollback procedure",
            "Roll back if the error rate stays above 2% for 5 minutes.",
            "p95 latency < 400 ms",
            "kubectl rollout undo deployment/<service-name> -n payments",
            "deployctl dlq replay payments-events --since 30m",
        ],
        fields: &[],
    },
];

/// Size of one text, three ways.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Metrics {
    pub bytes: usize,
    pub chars: usize,
    pub tok_chars4: usize,
    pub tok_pieces: usize,
}

impl Metrics {
    pub fn of(text: &str) -> Self {
        Self {
            bytes: text.len(),
            chars: text.chars().count(),
            tok_chars4: est_tokens_chars4(text),
            tok_pieces: est_tokens_pieces(text),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            chars: self.chars + other.chars,
            tok_chars4: self.tok_chars4 + other.tok_chars4,
            tok_pieces: self.tok_pieces + other.tok_pieces,
        }
    }
}

/// Estimate A: characters divided by four, rounded up. The usual rule of
/// thumb for English prose. It undercounts markup, code and JSON, where
/// punctuation is dense.
pub fn est_tokens_chars4(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Estimate B: a crude word-piece count. Every run of ASCII letters/digits
/// counts as `ceil(len / 4)` pieces, every other non-whitespace character
/// counts as one piece, whitespace counts as nothing. It tends to overcount
/// prose and is closer for markup and JSON. Still an estimate.
pub fn est_tokens_pieces(text: &str) -> usize {
    let mut total = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            run += 1;
            continue;
        }
        total += run.div_ceil(4);
        run = 0;
        if !ch.is_whitespace() {
            total += 1;
        }
    }
    total + run.div_ceil(4)
}

/// One measured (sample, mode) pair.
pub struct Row {
    pub sample: &'static str,
    pub kind: Kind,
    pub mode: String,
    /// `true` for the mode the test treats as the default for this kind.
    pub default_mode: bool,
    pub before: Metrics,
    pub after: Metrics,
    /// Number of output pieces (1 unless the mode chunks).
    pub pieces: usize,
    /// `(must-keep string, kept?)`. For chunked output a string counts as
    /// kept only if one single chunk contains all of it.
    pub kept: Vec<(&'static str, bool)>,
}

impl Row {
    pub fn lost(&self) -> Vec<&'static str> {
        self.kept
            .iter()
            .filter(|(_, kept)| !kept)
            .map(|(s, _)| *s)
            .collect()
    }
}

fn row(sample: &Sample, mode: String, default_mode: bool, outputs: &[String]) -> Row {
    let after = outputs
        .iter()
        .fold(Metrics::default(), |acc, o| acc.add(Metrics::of(o)));
    let kept = sample
        .must_keep
        .iter()
        .map(|needle| (*needle, outputs.iter().any(|o| o.contains(needle))))
        .collect();
    Row {
        sample: sample.name,
        kind: sample.kind,
        mode,
        default_mode,
        before: Metrics::of(sample.input),
        after,
        pieces: outputs.len(),
        kept,
    }
}

/// Run every relevant mode on every sample.
pub fn measure() -> Vec<Row> {
    let mut rows = Vec::new();
    for s in SAMPLES {
        match s.kind {
            Kind::Html | Kind::Text => {
                let stripped = strip_metadata(s.input);
                rows.push(row(
                    s,
                    "strip_metadata".into(),
                    true,
                    std::slice::from_ref(&stripped),
                ));
                if s.kind == Kind::Text {
                    rows.push(row(
                        s,
                        format!("chunk_text({CHUNK_LEN})"),
                        false,
                        &chunk_text(s.input, CHUNK_LEN),
                    ));
                }
                rows.push(row(
                    s,
                    format!("strip_metadata + chunk_text({CHUNK_LEN})"),
                    false,
                    &chunk_text(&stripped, CHUNK_LEN),
                ));
            }
            Kind::Json => {
                let out = select_fields(s.input, s.fields);
                let mode = format!("select_fields({})", s.fields.join(", "));
                rows.push(row(s, mode, true, &[out]));
            }
        }
    }
    rows
}

fn pct_saved(before: usize, after: usize) -> String {
    if before == 0 {
        return "n/a".into();
    }
    let saved = (before as f64 - after as f64) * 100.0 / before as f64;
    format!("{saved:.1}%")
}

/// Render the main table as Markdown.
pub fn render_table(rows: &[Row]) -> String {
    let mut out = String::new();
    out.push_str(
        "| Sample | Mode | Bytes before → after | Chars before → after | Est. tokens A (chars/4) | Saved A | Est. tokens B (pieces) | Saved B | Pieces | Must-keep kept |\n",
    );
    out.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for r in rows {
        let kept = r.kept.iter().filter(|(_, k)| *k).count();
        out.push_str(&format!(
            "| {} | `{}`{} | {} → {} | {} → {} | {} → {} | {} | {} → {} | {} | {} | {}/{} |\n",
            r.sample,
            r.mode,
            if r.default_mode { " (default)" } else { "" },
            r.before.bytes,
            r.after.bytes,
            r.before.chars,
            r.after.chars,
            r.before.tok_chars4,
            r.after.tok_chars4,
            pct_saved(r.before.tok_chars4, r.after.tok_chars4),
            r.before.tok_pieces,
            r.after.tok_pieces,
            pct_saved(r.before.tok_pieces, r.after.tok_pieces),
            r.pieces,
            kept,
            r.kept.len(),
        ));
    }
    out
}

/// Render the list of lost must-keep strings (empty string if none).
pub fn render_losses(rows: &[Row]) -> String {
    let mut out = String::new();
    for r in rows {
        for s in r.lost() {
            out.push_str(&format!("- {} / `{}`: lost `{}`\n", r.sample, r.mode, s));
        }
    }
    out
}

/// `(whole element, inner text)` for every closed `<script>` / `<style>`
/// element and `<!-- -->` comment, found by plain string search. The samples
/// use lower-case tags, so no case folding is needed here.
fn non_content_spans(html: &str) -> Vec<(&str, &str)> {
    let mut spans = Vec::new();
    for (open, close) in [("<script", "</script>"), ("<style", "</style>")] {
        let mut rest = html;
        while let Some(start) = rest.find(open) {
            let from_open = &rest[start..];
            let Some(gt) = from_open.find('>') else { break };
            let Some(end) = from_open[gt + 1..].find(close) else {
                break;
            };
            let body_end = gt + 1 + end;
            spans.push((
                &from_open[..body_end + close.len()],
                &from_open[gt + 1..body_end],
            ));
            rest = &from_open[body_end + close.len()..];
        }
    }
    let mut rest = html;
    while let Some(start) = rest.find("<!--") {
        let from_open = &rest[start..];
        let Some(end) = from_open[4..].find("-->") else {
            break;
        };
        spans.push((&from_open[..4 + end + 3], &from_open[4..4 + end]));
        rest = &from_open[4 + end + 3..];
    }
    spans
}

/// For each HTML sample: how much of the INPUT is script, style and comment
/// elements, and how much of their text is still in the `strip_metadata`
/// OUTPUT. "Left in output" is found by searching the output for the first
/// 40 characters of each element's text (stripped on its own), so it is a
/// detection, not an exact count.
pub fn render_script_style_residue() -> String {
    let mut out = String::from(
        "| Sample | Input chars | Script/style/comment elements in input | Chars in them | Share of input | Elements with text left in output | Output chars |\n|---|---|---|---|---|---|---|\n",
    );
    for s in SAMPLES.iter().filter(|s| s.kind == Kind::Html) {
        let output = strip_metadata(s.input);
        let spans = non_content_spans(s.input);
        let input_chars = s.input.chars().count();
        let span_chars: usize = spans.iter().map(|(whole, _)| whole.chars().count()).sum();
        let left = spans
            .iter()
            .filter(|(_, inner)| {
                // Tags are replaced by spaces by hand here so that this check
                // does not depend on how `strip_metadata` treats the element.
                let text: String = inner.split_whitespace().collect::<Vec<_>>().join(" ");
                let probe: String = text.chars().take(40).collect();
                !probe.is_empty() && output.contains(&probe)
            })
            .count();
        out.push_str(&format!(
            "| {} | {} | {} | {} | {:.1}% | {} | {} |\n",
            s.name,
            input_chars,
            spans.len(),
            span_chars,
            span_chars as f64 * 100.0 / input_chars as f64,
            left,
            output.chars().count(),
        ));
    }
    out
}

/// Small inputs that show how `strip_metadata` and `select_fields` treat
/// awkward text. Each entry is `(what it shows, input, output)`.
pub fn probes() -> Vec<(&'static str, &'static str, String)> {
    let strip: &[(&str, &str)] = &[
        ("`(c)` inside code", "queue.push(c); retry(c)"),
        ("lettered list item", "Choose (a), (b) or (c)."),
        (
            "boilerplate phrase used as content",
            "Our privacy policy changed on 1 May.",
        ),
        ("bare `<` and `>` in prose", "Alert if p95 < 400 ms or load > 0.9"),
        ("placeholder in angle brackets", "ssh <user>@<host>"),
        ("generic type in plain text", "returns Vec<String> on success"),
        (
            "inline tag before punctuation",
            "Price: <b>$129.00</b>, in stock.",
        ),
        (
            "highlighted code",
            "<code><span class=\"k\">raise</span> NoRetry(<span class=\"s\">\"gone\"</span>)</code>",
        ),
        (
            "script and style bodies",
            "<style>p{color:red}</style><script>var a=1;</script><p>Body</p>",
        ),
        (
            "comment containing `>`",
            "<p>A</p><!-- if a > b then --><p>B</p>",
        ),
        (
            "value that exists only in JSON-LD",
            "<script type=\"application/ld+json\">{\"price\":\"64.00\"}</script><p>See price above.</p>",
        ),
        (
            "plain text that mentions `<script>`, never closed",
            "Put the <script> tag last. Then reload the page and check the console.",
        ),
        (
            "plain text that mentions `<style`, never closed",
            "Avoid inline <style> blocks. Use the shared stylesheet instead.",
        ),
        (
            "plain text with an opening and a closing mention",
            "Wrap it in <script> and close it with </script> before the body ends.",
        ),
        (
            "unclosed comment marker in plain text",
            "Comments start with <!-- in HTML. Everything after this is still prose.",
        ),
        (
            "HTML cut off inside a script",
            "<p>Intro</p><script>var cfg = {a: 1,",
        ),
        ("escaped entity text", "Write &amp;lt; to show &lt;"),
    ];
    let mut out: Vec<(&'static str, &'static str, String)> = strip
        .iter()
        .map(|(what, input)| (*what, *input, strip_metadata(input)))
        .collect();
    let json = r#"{"price":184.50,"items":[{"id":1,"debug":"x"}]}"#;
    out.push((
        "`select_fields` is top-level only; numbers are re-serialized",
        json,
        select_fields(json, &["price", "items"]),
    ));
    out
}

/// Render the probe table as Markdown.
pub fn render_probes() -> String {
    let mut out = String::from("| Case | Input | Output |\n|---|---|---|\n");
    for (what, input, output) in probes() {
        out.push_str(&format!("| {what} | `{input}` | `{output}` |\n"));
    }
    out
}
