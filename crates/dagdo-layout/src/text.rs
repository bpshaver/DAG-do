//! Estimating how much room a label needs.
//!
//! A box is sized before it is drawn, so the width has to be known without a
//! renderer to ask. There is no font engine here, so glyph advances are
//! approximated by character class — crude, but far closer than a flat average,
//! and the error is absorbed by the box padding.
//!
//! The same [`wrap`] used for sizing must be used for drawing. If the two ever
//! disagreed, text would spill out of boxes measured for a different line
//! break, so the laid-out node carries its finished lines rather than letting
//! the renderer split the string again.

/// Advance width of a character, as a fraction of the font size.
///
/// Tuned for the UI sans-serif at 10–14px. Rounded generously: a box slightly
/// too wide looks fine, one slightly too narrow clips its own text.
fn advance(c: char) -> f64 {
    match c {
        'i' | 'j' | 'l' | 'I' | '.' | ',' | '\'' | '!' | ':' | ';' | '|' | '`' | '(' | ')'
        | '[' | ']' => 0.30,
        'f' | 'r' | 't' | ' ' | '-' | '/' | '\\' | '{' | '}' | '"' => 0.38,
        'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.90,
        'A'..='Z' => 0.67,
        '0'..='9' => 0.56,
        _ => 0.53,
    }
}

/// Estimated rendered width of `text`.
pub fn text_width(text: &str, font_size: f64) -> f64 {
    text.chars().map(advance).sum::<f64>() * font_size
}

/// Break `text` into at most `max_lines` lines that each fit within `max_width`.
///
/// Greedy word wrapping. A single word too long to fit is broken mid-word
/// rather than allowed to overflow — a pasted URL should stretch the box to its
/// limit and then stop, not past it. If there is more text than will fit, the
/// last line ends in an ellipsis so the truncation is visible rather than
/// looking like the title simply ends there.
pub fn wrap(text: &str, font_size: f64, max_width: f64, max_lines: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() || max_lines == 0 {
        return vec![String::new()];
    }
    if text_width(text, font_size) <= max_width {
        return vec![text.to_string()];
    }

    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();

    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };

        if text_width(&candidate, font_size) <= max_width {
            current = candidate;
            continue;
        }

        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            if lines.len() == max_lines {
                return finish(lines, text, font_size, max_width, max_lines);
            }
        }

        // The word alone is too wide, so break it across lines.
        if text_width(word, font_size) > max_width {
            for c in word.chars() {
                if text_width(&format!("{current}{c}"), font_size) > max_width {
                    lines.push(std::mem::take(&mut current));
                    if lines.len() == max_lines {
                        return finish(lines, text, font_size, max_width, max_lines);
                    }
                }
                current.push(c);
            }
        } else {
            current = word.to_string();
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Mark the last line as continuing, when the text ran past `max_lines`.
fn finish(
    mut lines: Vec<String>,
    original: &str,
    font_size: f64,
    max_width: f64,
    max_lines: usize,
) -> Vec<String> {
    lines.truncate(max_lines);

    // Only ellipsise if something was actually dropped.
    let shown: usize = lines.iter().map(|l| l.chars().count()).sum();
    if shown >= original.chars().count() {
        return lines;
    }

    if let Some(last) = lines.last_mut() {
        while !last.is_empty() && text_width(&format!("{last}…"), font_size) > max_width {
            last.pop();
        }
        last.push('…');
    }
    lines
}
