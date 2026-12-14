//! Loose, honest invariants over the same measurement the `token_report`
//! example prints. The numbers themselves are not asserted; they are in
//! `docs/compress-benchmarks.md`.

#[path = "../examples/token_report/report.rs"]
// Each includer uses a subset of the shared module.
#[allow(dead_code)]
mod report;

use report::Kind;

/// Must-keep strings that the default mode is known to drop, as
/// `(sample, string)`. Each entry is a recorded finding, explained in
/// `docs/compress-benchmarks.md`. The test fails if an entry is missing
/// (a new loss) and also if an entry is stale (a loss that no longer happens),
/// so this list cannot quietly hide anything.
const KNOWN_LOSSES: &[(&str, &str)] = &[
    // `<service-name>` looks like a tag, so `strip_metadata` removes it.
    (
        "runbook.md",
        "kubectl rollout undo deployment/<service-name> -n payments",
    ),
];

#[test]
fn html_samples_do_not_grow() {
    for r in report::measure() {
        if r.kind == Kind::Html {
            assert!(
                r.after.bytes <= r.before.bytes && r.after.chars <= r.before.chars,
                "{} / {}: output larger than input ({} -> {} bytes)",
                r.sample,
                r.mode,
                r.before.bytes,
                r.after.bytes
            );
        }
    }
}

#[test]
fn default_mode_losses_match_the_recorded_findings() {
    let mut lost: Vec<(&str, &str)> = Vec::new();
    for r in report::measure() {
        if r.default_mode {
            lost.extend(r.lost().into_iter().map(|s| (r.sample, s)));
        }
    }
    assert_eq!(
        lost, KNOWN_LOSSES,
        "must-keep strings lost in default mode differ from the recorded findings"
    );
}

#[test]
fn every_sample_has_a_default_mode_and_must_keep_strings() {
    let rows = report::measure();
    for s in report::SAMPLES {
        assert!((3..=5).contains(&s.must_keep.len()), "{}", s.name);
        for needle in s.must_keep {
            assert!(
                s.input.contains(needle),
                "{}: must-keep string not in the input: {needle}",
                s.name
            );
        }
        assert_eq!(
            rows.iter()
                .filter(|r| r.sample == s.name && r.default_mode)
                .count(),
            1,
            "{}",
            s.name
        );
    }
}

#[test]
fn report_renders() {
    let rows = report::measure();
    assert!(report::render_table(&rows).lines().count() == rows.len() + 2);
    assert!(!report::render_probes().is_empty());
    assert!(report::render_script_style_residue().lines().count() == 5);
    // Sanity-check the estimators on a fixed string.
    assert_eq!(report::est_tokens_chars4("abcdefgh"), 2);
    assert_eq!(report::est_tokens_pieces("hello, world!"), 6);
    let _ = report::render_losses(&rows);
}
