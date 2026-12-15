//! Before/after token counts for `oxide-compress` measured with real BPE
//! tokenizers (`cl100k_base` and `o200k_base` from `tiktoken-rs`), on the same
//! synthetic samples and modes as the `token_report` example.
//!
//! ```text
//! cargo run -p oxide-compress --example token_count
//! ```
//!
//! Prints Markdown to stdout. These are the counts of two published OpenAI
//! tokenizers. Claude's tokenizer is not published, so Claude counts will
//! differ; see `docs/compress-benchmarks.md`.

// Each includer uses a subset of the shared module.
#[allow(dead_code)]
#[path = "token_report/report.rs"]
mod report;

use oxide_compress::{chunk_text, select_fields, strip_metadata};
use tiktoken_rs::CoreBPE;

/// The outputs of one (sample, mode) pair, in the same order as
/// `report::measure`.
fn outputs(sample: &report::Sample) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    match sample.kind {
        report::Kind::Html | report::Kind::Text => {
            let stripped = strip_metadata(sample.input);
            out.push(("strip_metadata".to_string(), vec![stripped.clone()]));
            if sample.kind == report::Kind::Text {
                out.push((
                    format!("chunk_text({})", report::CHUNK_LEN),
                    chunk_text(sample.input, report::CHUNK_LEN),
                ));
            }
            out.push((
                format!("strip_metadata + chunk_text({})", report::CHUNK_LEN),
                chunk_text(&stripped, report::CHUNK_LEN),
            ));
        }
        report::Kind::Json => {
            out.push((
                format!("select_fields({})", sample.fields.join(", ")),
                vec![select_fields(sample.input, sample.fields)],
            ));
        }
    }
    out
}

fn count(bpe: &CoreBPE, texts: &[String]) -> usize {
    texts
        .iter()
        .map(|t| bpe.encode_with_special_tokens(t).len())
        .sum()
}

fn pct_saved(before: usize, after: usize) -> String {
    if before == 0 {
        return "n/a".into();
    }
    let saved = (before as f64 - after as f64) * 100.0 / before as f64;
    format!("{saved:.1}%")
}

fn main() {
    let cl100k = tiktoken_rs::cl100k_base().expect("load cl100k_base");
    let o200k = tiktoken_rs::o200k_base().expect("load o200k_base");

    println!("### Real-tokenizer counts\n");
    println!(
        "| Sample | Mode | cl100k_base before → after | Saved | o200k_base before → after | Saved | chars/4 estimate before → after | Saved |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let (mut tot_c_before, mut tot_c_after) = (0usize, 0usize);
    let (mut tot_o_before, mut tot_o_after) = (0usize, 0usize);
    for sample in report::SAMPLES {
        let input = [sample.input.to_string()];
        let c_before = count(&cl100k, &input);
        let o_before = count(&o200k, &input);
        let e_before = report::est_tokens_chars4(sample.input);
        for (i, (mode, texts)) in outputs(sample).into_iter().enumerate() {
            let c_after = count(&cl100k, &texts);
            let o_after = count(&o200k, &texts);
            let e_after: usize = texts.iter().map(|t| report::est_tokens_chars4(t)).sum();
            if i == 0 {
                // The first mode of each sample is its default mode.
                tot_c_before += c_before;
                tot_c_after += c_after;
                tot_o_before += o_before;
                tot_o_after += o_after;
            }
            println!(
                "| {} | `{}`{} | {} → {} | {} | {} → {} | {} | {} → {} | {} |",
                sample.name,
                mode,
                if i == 0 { " (default)" } else { "" },
                c_before,
                c_after,
                pct_saved(c_before, c_after),
                o_before,
                o_after,
                pct_saved(o_before, o_after),
                e_before,
                e_after,
                pct_saved(e_before, e_after),
            );
        }
    }
    println!(
        "\nDefault modes, all seven samples: cl100k_base {tot_c_before} → {tot_c_after} ({}), o200k_base {tot_o_before} → {tot_o_after} ({}).",
        pct_saved(tot_c_before, tot_c_after),
        pct_saved(tot_o_before, tot_o_after),
    );
}
