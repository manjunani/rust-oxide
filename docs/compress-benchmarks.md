# oxide-compress: before/after sizes on sample inputs

This page reports what `oxide-compress` does to seven sample inputs: how much
smaller the output is, and whether the content a reader needs is still there.
The numbers come from one command and can be reproduced. Read the limits
section before quoting any of them.

## Reproduce

```bash
cargo run -p oxide-compress --example token_report   # prints the tables below
cargo test -p oxide-compress --test token_report     # checks the invariants
cargo run -p oxide-compress --example token_count    # real-tokenizer counts
```

- Samples: `crates/oxide-compress/examples/samples/`
- Measurement code: `crates/oxide-compress/examples/token_report/report.rs`
  (the examples and the test all include this one file)
- Real-tokenizer counts: `crates/oxide-compress/examples/token_count.rs`,
  using `tiktoken-rs` (a dev-dependency only)

The output is deterministic: no network, no clock, no randomness.

## Samples

All seven samples are **synthetic**. They were written for this benchmark
(the HTML and JSON files were produced once by a throwaway script from
hand-written content and then frozen as static files). No page was copied or
downloaded from a real website, and the companies, people and products in them
do not exist.

| Sample | What it imitates | Size |
|---|---|---|
| `article_news.html` | News article: mega-menu, inline CSS, JSON-LD, analytics script, ad slots, share icons (inline SVG), comments, related cards, footer | 48.6 KB |
| `product_page.html` | Shop product page: gallery, price, options form, specs, reviews, two product carousels | 73.9 KB |
| `docs_page.html` | Documentation page with side navigation, tables and code blocks (two with syntax-highlight spans) | 36.9 KB |
| `api_order_detail.json` | One order wrapped in an envelope with `included`, `audit_events`, `meta`, `links` | 17.0 KB |
| `api_product_list.json` | Bare JSON array of 31 products with per-item metadata | 26.3 KB |
| `api_search_envelope.json` | Search response: `results` array inside an object with facets, pagination, tracking | 18.3 KB |
| `runbook.md` | Plain Markdown runbook. Control: little saving is expected | 4.0 KB |

The JSON samples are stored minified, as they would arrive over the wire, so
that removing pretty-print whitespace is not counted as a saving.

## Modes measured

The crate has three functions and no configuration beyond their arguments.

| Sample kind | Default mode | Other modes |
|---|---|---|
| HTML | `strip_metadata` | `strip_metadata` then `chunk_text(2000)` |
| Markdown | `strip_metadata` | `chunk_text(2000)`; `strip_metadata` then `chunk_text(2000)` |
| JSON | `select_fields` with the field list shown in the table | none |

`chunk_text` splits text and does not shrink it. It is listed so that this is
visible in the numbers. For chunked output, sizes are summed over all chunks
and "Pieces" is the number of chunks.

## Token estimate: method and limits

The main table below uses no model tokenizer (real-tokenizer counts are in
their own section further down). Two estimates are reported, and both are
**estimates, not token counts**:

- **Estimate A (chars/4):** characters divided by 4, rounded up. A common rule
  of thumb for English prose. It undercounts markup, code and JSON, where
  punctuation is dense.
- **Estimate B (pieces):** every run of ASCII letters or digits counts as
  `ceil(length / 4)`, every other non-whitespace character counts as 1, and
  whitespace counts as 0. It overcounts plain prose and is closer for markup
  and JSON.

