//! Before/after size report for `oxide-compress` on the synthetic samples in
//! `examples/samples/`.
//!
//! ```text
//! cargo run -p oxide-compress --example token_report
//! ```
//!
//! Prints Markdown to stdout. Token counts are estimates, not a model
//! tokenizer's counts; see `docs/compress-benchmarks.md`.

// Each includer uses a subset of the shared module.
#[allow(dead_code)]
mod report;

fn main() {
    let rows = report::measure();
    println!("### Before / after\n");
    print!("{}", report::render_table(&rows));
    println!("\n### Must-keep strings lost\n");
    let losses = report::render_losses(&rows);
    if losses.is_empty() {
        println!("None.");
    } else {
        print!("{losses}");
    }
    println!("\n### Script, style and comment elements in the HTML samples\n");
    print!("{}", report::render_script_style_residue());
    println!("\n### Edge probes\n");
    print!("{}", report::render_probes());
}
