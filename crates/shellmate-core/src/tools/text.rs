//! Cleaning text that a program wrote before it is shown or sent: terminal codes out, length capped.

/// Remove overstrike pairs (`c\x08c`, `_\x08c`), ANSI escapes and blank-line runs.
pub fn clean_man(raw: &str) -> String {
    squeeze_blank_lines(&strip_overstrike(raw))
}

/// Remove overstrike pairs, CSI escapes and control characters other than `\n` and `\t`.
fn strip_overstrike(raw: &str) -> String {
    let mut chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut it = raw.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\u{8}' => {
                chars.pop();
            }
            '\u{1b}' => {
                if it.next_if_eq(&'[').is_some() {
                    skip_through(&mut it, |n| n.is_ascii_alphabetic());
                }
            }
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => chars.push(c),
        }
    }
    chars.into_iter().collect()
}

/// Trim line ends, keep at most one blank line in a row, and trim the whole.
fn squeeze_blank_lines(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.lines() {
        blank = if line.trim().is_empty() { blank + 1 } else { 0 };
        if blank > 1 {
            continue;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim().to_string()
}

// ---- the read tool -----------------------------------------------------------------------------------------

/// Remove escape sequences (colors, cursor moves, titles) and other control characters; keep `\n` and `\t`.
pub(super) fn strip_terminal_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => skip_escape(&mut it),
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Skip the rest of an escape sequence after its `ESC`: a CSI (`ESC [ ... final`), an OSC (`ESC ] ...`
/// ended by BEL or `ESC \`), or a two-character escape.
fn skip_escape(it: &mut impl Iterator<Item = char>) {
    match it.next() {
        Some('[') => skip_through(it, |n| ('@'..='~').contains(&n)),
        Some(']') => skip_osc(it),
        _ => {}
    }
}

/// Skip an OSC body: up to a BEL, or up to and including the `ESC \` string terminator.
fn skip_osc(it: &mut impl Iterator<Item = char>) {
    if it.find(|&n| n == '\u{7}' || n == '\u{1b}') == Some('\u{1b}') {
        it.next(); // the `\` of the string terminator
    }
}

/// Skip characters up to and including the first one that `end` accepts.
fn skip_through(it: &mut impl Iterator<Item = char>, end: impl Fn(char) -> bool) {
    let _ = it.find(|&n| end(n));
}
