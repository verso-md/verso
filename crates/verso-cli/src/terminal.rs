//! Printing text that comes from documents, which someone else may have written.

use std::path::Path;

/// Whether a terminal would act on `c`, because it can start an escape sequence
/// or changes the direction of the text after it.
pub fn is_control(c: char) -> bool {
    // All characters with the Unicode property Bidi_Control.
    let is_bidi_control = matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    c.is_control() || is_bidi_control
}

/// `text` without characters that a terminal would act on.
pub fn printable(text: &str) -> String {
    text.replace(is_control, "\u{fffd}")
}

/// [`printable`], for a path on disk that a document's asset has.
pub fn printable_path(path: &Path) -> String {
    printable(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_direction_controls_are_replaced() {
        let marks = ['\u{61c}', '\u{200e}', '\u{200f}'];
        let ranges = ('\u{202a}'..='\u{202e}').chain('\u{2066}'..='\u{2069}');
        for control in marks.into_iter().chain(ranges) {
            assert_eq!(printable(&format!("a{control}b")), "a\u{fffd}b");
        }
        assert_eq!(printable("שלום é"), "שלום é");
    }
}