A real tokenizer (any model's) would give different absolute numbers, and the
two estimates differ from each other by up to about a factor of two on these
samples. The **percentage saved** is more stable than the absolute counts: the
two estimates agree within about 5 points on every row. Bytes and characters
are exact.

## Content check

A smaller output that has lost the answer is not a saving. Each sample has 3 to
5 "must-keep" strings (a heading, a price, a key sentence, a command, a JSON
value), listed in `report.rs`. A string counts as kept only when it appears as
an exact substring of the output; for chunked output it must be inside one
single chunk.

## Results

Output of `cargo run -p oxide-compress --example token_report` on 2026-12-14,
copied without edits:

### Before / after

| Sample | Mode | Bytes before → after | Chars before → after | Est. tokens A (chars/4) | Saved A | Est. tokens B (pieces) | Saved B | Pieces | Must-keep kept |
|---|---|---|---|---|---|---|---|---|---|
| article_news.html | `strip_metadata` (default) | 48644 → 6073 | 48635 → 6064 | 12159 → 1516 | 87.5% | 22201 → 1730 | 92.2% | 1 | 4/4 |
| article_news.html | `strip_metadata + chunk_text(2000)` | 48644 → 6070 | 48635 → 6061 | 12159 → 1517 | 87.5% | 22201 → 1730 | 92.2% | 4 | 4/4 |
| product_page.html | `strip_metadata` (default) | 73922 → 4696 | 73922 → 4696 | 18481 → 1174 | 93.6% | 34718 → 1431 | 95.9% | 1 | 5/5 |
| product_page.html | `strip_metadata + chunk_text(2000)` | 73922 → 4694 | 73922 → 4694 | 18481 → 1175 | 93.6% | 34718 → 1431 | 95.9% | 3 | 5/5 |
| docs_page.html | `strip_metadata` (default) | 36855 → 4884 | 36855 → 4884 | 9214 → 1221 | 86.7% | 16932 → 1497 | 91.2% | 1 | 4/4 |
| docs_page.html | `strip_metadata + chunk_text(2000)` | 36855 → 4882 | 36855 → 4882 | 9214 → 1222 | 86.7% | 16932 → 1497 | 91.2% | 3 | 4/4 |
| api_order_detail.json | `select_fields(data)` (default) | 17026 → 1211 | 17026 → 1211 | 4257 → 303 | 92.9% | 8800 → 622 | 92.9% | 1 | 5/5 |
| api_product_list.json | `select_fields(sku, name, price_minor, currency, in_stock)` (default) | 26319 → 3209 | 26319 → 3209 | 6580 → 803 | 87.8% | 13707 → 1722 | 87.4% | 1 | 4/4 |
| api_search_envelope.json | `select_fields(total, results)` (default) | 18277 → 16994 | 18277 → 16994 | 4570 → 4249 | 7.0% | 9513 → 8856 | 6.9% | 1 | 3/3 |
| runbook.md | `strip_metadata` (default) | 4032 → 3999 | 4032 → 3999 | 1008 → 1000 | 0.8% | 1232 → 1232 | 0.0% | 1 | 5/5 |
| runbook.md | `chunk_text(2000)` | 4032 → 3967 | 4032 → 3967 | 1008 → 1003 | 0.5% | 1232 → 1232 | 0.0% | 33 | 5/5 |
| runbook.md | `strip_metadata + chunk_text(2000)` | 4032 → 3997 | 4032 → 3997 | 1008 → 1001 | 0.7% | 1232 → 1232 | 0.0% | 3 | 5/5 |

### Must-keep strings lost

None.

### Script, style and comment elements in the HTML samples

| Sample | Input chars | Script/style/comment elements in input | Chars in them | Share of input | Elements with text left in output | Output chars |
|---|---|---|---|---|---|---|
| article_news.html | 48635 | 8 | 12544 | 25.8% | 0 | 6064 |
| product_page.html | 73922 | 6 | 13008 | 17.6% | 0 | 4696 |
| docs_page.html | 36855 | 6 | 10957 | 29.7% | 0 | 4884 |

### Edge probes

| Case | Input | Output |
|---|---|---|
| `(c)` inside code | `queue.push(c); retry(c)` | `queue.push; retry` |
| lettered list item | `Choose (a), (b) or (c).` | `Choose (a), (b) or .` |
| boilerplate phrase used as content | `Our privacy policy changed on 1 May.` | `Our changed on 1 May.` |
| bare `<` and `>` in prose | `Alert if p95 < 400 ms or load > 0.9` | `Alert if p95 < 400 ms or load > 0.9` |
| placeholder in angle brackets | `ssh <user>@<host>` | `ssh <user>@<host>` |
| generic type in plain text | `returns Vec<String> on success` | `returns Vec<String> on success` |
| inline tag before punctuation | `Price: <b>$129.00</b>, in stock.` | `Price: $129.00 , in stock.` |
| highlighted code | `<code><span class="k">raise</span> NoRetry(<span class="s">"gone"</span>)</code>` | `raise NoRetry( "gone" )` |
| script and style bodies | `<style>p{color:red}</style><script>var a=1;</script><p>Body</p>` | `Body` |
| comment containing `>` | `<p>A</p><!-- if a > b then --><p>B</p>` | `A B` |
| value that exists only in JSON-LD | `<script type="application/ld+json">{"price":"64.00"}</script><p>See price above.</p>` | `See price above.` |
| plain text that mentions `<script>`, never closed | `Put the <script> tag last. Then reload the page and check the console.` | `Put the tag last. Then reload the page and check the console.` |
| plain text that mentions `<style`, never closed | `Avoid inline <style> blocks. Use the shared stylesheet instead.` | `Avoid inline blocks. Use the shared stylesheet instead.` |
| plain text with an opening and a closing mention | `Wrap it in <script> and close it with </script> before the body ends.` | `Wrap it in before the body ends.` |
| unclosed comment marker in plain text | `Comments start with <!-- in HTML. Everything after this is still prose.` | `Comments start with <!-- in HTML. Everything after this is still prose.` |
| HTML cut off inside a script | `<p>Intro</p><script>var cfg = {a: 1,` | `Intro var cfg = {a: 1,` |
| escaped entity text | `Write &amp;lt; to show &lt;` | `Write &lt; to show <` |
| `select_fields` is top-level only; numbers are re-serialized | `{"price":184.50,"items":[{"id":1,"debug":"x"}]}` | `{"items":[{"debug":"x","id":1}],"price":184.5}` |

## Real-tokenizer counts

Output of `cargo run -p oxide-compress --example token_count` on 2026-12-15,
copied without edits. `cl100k_base` and `o200k_base` are the published OpenAI
BPE tokenizers, as shipped in `tiktoken-rs` 0.12. Claude's tokenizer is not
published, so these are real counts for two tokenizers, not Claude counts;
Anthropic's token-counting endpoint would be needed for those.

### Real-tokenizer counts

| Sample | Mode | cl100k_base before → after | Saved | o200k_base before → after | Saved | chars/4 estimate before → after | Saved |
|---|---|---|---|---|---|---|---|
| article_news.html | `strip_metadata` (default) | 16098 → 1284 | 92.0% | 16199 → 1269 | 92.2% | 12159 → 1516 | 87.5% |
| article_news.html | `strip_metadata + chunk_text(2000)` | 16098 → 1284 | 92.0% | 16199 → 1269 | 92.2% | 12159 → 1517 | 87.5% |
| product_page.html | `strip_metadata` (default) | 27836 → 1181 | 95.8% | 27920 → 1160 | 95.8% | 18481 → 1174 | 93.6% |
| product_page.html | `strip_metadata + chunk_text(2000)` | 27836 → 1182 | 95.8% | 27920 → 1160 | 95.8% | 18481 → 1175 | 93.6% |
| docs_page.html | `strip_metadata` (default) | 12104 → 1078 | 91.1% | 12202 → 1079 | 91.2% | 9214 → 1221 | 86.7% |
| docs_page.html | `strip_metadata + chunk_text(2000)` | 12104 → 1078 | 91.1% | 12202 → 1079 | 91.2% | 9214 → 1222 | 86.7% |
| api_order_detail.json | `select_fields(data)` (default) | 5564 → 384 | 93.1% | 5655 → 389 | 93.1% | 4257 → 303 | 92.9% |
| api_product_list.json | `select_fields(sku, name, price_minor, currency, in_stock)` (default) | 9158 → 1018 | 88.9% | 9231 → 1014 | 89.0% | 6580 → 803 | 87.8% |
| api_search_envelope.json | `select_fields(total, results)` (default) | 6430 → 5885 | 8.5% | 6481 → 5951 | 8.2% | 4570 → 4249 | 7.0% |
| runbook.md | `strip_metadata` (default) | 944 → 929 | 1.6% | 946 → 930 | 1.7% | 1008 → 1000 | 0.8% |
| runbook.md | `chunk_text(2000)` | 944 → 930 | 1.5% | 946 → 932 | 1.5% | 1008 → 1003 | 0.5% |
| runbook.md | `strip_metadata + chunk_text(2000)` | 944 → 929 | 1.6% | 946 → 930 | 1.7% | 1008 → 1001 | 0.7% |

Default modes, all seven samples: cl100k_base 78134 → 11759 (85.0%), o200k_base 78634 → 11792 (85.0%).

What this changes:

- The percentage saved by the real tokenizers is 0.2 to 4.5 points **higher**
  than the chars/4 estimate on every HTML and JSON row, and the two
  tokenizers agree with each other within 0.3 points. The chars/4 savings in
  the main table are therefore slightly conservative, not inflated.
- Absolute counts differ more than percentages: for the HTML inputs the real
  counts are about 1.3 to 1.5 times the chars/4 estimate before compression
  and close to it after, because markup tokenizes densely and prose does not.
  Estimate B (pieces) overcounts the HTML inputs by about 1.25 to 1.4 times.
- The runbook control still shows almost no saving (1.6%).

## What the numbers show

- **HTML (`strip_metadata`):** estimate A falls by 87% to 94%. All must-keep
  strings survive.
- **Script, style and comment elements are removed with their text.** They
  were 18% to 30% of the input characters on these samples (second table), and
  none of their text is detected in the output. An earlier version of the
  crate removed only the tags and kept that text (inline CSS, the analytics
  snippet, JSON-LD); on the same samples it saved 58% to 76%, and about 70% of
  its output was script and style text.
- **What is left is still not only content.** Navigation, footer, cookie-banner
  and related-card link text stays, apart from the twelve fixed phrases. The
  text of other non-content elements (`<noscript>`, `<template>`, inline
  `<svg>` titles) would stay too; the samples have inline SVG icons without
  text, so this is not measured.
- **JSON (`select_fields`):** the saving depends entirely on the shape of the
  document, because selection is top-level only.
  - Envelope with one wanted key (`data`): 93% saved.
  - Bare array of objects, 5 of 15 keys kept: 88% saved.
  - List inside an envelope (`results`): 7% saved. The per-item metadata inside
    `results` cannot be removed, because there is no nested or path selection.
- **Markdown control:** under 1% saved, as expected. `strip_metadata` only
  collapses whitespace here.
- **`chunk_text`:** no saving (0% to 0.5%, from trimmed whitespace). It is a
  splitter. On its own on the Markdown file it returned 33 chunks, one per
  paragraph, because short paragraphs are never merged; after `strip_metadata`
  the paragraph breaks are gone and the same text packs into 3 chunks.

## Content-loss findings

1. **Fixed: a bare `<` swallowed text up to the next `>`.** In the first run
   of this benchmark, `runbook.md` showed a 23.6% "saving" in default mode.
   It was content loss: the table cell `p95 latency < 400 ms` opened a "tag"
   that only closed at the `>` of a blockquote about 900 characters later, and
   everything in between was dropped, including the 50% and 100% rollout
   commands. `strip_tags` now treats `<` as a tag start only when the next
   character is an ASCII letter, `/`, `!` or `?`. After the fix the saving on
   that file is 1.1% and the string is kept. A unit test covers it.
2. **Fixed: an unclosed `<script>`, `<style>` or `<!--` deleted the rest of
   the input.** When script/style removal was first added, an element with no
   closing tag ran to the end of the input, as in a browser. For plain text
   that is a serious loss: "Put the `<script>` tag last. Then reload the
   page..." came out as "Put the". Now only closed elements and comments are
   removed; an unclosed opening tag is treated like any other tag. The same
   rule was applied to ordinary tags: a `<b` with no `>` anywhere after it is
   kept as text instead of swallowing the rest. Unit tests cover both. The
   cost: HTML that was cut off in the middle of a script keeps that partial
   script text (probe "HTML cut off inside a script").
3. **Fixed: text shaped like a tag was removed from plain text.** The
   must-keep string `kubectl rollout undo deployment/<service-name> -n payments`
   used to be lost in default mode (`<service-name>` was removed, which left a
   command that looked complete but was wrong), and so were `ssh <user>@<host>`
   and `Vec<String>`. Now a `<name>` counts as a tag only if `name` is an HTML,
   SVG or MathML element, or if it has an attribute (`=`), closes itself
   (`/>`), or its matching opening or closing tag is also in the input (so
   custom elements such as `<my-card>…</my-card>` in real HTML still go). The
   HTML samples give the same output as before, and `KNOWN_LOSSES` in the test
   is empty. What is left: a placeholder that happens to be an element name
   (`<a>`, `<b>`, `<p>`, `<code>`, `<time>`) or that appears both opened and
   closed (`<T>` … `</T>`) is still removed. Unit tests cover both sides.
4. **Open: plain text that mentions an opening and a closing tag loses the
   words in between.** "Wrap it in `<script>` and close it with `</script>`
   before the body ends" becomes "Wrap it in before the body ends" (probe
   table). Do not run `strip_metadata` on plain text or Markdown that mentions
   tags by name. In real HTML such mentions are escaped (`&lt;script&gt;`) and are safe.
