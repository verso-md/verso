use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

/// Canonicalize Markdown content per verso spec Section 3.
///
/// Steps applied in order:
/// 1. Strip UTF-8 BOM(s) (every leading U+FEFF, so the output never starts with one)
/// 2. Normalize line endings (CRLF/CR -> LF)
/// 3. Handle trailing whitespace (preserve exactly 2 spaces for hard breaks)
/// 4. Ensure exactly one trailing newline at EOF
/// 5. Collapse 3+ consecutive blank lines to exactly 2
/// 6. Apply Unicode NFC normalization
/// 7. Preserve HTML entities as-is (no transformation needed)
pub fn canonicalize(input: &str) -> String {
    // Step 1: Strip leading UTF-8 BOM(s). All of them: stripping only one
    // would leave a BOM at the start of the output and break idempotence.
    // (A legacy HEAD holding a leading BOM, from a pre-fix double-BOM input,
    // was already unreproducible: the old single strip turned its working
    // copy into different content. Recovery is to commit once more.)
    let s = input.trim_start_matches('\u{FEFF}');

    // Step 2: Normalize line endings (CRLF -> LF, bare CR -> LF)
    let s = s.replace("\r\n", "\n").replace('\r', "\n");

    // Step 3: Handle trailing whitespace per line
    let lines: Vec<String> = s
        .split('\n')
        .map(|line| {
            // Count trailing spaces
            let trailing_spaces = line.len() - line.trim_end_matches(' ').len();
            if trailing_spaces >= 2 {
                // Preserve exactly 2 trailing spaces (Markdown hard line break)
                let trimmed = line.trim_end();
                // The trimmed version strips all whitespace; we want to strip
                // all trailing whitespace then add back exactly 2 spaces.
                // But we need to be careful: trim_end strips tabs too.
                // Per spec: "if line ends with 2+ space characters before line ending,
                // retain exactly 2 trailing spaces"
                // So first strip all trailing whitespace, then add 2 spaces.
                format!("{}  ", trimmed)
            } else {
                // Strip all trailing whitespace
                line.trim_end().to_string()
            }
        })
        .collect();

    let s = lines.join("\n");

    // Step 4: Ensure exactly one trailing newline at EOF
    let s = s.trim_end_matches('\n');
    let s = format!("{}\n", s);

    // Step 5: Collapse runs of 3+ consecutive blank lines to exactly 2
    // A blank line is an empty line (just LF). So 3+ consecutive blank lines
    // means 4+ consecutive LFs. We collapse to exactly 3 consecutive LFs.
    let mut result = String::with_capacity(s.len());
    let mut consecutive_newlines: usize = 0;

    for ch in s.chars() {
        if ch == '\n' {
            consecutive_newlines += 1;
            // Allow up to 3 consecutive newlines (content-LF, blank-LF, blank-LF)
            if consecutive_newlines <= 3 {
                result.push(ch);
            }
        } else {
            consecutive_newlines = 0;
            result.push(ch);
        }
    }

    // Step 6: Apply Unicode NFC normalization
    let result: String = result.nfc().collect();

    // Step 7: HTML entities are preserved as-is (no action needed)

    result
}