5. **Open, by design: values that exist only in JSON-LD are lost.** JSON-LD
   lives in a `<script>` element, so it is removed. A page that shows its
   price only in structured data loses the price (probe "value that exists
   only in JSON-LD"). In `product_page.html` the price and SKU are also in the
   visible markup, so the must-keep strings survive.
6. **Open: boilerplate phrases are removed from real content.** The twelve
   phrases are deleted wherever they occur. `retry(c)` becomes `retry`, the
   list item "(c)" disappears, and "Our privacy policy changed on 1 May"
   loses its subject (probe table). None of the must-keep strings happened to
   contain a phrase, so the main table does not show this.
7. **Open: code is flattened.** Line breaks and indentation are collapsed, and
   each tag leaves a space, so highlighted code comes out as
   `raise NoRetry( "gone" )`. Single-line commands in plain `<pre>` blocks
   survive (the docs sample's must-keep strings did); indentation-sensitive
   code and multi-line structure do not.
8. **Fixed: escaped entity text was decoded twice** (`&amp;lt;` became `<`).
   `&amp;` is now decoded last. Found while writing the probes.
9. **Note: `select_fields` re-serializes.** Numbers are normalized
   (`184.50` → `184.5`) and object keys come out in sorted order. Values are
   equal; exact text is not preserved.

Comments containing `>` are handled correctly (probe "comment containing
`>`").

## What these numbers do not show

- **No real websites.** The samples are synthetic and were written by the same
  author as the benchmark. Real pages vary far more, for example in how much
  of the page is navigation, hidden templates or text rendered by script.
- **No Claude tokenizer.** Real counts are for two published OpenAI
  tokenizers (see "Real-tokenizer counts"); Claude's counts will differ.
- **No comparison with other tools.** Nothing here says how the crate compares
  with a readability extractor, an HTML-to-Markdown converter or an HTML
  parser.
- **No answer-quality test.** The content check is an exact substring match on
  a few strings chosen by hand. It does not measure whether a model answers
  questions as well from the compressed text.
- **No speed or memory figures**, and the wasm build was not benchmarked.
- **Seven samples.** This is a smoke test with numbers, not a statistical
  result.