/// Compute the SHA256 hex digest of the canonical content bytes.
pub fn content_hash(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_bom() {
        let input = "\u{FEFF}Hello\n";
        assert_eq!(canonicalize(input), "Hello\n");
    }

    #[test]
    fn test_strip_repeated_bom() {
        // Regression (found by prop_canon): a single strip left a leading BOM,
        // so a second pass changed the output.
        assert_eq!(canonicalize("\u{FEFF}\u{FEFF}"), "\n");
        assert_eq!(canonicalize("\u{FEFF}\u{FEFF}a\n"), "a\n");
        // Non-leading U+FEFF is content and is preserved.
        assert_eq!(canonicalize("a\u{FEFF}b\n"), "a\u{FEFF}b\n");
    }

    #[test]
    fn test_crlf_normalization() {
        assert_eq!(canonicalize("a\r\nb\r\n"), "a\nb\n");
    }

    #[test]
    fn test_bare_cr_normalization() {
        assert_eq!(canonicalize("a\rb\r"), "a\nb\n");
    }

    #[test]
    fn test_trailing_whitespace_stripped() {
        // Single trailing space -> stripped
        assert_eq!(canonicalize("hello \n"), "hello\n");
        // Tab + space (only 1 trailing space) -> all trailing whitespace stripped
        assert_eq!(canonicalize("hello\t \n"), "hello\n");
        // Only tabs -> stripped
        assert_eq!(canonicalize("hello\t\n"), "hello\n");
    }

    #[test]
    fn test_three_trailing_spaces_become_two() {
        // 3 trailing spaces -> exactly 2 (spec: 2+ spaces means hard break)
        assert_eq!(canonicalize("hello   \n"), "hello  \n");
    }

    #[test]
    fn test_hard_line_break_preserved() {
        // 3 trailing spaces -> exactly 2
        assert_eq!(canonicalize("hello   \nworld\n"), "hello  \nworld\n");
        // exactly 2 trailing spaces -> keep 2
        assert_eq!(canonicalize("hello  \nworld\n"), "hello  \nworld\n");
    }

    #[test]
    fn test_step1_vs_step2_worked_example() {
        // Line ends in a tab (not U+0020), so step 1 does not apply; step 2
        // strips the tab and both preceding spaces.
        assert_eq!(canonicalize("x  \t\n"), "x\n");
        // Line ends in two spaces, so step 1 applies and retains exactly two
        // spaces after the tab is stripped.
        assert_eq!(canonicalize("x\t  \n"), "x  \n");
    }

    #[test]
    fn test_white_space_property_trailing_strip() {
        // §8.3.3 White_Space table: all of these are stripped as trailing
        // whitespace by step 2. NBSP and NEL are notable because Java's
        // Character.isWhitespace()/String.strip() do not treat them as
        // whitespace (isWhitespace() excludes non-breaking spaces U+00A0,
        // U+2007, U+202F, and NEL is not a recognized Java space/line/
        // paragraph separator). The rest (vertical tab, form feed, line
        // separator, Ogham space mark, ideographic space) ARE whitespace
        // per Character.isWhitespace() too; they're included here for full
        // §8.3.3 table coverage, not as Java divergence examples.
        assert_eq!(canonicalize("x\u{00A0}"), "x\n");
        assert_eq!(canonicalize("x\u{0085}"), "x\n");
        assert_eq!(canonicalize("x\u{2007}"), "x\n"); // FIGURE SPACE — isWhitespace() excludes
        assert_eq!(canonicalize("x\u{202F}"), "x\n"); // NARROW NO-BREAK SPACE — isWhitespace() excludes
        assert_eq!(canonicalize("x\u{000B}"), "x\n");
        assert_eq!(canonicalize("x\u{000C}"), "x\n");
        assert_eq!(canonicalize("x\u{2028}"), "x\n");
        assert_eq!(canonicalize("x\u{1680}"), "x\n");
        assert_eq!(canonicalize("x\u{3000}"), "x\n");
    }

    #[test]
    fn test_white_space_property_interacts_with_step1() {
        // U+00A0 is not U+0020, so it does not count toward step 1's
        // "two or more spaces" check; it is stripped by step 2 regardless of
        // how many literal spaces precede it.
        assert_eq!(canonicalize("x\u{00A0}  "), "x  \n");
        assert_eq!(canonicalize("x  \u{00A0}"), "x\n");
    }

    #[test]
    fn test_u001c_is_not_white_space_property() {
        // U+001C (FILE SEPARATOR) is NOT in the Unicode White_Space property
        // (it diverges in the opposite direction from Java's
        // Character.isWhitespace(), which does treat U+001C-U+001F as
        // whitespace). trim_end() therefore does not strip it.
        assert_eq!(canonicalize("x\u{001C}"), "x\u{001C}\n");
        // The line ends in U+001C, not U+0020, so trailing_spaces is 0 and
        // step 1 does not apply; trim_end() strips nothing, so both spaces
        // survive.
        assert_eq!(canonicalize("x  \u{001C}"), "x  \u{001C}\n");
        assert_eq!(canonicalize("x\u{001C}  "), "x\u{001C}  \n");
    }

    #[test]
    fn test_trailing_newline_added() {
        assert_eq!(canonicalize("hello"), "hello\n");
    }

    #[test]
    fn test_excess_trailing_newlines_removed() {
        assert_eq!(canonicalize("hello\n\n\n"), "hello\n");
    }

    #[test]
    fn test_spaces_only_line_retained_and_breaks_blank_run() {
        // §3.3 step 1: spaces-only line keeps exactly two spaces; not a §3.6 blank line.
        assert_eq!(canonicalize("a\n   \nb\n"), "a\n  \nb\n");
        assert_eq!(canonicalize("a\n\n\n   \n\n\nb\n"), "a\n\n\n  \n\n\nb\n");
        // A single space is stripped to empty and is a blank line.
        assert_eq!(canonicalize("a\n \n\n\n\nb\n"), "a\n\n\nb\n");
    }

    #[test]
    fn test_collapse_blank_lines() {
        // 4 consecutive blank lines (5 newlines) -> 2 blank lines (3 newlines)
        assert_eq!(canonicalize("a\n\n\n\n\nb\n"), "a\n\n\nb\n");
    }

    #[test]
    fn test_collapse_blank_lines_mid_document_contrast() {
        // Mirrors test_collapse_blank_lines with a longer prefix, kept alongside
        // test_collapse_blank_lines_at_document_start so the mid-document vs.
        // document-start behavior is visible side by side (see spec §3.6).
        // Frozen for hash compatibility (rev_id preimage) — do not "fix".
        assert_eq!(canonicalize("x\n\n\n\n\nabc\n"), "x\n\n\nabc\n");
    }

    #[test]
    fn test_collapse_blank_lines_at_document_start() {
        // A leading run of 5 LFs has no preceding content line, so under the
        // adjacent-LF-pair definition (spec §3.6) it contains one fewer blank
        // line than the mid-document case above, but still collapses to the
        // same 2-blank-line cap. Frozen for hash compatibility — do not "fix".
        assert_eq!(canonicalize("\n\n\n\n\nabc\n"), "\n\n\nabc\n");
    }

    #[test]
    fn test_all_blank_document_collapses_via_trailing_newline_rule() {
        // §3.4 (trailing newline) runs before §3.6 (blank line collapsing), so
        // for a document with no non-blank content, §3.4 alone consumes the
        // entire run and §3.6 is a no-op. Frozen for hash compatibility — do
        // not "fix".
        assert_eq!(canonicalize("\n\n\n\n\n"), "\n");
    }

    #[test]
    fn test_two_blank_lines_preserved() {
        assert_eq!(canonicalize("a\n\n\nb\n"), "a\n\n\nb\n");
    }

    #[test]
    fn test_one_blank_line_preserved() {
        assert_eq!(canonicalize("a\n\nb\n"), "a\n\nb\n");
    }

    #[test]
    fn test_html_entities_preserved() {
        assert_eq!(canonicalize("&amp; &#x1F600;\n"), "&amp; &#x1F600;\n");
    }

    #[test]
    fn test_content_hash_deterministic() {
        let content = "Hello, world!\n";
        let h1 = content_hash(content);
        let h2 = content_hash(content);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64); // SHA256 hex is 64 chars
    }

    #[test]
    fn test_tabs_preserved() {
        assert_eq!(canonicalize("\tindented\n"), "\tindented\n");
    }

    /// Pins the Unicode version of the `unicode-normalization` NFC tables.
    /// Fixed inputs can only exercise code points that are already assigned,
    /// so a table update that adds compositions for newly encoded characters
    /// would slip past `test_nfc_pinned_bytes_and_hash`. A dependency bump
    /// that moves the tables to a new Unicode version fails here, which forces
    /// a deliberate review of the revision-ID impact before updating the pin.
    #[test]
    fn test_nfc_unicode_version_pinned() {
        assert_eq!(unicode_normalization::UNICODE_VERSION, (18, 0, 0));
    }

    /// Pins the NFC output (spec §3.7) and content hash for inputs with
    /// combining sequences. A `unicode-normalization` release that changes its
    /// tables would change revision IDs for documents containing these
    /// characters; this test fails if that happens. Frozen for hash
    /// compatibility — do not update the expected values to make it pass.
    #[test]
    fn test_nfc_pinned_bytes_and_hash() {
        let cases: &[(&str, &[u8], &str)] = &[
            // NFD e + COMBINING ACUTE ACCENT composes to U+00E9.
            (
                "Cafe\u{301}\n",
                b"Caf\xc3\xa9\n",
                "ab4ff0780be67e1eef32bd012331f8896311f5fbe326c1d65dc542b99987aca3",
            ),
            // Conjoining Hangul jamo (L + V + T) compose to syllable U+AC01.
            (
                "\u{1100}\u{1161}\u{11A8}\n",
                b"\xea\xb0\x81\n",
                "e0a66ffafb57df6576fd5c0e089beb9a32437446bc696e5d4d122d2482629360",
            ),
            // Mixed: precomposed U+00E9 kept; decomposed e+U+0301 composed;
            // A+U+030A composed to U+00C5; singleton ANGSTROM SIGN U+212B
            // mapped to U+00C5; d + DOT ABOVE + DOT BELOW reordered by
            // combining class, then d + DOT BELOW composed to U+1E0D, followed
            // by the remaining U+0307.
            (
                "\u{E9}e\u{301} A\u{30A} \u{212B} d\u{307}\u{323}\n",
                b"\xc3\xa9\xc3\xa9 \xc3\x85 \xc3\x85 \xe1\xb8\x8d\xcc\x87\n",
                "dc89198263d5c6f6ebaf67ab6e724f5c19dc399b8072e4a81df2a8d7ab6227d9",
            ),
            // Non-Latin and composition exclusions: KA + NUKTA stays decomposed
            // (U+0958 is excluded from composition), and precomposed U+0958
            // decomposes to the same pair; OHM SIGN U+2126 maps to U+03A9;
            // Greek iota + diaeresis + acute composes to U+0390; Cyrillic
            // и + breve composes to U+0439.
            (
                "\u{915}\u{93C} \u{958} \u{2126} \u{3B9}\u{308}\u{301} \u{438}\u{306}\n",
                b"\xe0\xa4\x95\xe0\xa4\xbc \xe0\xa4\x95\xe0\xa4\xbc \xce\xa9 \xce\x90 \xd0\xb9\n",
                "c444b4ae4f824feed1550be5481c394dc3b05ff79a93e1feaeea417e970cf80e",
            ),
            // Already-NFC input passes through unchanged.
            (
                "\u{DC}n\u{EF}c\u{F6}d\u{E9} \u{D55C}\u{AD6D}\u{C5B4} \u{3A9}\u{3BC}\u{3AD}\u{3B3}\u{3B1}\n",
                b"\xc3\x9cn\xc3\xafc\xc3\xb6d\xc3\xa9 \xed\x95\x9c\xea\xb5\xad\xec\x96\xb4 \xce\xa9\xce\xbc\xce\xad\xce\xb3\xce\xb1\n",
                "9f70b68a120d6c1f82b0c818b7fa398f10db19537175b8d806584a24dd4704ee",
            ),
        ];

        for (input, expected_bytes, expected_hash) in cases {
            let canonical = canonicalize(input);
            assert_eq!(
                canonical.as_bytes(),
                *expected_bytes,
                "canonical bytes changed for input {input:?}"
            );
            assert_eq!(
                content_hash(&canonical),
                *expected_hash,
                "content hash changed for input {input:?}"
            );
        }
    }
}
